//! The trait of a store of objects, and the rules every implementation applies alike.

use std::future::Future;

use urd_types::Hash;
use urd_types::frame::{self, Codec, Frame, MAX_PAYLOAD_LEN};
use urd_types::object::ObjectType;

use crate::{BubbleId, Namespace, RegionId, StoreError};

/// The longest record key, in bytes. A key is 1 to `MAX_KEY_LEN` bytes long.
pub const MAX_KEY_LEN: usize = 1024;

/// The longest record value, in bytes (64 KiB). A value may be empty.
pub const MAX_VALUE_LEN: usize = 64 << 10;

/// The most keys one call of [`records`](ObjectBackend::records) reads: 1,024, so that its
/// answer holds at most 64 MiB of values.
pub const MAX_RECORDS_READ: usize = 1024;

/// A store of objects and set-once records: what the rest of Urd asks of a store, wherever
/// it keeps its bytes.
///
/// A store holds **objects**, `(type, bytes)` named by their hash
/// [`ty.hash(bytes)`](ObjectType::hash), and **records**, `key → value` byte strings
/// written once. Nothing is ever removed or changed, but the namespace of a region dropped
/// whole ([`drop_region`](Self::drop_region)), and a bubble removed from the trash
/// ([`remove_bubbles`](Self::remove_bubbles)). See the [crate documentation](crate) for the
/// model.
///
/// # The promises
///
/// Every implementation keeps these, and [`contract`](crate#the-contract) tests each one
/// that a single process can observe. [`MemObjects`](crate::MemObjects) is the reference:
/// when it and this list disagree, one of them has a bug.
///
/// 1. **[`put`](Self::put) returns once the object is durable.** After `Ok`, every later
///    [`get`](Self::get) finds it, whatever happens to the process or the machine. A store
///    opened to defer durability answers once the object is applied, and its barrier makes
///    it durable.
/// 2. **`put` checks the object.** If `ty.hash(&bytes) != id`, it fails with
///    [`StoreError::WrongId`], which gives both ids, and stores nothing. An object longer
///    than [`MAX_PAYLOAD_LEN`] is refused too, with [`StoreError::ObjectTooLong`]. When
///    both are wrong, either error may come.
/// 3. **`put` of an object that is there already stores nothing and says so**:
///    [`Put::AlreadyThere`]. Many tasks may put the same object at once: all succeed, and
///    at least one of them gets [`Put::Stored`]; whether the others get `Stored` or
///    `AlreadyThere` is up to the store.
/// 4. **`get` returns the object or nothing, never other bytes**: what it returns hashes
///    to the id it was asked for, under the type it returns. A store that finds its copy
///    damaged returns an error, not the bytes and not "absent".
/// 5. **[`has`](Self::has) is true exactly when `get` would return the object.** It may be
///    cheaper than `get`.
/// 6. **[`set_record`](Self::set_record) sets a key once.** On a missing key it stores the
///    value, returns once the value is durable (in a store opened to defer durability, once
///    it is applied, and its barrier makes it durable), and says [`SetOnce::Stored`]. On a key
///    that holds the same value, it stores nothing and says [`SetOnce::Same`]. On a key
///    that holds **another** value, it fails with [`StoreError::RecordConflict`], which
///    carries the key and the value already there, and changes nothing. Of several tasks
///    that set one key at once to different values, exactly one wins; the others get that
///    error. Of several that set it at once to one value, all succeed and at least one
///    gets `Stored`. A key that is empty or longer than [`MAX_KEY_LEN`] is refused with
///    [`StoreError::InvalidKey`], a value longer than [`MAX_VALUE_LEN`] with
///    [`StoreError::ValueTooLong`]. **[`set_records`](Self::set_records) sets many keys at
///    once**: for each, in the order given, what `set_record` would do and say, until the
///    first key that holds another value, which fails it, those after it left unset; a
///    list that holds a record outside the limits is refused whole. A record it set is
///    durable only with every record before it.
/// 7. **[`record`](Self::record) returns the value or nothing.** An empty value is a value,
///    not nothing. A key outside the limits of promise 6 is refused with
///    [`StoreError::InvalidKey`], since no record can have it. **[`records`](Self::records)
///    reads many keys at once**: for each key, in the order given, what `record` would
///    return, a key given twice answered twice; a list that holds a key outside the limits
///    is refused with [`StoreError::InvalidKey`], one of more than [`MAX_RECORDS_READ`]
///    keys with [`StoreError::TooManyKeys`].
/// 8. **After an error other than a refusal** ([`StoreError::is_refusal`]: promises 2 and
///    6, and the limits), the call may or may not have happened, but never in part. Doing
///    it again is always safe: every write here is idempotent. After a refusal, nothing
///    happened.
/// 9. **Many tasks may call a store at once, and clones share one store.** The answers to
///    calls made at once are those the calls would get one at a time, in some order,
///    except for which of several equal writes says `Stored` (promises 3 and 6).
/// 10. **A store that keeps regions keeps each namespace apart** (see [Namespaces](#namespaces)):
///     an object put in one namespace is found by [`get_in`](Self::get_in) and
///     [`has_in`](Self::has_in) in that namespace alone; the same object put in two
///     namespaces is two copies, and the put of each says [`Put::Stored`]; an object that
///     lives only in the public namespace, put in a region's, is refused with
///     [`StoreError::NotInRegion`], and stores nothing. Promises 1 to 5 hold in each
///     namespace.
/// 11. **A region dropped holds nothing** ([`drop_region`](Self::drop_region)): no object
///     of its namespace, no record under its prefix, and [`regions_held`](Self::regions_held)
///     no longer names it; the other namespaces and the other records are as they were. A
///     put in it afterwards stores again.
/// 12. **A store that keeps bubbles keeps each of their namespaces apart**, as promise 10
///     says of regions: an object put in a bubble's namespace is found in it alone, and only
///     the bytes of files in a region's namespace inside a bubble.
/// 13. **A bubble goes through the trash, and nothing else is removed.**
///     [`drop_bubbles`](Self::drop_bubbles) puts a bubble in the trash: every call in its
///     namespaces is refused with [`StoreError::InTrash`] until
///     [`restore_bubble`](Self::restore_bubble) brings it back, holding exactly what it held,
///     records under its prefix included. [`remove_bubbles`](Self::remove_bubbles) removes a
///     bubble in the trash for good: no object of its namespaces, no record under its
///     prefix, and it is no longer in the trash. A bubble not in the trash is never removed:
///     neither its objects nor its records. The other namespaces and records are as they
///     were through all of it. A removal stopped part way (a failure, a crash) leaves the
///     bubble in the trash, never brought back whole or in part: a restore is refused with
///     [`StoreError::BeingRemoved`], and a removal again finishes.
///
/// # Namespaces
///
/// Objects live in a [`Namespace`]: the public one, which [`put`](Self::put),
/// [`get`](Self::get), [`has`](Self::has) and the rest reach, or the namespace of a region,
/// which only the methods that take a namespace reach ([`put_in`](Self::put_in),
/// [`put_frame_in`](Self::put_frame_in), [`get_in`](Self::get_in),
/// [`frame_in`](Self::frame_in), [`has_in`](Self::has_in)). A region holds the bytes of
/// files only ([`Namespace::admits`]); records are never in a namespace.
///
/// Each method that takes a namespace does in the public namespace exactly what the method
/// without one does, and by default calls it: so a store, or a wrapper of a store, that
/// overrides the methods without a namespace keeps its behaviour in the public namespace.
/// By default, a store keeps no regions: every call in a region's namespace is refused with
/// [`StoreError::NoRegions`]. A store that keeps regions overrides `put_in`, `get_in` and
/// `has_in`, and may override `put_frame_in` and `frame_in`, whose defaults call those.
///
/// # Bubbles
///
/// A bubble holds the unlanded work of one workspace, apart from everything else, so that
/// it is dropped cheaply when the workspace goes: its objects live in its own namespaces
/// ([`Namespace::Bubble`], [`Namespace::BubbleRegion`]), reached by the same methods that
/// take a namespace, and its records under its own prefix
/// ([`bubble_records_prefix`](crate::bubble_records_prefix)). By default a store keeps no
/// bubbles: every call in a bubble's namespace is refused with [`StoreError::NoBubbles`].
///
/// A bubble is never removed at once: [`drop_bubbles`](Self::drop_bubbles) moves it to a
/// trash, from which [`restore_bubble`](Self::restore_bubble) brings it back whole, and only
/// [`remove_bubbles`](Self::remove_bubbles) removes one, and only one in the trash. When
/// each step happens is the business of the layer above, which knows the workspaces: a
/// store reads no clock. A store that wraps another must hand these calls to it, as the
/// defaults do nothing.
///
/// # Why the futures are `Send`
///
/// The methods return futures that are `Send`, written out rather than as `async fn`, so
/// that a store can be used from spawned tasks.
///
/// # When a call happens
///
/// A store may do the work of a call as soon as its method is called, or only when the
/// future is polled: [`MemObjects`](crate::MemObjects) does it at once. So a call whose
/// future is dropped, polled or not, may have happened, whole or not at all, as after a
/// failure (promise 8): never build a future you don't mean to await.
pub trait ObjectBackend: Clone + Send + Sync + 'static {
    /// Stores the object `bytes` of type `ty`, whose id is `id` (promises 1 to 3).
    ///
    /// # Errors
    ///
    /// [`StoreError::WrongId`] if `ty.hash(&bytes)` is not `id`,
    /// [`StoreError::ObjectTooLong`] if `bytes` is longer than [`MAX_PAYLOAD_LEN`], and
    /// [`StoreError::Failed`] if the store fails.
    fn put(
        &self,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send;

    /// Stores the object `bytes` of type `ty`, whose id is `id`, as [`put`](Self::put)
    /// does (promises 1 to 3), given with `frame`, a frame of it as another store holds it
    /// (see [`urd_types::frame`]): for a writer that received the object that way, such as
    /// a fetch.
    ///
    /// A store that keeps its objects in frames may keep this one as it came, once it has
    /// checked that it is one of the object, and save compressing the object again. A frame
    /// that is not one of the object is never kept: the object is stored as `put` stores
    /// it. The default stores the bytes with `put`, and leaves the frame.
    ///
    /// # Errors
    ///
    /// Those of [`put`](Self::put). A frame that is not kept is no error.
    fn put_frame(
        &self,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        drop(frame);
        self.put(ty, id, bytes)
    }

    /// The object named `id`, or `None` if the store doesn't hold it (promise 4).
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the store fails, or finds its copy damaged.
    fn get(&self, id: Hash) -> impl Future<Output = Result<Option<Stored>, StoreError>> + Send;

    /// The frame of the object named `id` (see [`urd_types::frame`]), as the store holds
    /// it, or `None` if the store doesn't hold the object: for a reader that sends objects
    /// on as they are stored, and leaves their decompression to whoever reads them last.
    ///
    /// A store that keeps its objects in frames gives them as they are, compressed or not.
    /// It may check no more than their checksum: whoever reads the object checks that the
    /// frame names `id`, and that its bytes hash to it. The default reads the object with
    /// [`get`](Self::get), and gives it in a frame of its own, whole.
    ///
    /// # Errors
    ///
    /// What [`get`](Self::get) returns.
    fn frame(&self, id: Hash) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
        let get = self.get(id);
        async move {
            let Some(stored) = get.await? else {
                return Ok(None);
            };
            whole_frame(id, &stored).map(Some)
        }
    }

    /// Whether the store holds the object named `id`: exactly when [`get`](Self::get)
    /// would return it (promise 5).
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the store fails.
    fn has(&self, id: Hash) -> impl Future<Output = Result<bool, StoreError>> + Send;

    /// Sets the record `key` to `value`, once (promise 6).
    ///
    /// # Errors
    ///
    /// [`StoreError::RecordConflict`] if `key` holds another value,
    /// [`StoreError::InvalidKey`] and [`StoreError::ValueTooLong`] outside the limits, and
    /// [`StoreError::Failed`] if the store fails.
    fn set_record(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> impl Future<Output = Result<SetOnce, StoreError>> + Send;

    /// Sets each record of `records`, `(key, value)`, once, in the order given (promise 6):
    /// for each what [`set_record`](Self::set_record) would do and say, one after the other,
    /// for a writer of many records at once, such as the derived values of a batch of
    /// changesets.
    ///
    /// A store writes them together, where a write of each would wait for the one before:
    /// in [`MemObjects`](crate::MemObjects), under one lock; on a disk, in one transaction
    /// for many. It makes them durable in their order: after a crash, a record set has every
    /// record before it set too. The default sets one after the other with
    /// [`set_record`](Self::set_record): it is for a store that wraps another in tests, such
    /// as [`Faulty`](crate::Faulty), never for a store of data.
    ///
    /// # Errors
    ///
    /// [`StoreError::InvalidKey`] and [`StoreError::ValueTooLong`] for the first record
    /// outside the limits, before anything is set; [`StoreError::RecordConflict`] for the
    /// first key that holds another value, every record before it set and none after;
    /// [`StoreError::Failed`] if the store fails, after which each record may be set or not,
    /// in their order, and setting them again is safe.
    fn set_records(
        &self,
        records: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> impl Future<Output = Result<Vec<SetOnce>, StoreError>> + Send {
        async move {
            check_records(&records)?;
            let mut answers = Vec::with_capacity(records.len());
            for (key, value) in records {
                answers.push(self.set_record(key, value).await?);
            }
            Ok(answers)
        }
    }

    /// The value of the record `key`, or `None` if it has none (promise 7).
    ///
    /// # Errors
    ///
    /// [`StoreError::InvalidKey`] if no record can have `key`, and [`StoreError::Failed`]
    /// if the store fails.
    fn record(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send;

    /// The values of the records `keys`, in the order given: for each key what
    /// [`record`](Self::record) would return, `None` for a key with no record (promise 7).
    ///
    /// A store reads them together, where a read of each would wait for the one before:
    /// in [`MemObjects`](crate::MemObjects), under one lock; on a disk, in one read. The
    /// default reads one key after another with [`record`](Self::record): it is for a
    /// store that wraps another in tests, such as [`Faulty`](crate::Faulty), never for a
    /// store of data.
    ///
    /// # Errors
    ///
    /// [`StoreError::TooManyKeys`] past [`MAX_RECORDS_READ`] keys,
    /// [`StoreError::InvalidKey`] if no record can have one of the keys (the first), and
    /// [`StoreError::Failed`] if the store fails.
    fn records(
        &self,
        keys: &[Vec<u8>],
    ) -> impl Future<Output = Result<Vec<Option<Vec<u8>>>, StoreError>> + Send {
        async move {
            check_keys(keys)?;
            let mut values = Vec::with_capacity(keys.len());
            for key in keys {
                values.push(self.record(key).await?);
            }
            Ok(values)
        }
    }

    /// Stores the object `bytes` of type `ty`, whose id is `id`, in the namespace `ns`
    /// (promises 1 to 3, and 10): in the public namespace, what [`put`](Self::put) does.
    ///
    /// The default calls `put` in the public namespace, and refuses every region's with
    /// [`StoreError::NoRegions`] and every bubble's with [`StoreError::NoBubbles`].
    ///
    /// # Errors
    ///
    /// Those of [`put`](Self::put); [`StoreError::NotInRegion`] for an object of a type
    /// that lives only in the public namespace, put in a region's;
    /// [`StoreError::NoRegions`] if the store keeps no regions, [`StoreError::NoBubbles`] if
    /// it keeps no bubbles, [`StoreError::InTrash`] in a bubble in the trash.
    fn put_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        let put = match not_kept(ns) {
            None => Ok(self.put(ty, id, bytes)),
            Some(refused) => Err(refused),
        };
        async move { put?.await }
    }

    /// Stores the object `bytes` of type `ty`, whose id is `id`, given with `frame`, in the
    /// namespace `ns`: in the public namespace, what [`put_frame`](Self::put_frame) does.
    ///
    /// The default calls `put_frame` in the public namespace, and
    /// [`put_in`](Self::put_in), without the frame, in a region's.
    ///
    /// # Errors
    ///
    /// Those of [`put_in`](Self::put_in).
    fn put_frame_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        async move {
            if ns.is_public() {
                self.put_frame(ty, id, bytes, frame).await
            } else {
                drop(frame);
                self.put_in(ns, ty, id, bytes).await
            }
        }
    }

    /// The object named `id` in the namespace `ns`, or `None` if the store doesn't hold it
    /// there (promises 4 and 10): in the public namespace, what [`get`](Self::get) does.
    ///
    /// The default calls `get` in the public namespace, and refuses every region's with
    /// [`StoreError::NoRegions`] and every bubble's with [`StoreError::NoBubbles`].
    ///
    /// # Errors
    ///
    /// Those of [`get`](Self::get); [`StoreError::NoRegions`] if the store keeps no
    /// regions, [`StoreError::NoBubbles`] if it keeps no bubbles, [`StoreError::InTrash`] in
    /// a bubble in the trash.
    fn get_in(
        &self,
        ns: &Namespace,
        id: Hash,
    ) -> impl Future<Output = Result<Option<Stored>, StoreError>> + Send {
        let get = match not_kept(ns) {
            None => Ok(self.get(id)),
            Some(refused) => Err(refused),
        };
        async move { get?.await }
    }

    /// The frame of the object named `id` in the namespace `ns`, or `None` if the store
    /// doesn't hold it there: in the public namespace, what [`frame`](Self::frame) does.
    ///
    /// The default calls `frame` in the public namespace, and reads the object with
    /// [`get_in`](Self::get_in) in a region's, and gives it in a frame of its own, whole.
    ///
    /// # Errors
    ///
    /// Those of [`get_in`](Self::get_in).
    fn frame_in(
        &self,
        ns: &Namespace,
        id: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
        async move {
            if ns.is_public() {
                return self.frame(id).await;
            }
            match self.get_in(ns, id).await? {
                Some(stored) => whole_frame(id, &stored).map(Some),
                None => Ok(None),
            }
        }
    }

    /// Whether the store holds the object named `id` in the namespace `ns`: exactly when
    /// [`get_in`](Self::get_in) would return it (promises 5 and 10). In the public
    /// namespace, what [`has`](Self::has) does.
    ///
    /// The default calls `has` in the public namespace, and refuses every region's with
    /// [`StoreError::NoRegions`] and every bubble's with [`StoreError::NoBubbles`].
    ///
    /// # Errors
    ///
    /// Those of [`has`](Self::has); [`StoreError::NoRegions`] if the store keeps no
    /// regions, [`StoreError::NoBubbles`] if it keeps no bubbles, [`StoreError::InTrash`] in
    /// a bubble in the trash.
    fn has_in(
        &self,
        ns: &Namespace,
        id: Hash,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send {
        let has = match not_kept(ns) {
            None => Ok(self.has(id)),
            Some(refused) => Err(refused),
        };
        async move { has?.await }
    }

    /// Whether the store holds each of the objects named `ids` in the namespace `ns`, in
    /// the order given: for each id what [`has_in`](Self::has_in) would answer, an id given
    /// twice answered twice (promises 5 and 10).
    ///
    /// A store answers them together where it can: on a disk, in one read of its index for
    /// many ids, where a call of each would make one read of each. The default asks
    /// [`has_in`](Self::has_in) of one id after another.
    ///
    /// # Errors
    ///
    /// Those of [`has_in`](Self::has_in).
    fn has_many_in(
        &self,
        ns: &Namespace,
        ids: &[Hash],
    ) -> impl Future<Output = Result<Vec<bool>, StoreError>> + Send {
        async move {
            let mut held = Vec::with_capacity(ids.len());
            for id in ids {
                held.push(self.has_in(ns, *id).await?);
            }
            Ok(held)
        }
    }

    /// The regions whose namespaces hold something: an object, a record of the region
    /// ([`region_records_prefix`](crate::region_records_prefix)), or what a drop of the
    /// region stopped half way left. In the order of their ids, each once.
    ///
    /// The default holds none: a store that keeps no regions.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the store fails.
    fn regions_held(&self) -> impl Future<Output = Result<Vec<RegionId>, StoreError>> + Send {
        std::future::ready(Ok(Vec::new()))
    }

    /// Drops the namespace of `region`, whole: every object put in it, and every record whose
    /// key starts with [`region_records_prefix`](crate::region_records_prefix)`(region)`.
    /// Afterwards the region holds nothing, as if nothing had ever been put in it, and
    /// [`regions_held`](Self::regions_held) no longer names it. The only removal a store
    /// makes: for a region removed from its repository, once its contents were copied where
    /// they belong.
    ///
    /// Done again, it finishes a drop that stopped half way, and changes nothing after one
    /// that ended. Calls in the region's namespace while it is dropped may find its objects
    /// or not.
    ///
    /// The default drops nothing: a store that keeps no regions holds none.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the store fails: then the drop may have happened in part,
    /// and doing it again finishes it.
    fn drop_region(
        &self,
        region: &RegionId,
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        let _ = region;
        std::future::ready(Ok(()))
    }

    /// Makes ready the store of the public part of `bubble`, which holds nothing yet, so
    /// that the first put in it does not pay for its making: for a workspace just made. It
    /// changes nothing a call sees: the bubble holds nothing, before as after. A bubble in
    /// the trash is refused with [`StoreError::InTrash`]. A store may answer once the
    /// making is under way, and finish it aside: a call in the bubble then waits for it.
    ///
    /// The default does nothing: a store that keeps no bubbles, or makes nothing for one,
    /// has nothing to make ready.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the store fails: the first put in the bubble then makes
    /// what it needs, as it would have.
    fn make_bubble(
        &self,
        bubble: &BubbleId,
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        let _ = bubble;
        std::future::ready(Ok(()))
    }

    /// Opens ahead what the reads in the public namespaces of `bubbles` need, at once: for
    /// a call about to read in several bubbles, as a round of lands reads in the bubbles of
    /// its members, so that its reads do not open them one after the other. It changes
    /// nothing a call sees, and makes nothing: a bubble never put in, or in the trash, is
    /// passed over.
    ///
    /// The default does nothing: a store that keeps no bubbles, or opens nothing for one,
    /// has nothing to open.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the store fails: a read that needs what did not open then
    /// tries again, and fails if it fails again.
    fn open_bubbles(
        &self,
        bubbles: &[BubbleId],
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        let _ = bubbles;
        std::future::ready(Ok(()))
    }

    /// Puts each of `bubbles` in the trash, with what it holds (promise 13): from then on,
    /// every call in its namespaces is refused with [`StoreError::InTrash`], and its
    /// objects and its records stay as they are, until [`restore_bubble`](Self::restore_bubble)
    /// or [`remove_bubbles`](Self::remove_bubbles). A bubble that holds nothing goes to the
    /// trash too, and one in the trash already stays there.
    ///
    /// For a workspace dropped: once the metadata says so, so that no workspace that is not
    /// dropped ever has its bubble in the trash. A store that defers durability makes what
    /// it answered before durable first, as a drop is not undone by a power cut.
    ///
    /// The default does nothing: a store that keeps no bubbles holds none.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the store fails: then each bubble may be in the trash or
    /// not, and doing it again finishes.
    fn drop_bubbles(
        &self,
        bubbles: &[BubbleId],
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        let _ = bubbles;
        std::future::ready(Ok(()))
    }

    /// Brings `bubble` back from the trash, holding what it held when it was dropped
    /// (promise 13): `true`, or `false` if it is not in the trash (never dropped, removed
    /// from the trash, or restored already), and nothing changed.
    ///
    /// For a workspace brought back: before the metadata says so, so that no workspace that
    /// is not dropped ever has its bubble in the trash.
    ///
    /// The default restores nothing: a store that keeps no bubbles holds none.
    ///
    /// # Errors
    ///
    /// [`StoreError::BeingRemoved`] if a removal of the bubble began and was stopped: it is
    /// never brought back in part. [`StoreError::Failed`] if the store fails: then the
    /// bubble may be restored or not, and doing it again finishes.
    fn restore_bubble(
        &self,
        bubble: &BubbleId,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send {
        let _ = bubble;
        std::future::ready(Ok(false))
    }

    /// Removes for good each of `bubbles` that is in the trash (promise 13): every object
    /// of its namespaces, and every record whose key starts with
    /// [`bubble_records_prefix`](crate::bubble_records_prefix)`(bubble)`. A bubble that is
    /// not in the trash is left whole: this is how a store never removes the work of a
    /// workspace that was not dropped. The one removal of a bubble a store makes.
    ///
    /// The default removes nothing: a store that keeps no bubbles holds none.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the store fails: then a bubble may be removed in part,
    /// still in the trash, and doing it again finishes.
    fn remove_bubbles(
        &self,
        bubbles: &[BubbleId],
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        let _ = bubbles;
        std::future::ready(Ok(()))
    }

    /// The bubbles in the trash, in the order of their ids: those
    /// [`drop_bubbles`](Self::drop_bubbles) put there, and that were neither restored nor
    /// removed.
    ///
    /// The default holds none: a store that keeps no bubbles.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the store fails.
    fn bubbles_in_trash(&self) -> impl Future<Output = Result<Vec<BubbleId>, StoreError>> + Send {
        std::future::ready(Ok(Vec::new()))
    }

    /// How many bytes the objects of `bubble` take, in all its namespaces, in the trash or
    /// not: 0 for a bubble that holds nothing. What a store counts is its own (the bytes
    /// on its disk, or those of the objects): it only grows as objects are put, and is what
    /// a person weighs to decide what to drop.
    ///
    /// The default is 0: a store that keeps no bubbles holds none.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the store fails.
    fn bubble_bytes(
        &self,
        bubble: &BubbleId,
    ) -> impl Future<Output = Result<u64, StoreError>> + Send {
        let _ = bubble;
        std::future::ready(Ok(0))
    }
}

/// The refusal of a call in `ns` by a store that keeps neither regions nor bubbles: `None`
/// in the public namespace.
fn not_kept(ns: &Namespace) -> Option<StoreError> {
    match (ns.bubble(), ns.region()) {
        (Some(bubble), _) => Some(StoreError::NoBubbles { bubble: *bubble }),
        (None, Some(region)) => Some(StoreError::NoRegions {
            region: region.clone(),
        }),
        (None, None) => None,
    }
}

/// Checks that an object of type `ty`, named `id`, may live in the namespace `ns`, as
/// promises 10 and 12 say: every type in the public namespace and in a bubble's public part,
/// only the bytes of files in a region's, in a bubble or not. A store that keeps regions
/// calls it before it stores anything in a region.
///
/// # Errors
///
/// [`StoreError::NotInRegion`] for an object of a type that lives only in the public
/// namespace, given in a region's.
pub fn check_namespace(ns: &Namespace, ty: ObjectType, id: Hash) -> Result<(), StoreError> {
    match ns.region() {
        Some(region) if !ns.admits(ty) => Err(StoreError::NotInRegion {
            ty,
            id,
            region: region.clone(),
        }),
        _ => Ok(()),
    }
}

/// What [`put`](ObjectBackend::put) did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Put {
    /// The object was not there: it is now, durably.
    Stored,
    /// The object was there already; nothing was stored.
    AlreadyThere,
}

/// What [`set_record`](ObjectBackend::set_record) did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SetOnce {
    /// The key had no value: it has this one now, durably.
    Stored,
    /// The key held this same value already; nothing was stored.
    Same,
}

/// An object, as [`get`](ObjectBackend::get) returns it.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Stored {
    /// Its type.
    pub ty: ObjectType,
    /// Its bytes, which hash to its id under its type.
    pub bytes: Vec<u8>,
}

/// Shows the type and the length, not the bytes, which may be megabytes.
impl std::fmt::Debug for Stored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Stored({:?}, {} bytes)", self.ty, self.bytes.len())
    }
}

/// The frame of `stored`, the object `id`, whole.
///
/// # Errors
///
/// [`StoreError::ObjectTooLong`] if its bytes are longer than a frame holds, which no store
/// takes.
fn whole_frame(id: Hash, stored: &Stored) -> Result<Vec<u8>, StoreError> {
    let too_long = || StoreError::ObjectTooLong {
        ty: stored.ty,
        id,
        len: stored.bytes.len(),
    };
    let raw_len = u32::try_from(stored.bytes.len()).map_err(|_| too_long())?;
    let frame = Frame {
        id,
        tag: stored.ty.tag(),
        codec: Codec::None,
        raw_len,
        payload: &stored.bytes,
    };
    let mut bytes = Vec::new();
    frame::encode(&frame, &mut bytes).map_err(|_| too_long())?;
    Ok(bytes)
}

/// Checks an object given to [`put`](ObjectBackend::put) as promise 2 says: its length
/// first, which costs nothing, then its hash. Every implementation refuses as this does
/// before storing anything, so that all refuse alike: most call it; one whose storage
/// hashes the bytes anyway may check the length the same way and leave the hash to it,
/// with the same errors, so as to hash each object once.
///
/// # Errors
///
/// [`StoreError::ObjectTooLong`], then [`StoreError::WrongId`].
pub fn check_object(ty: ObjectType, id: Hash, bytes: &[u8]) -> Result<(), StoreError> {
    // A `u32` fits in a `usize` on every platform Urd runs on.
    let max = usize::try_from(MAX_PAYLOAD_LEN).unwrap_or(usize::MAX);
    if bytes.len() > max {
        return Err(StoreError::ObjectTooLong {
            ty,
            id,
            len: bytes.len(),
        });
    }
    let actual = ty.hash(bytes);
    if actual != id {
        return Err(StoreError::WrongId {
            ty,
            given: id,
            actual,
        });
    }
    Ok(())
}

/// Checks a record key against the limits of promise 6.
///
/// # Errors
///
/// [`StoreError::InvalidKey`] if `key` is empty or longer than [`MAX_KEY_LEN`].
pub fn check_key(key: &[u8]) -> Result<(), StoreError> {
    if key.is_empty() || key.len() > MAX_KEY_LEN {
        return Err(StoreError::InvalidKey { len: key.len() });
    }
    Ok(())
}

/// Checks the keys given to [`records`](ObjectBackend::records): their number first, then
/// each key against the limits of promise 6, in order.
///
/// # Errors
///
/// [`StoreError::TooManyKeys`] past [`MAX_RECORDS_READ`] keys, then
/// [`StoreError::InvalidKey`] for the first key that is empty or longer than
/// [`MAX_KEY_LEN`].
pub fn check_keys(keys: &[Vec<u8>]) -> Result<(), StoreError> {
    if keys.len() > MAX_RECORDS_READ {
        return Err(StoreError::TooManyKeys {
            count: keys.len(),
            max: MAX_RECORDS_READ,
        });
    }
    keys.iter().try_for_each(|key| check_key(key))
}

/// Checks the records given to [`set_records`](ObjectBackend::set_records) against the
/// limits of promise 6, in order.
///
/// # Errors
///
/// For the first record outside them, [`StoreError::InvalidKey`] or
/// [`StoreError::ValueTooLong`], as [`check_record`] says.
pub fn check_records(records: &[(Vec<u8>, Vec<u8>)]) -> Result<(), StoreError> {
    records
        .iter()
        .try_for_each(|(key, value)| check_record(key, value))
}

/// Checks a record given to [`set_record`](ObjectBackend::set_record) against the limits of
/// promise 6: the key first, then the value.
///
/// # Errors
///
/// [`StoreError::InvalidKey`], then [`StoreError::ValueTooLong`].
pub fn check_record(key: &[u8], value: &[u8]) -> Result<(), StoreError> {
    check_key(key)?;
    if value.len() > MAX_VALUE_LEN {
        return Err(StoreError::ValueTooLong {
            key: key.to_vec(),
            len: value.len(),
        });
    }
    Ok(())
}
