//! A repository's stores in one directory on one disk.
//!
//! The rest of Urd reaches objects and set-once records through [`ObjectBackend`], and the
//! small mutable state of a repository through [`MetaBackend`]. On one machine, both live
//! in one directory, which this crate lays out, marks with its format and locks, so that
//! one process at a time writes to it, while any number of others may read it when none
//! writes. [`Local`] opens the two stores in it together: objects in a [`SegStore`],
//! records and everything else in a [`LocalMeta`].
//!
//! It knows nothing of changesets, trees or working copies: the layers above give objects
//! and keys their meaning. It reaches the disk only through [`Env`], so that its
//! tests run it in the simulation, where power cuts and disk errors come from a seed.
//!
//! # The directory
//!
//! A repository is one directory, which the caller names:
//!
//! | Name | What it is |
//! |---|---|
//! | `format` | the format mark: the 12 ASCII bytes `urd-local 1\n` ([`FORMAT_MARK`]) |
//! | `lock` | the lock file: empty, never removed, never renamed |
//! | `intent` | the turnstile of the lock, a lock file of its own: empty, never removed, never renamed; made by the first opening that passes it, as `lock` is |
//! | `objects/` | the store of objects, a [`SegStore`] |
//! | `meta/` | the metadata store, a [`LocalMeta`], whose file is `meta.redb`; it holds the records, the index of the store of objects, and the state of the layers above |
//! | `meta/raft/` | in a repository whose metadata is a group, the group's log and snapshot (see [The metadata as a group](#the-metadata-as-a-group)) |
//! | `regions/<id>/` | the store of objects of the region `<id>`, a [`SegStore`]: made by the first put in the region (see [Regions](#regions)) |
//! | `bubbles/<id>/objects/` | the store of objects of the public part of the bubble `<id>` (32 hexadecimal digits), a [`SegStore`]: made by the first put in it (see [Bubbles](#bubbles)) |
//! | `bubbles/<id>/regions/<region>/` | the store of objects of the namespace of the region `<region>` in the bubble `<id>`, a [`SegStore`]: made by the first put in it |
//! | `trash/<id>/` | the folder of the bubble `<id>`, dropped: as it was in `bubbles/` |
//!
//! Other programs of Urd may keep files of their own in the directory. This crate ignores
//! every name it does not own: it never lists, reads or removes them.
//!
//! # The format mark
//!
//! `format` says that the directory is a repository, and of which format. It is the commit
//! point of [`Local::init`], written last: a directory without it is not a repository,
//! whatever else it holds. [`Local::open`] reads it first, under the lock, and refuses
//! anything but the exact mark with [`OpenError::UnknownFormat`], which carries the first
//! 64 bytes it found: no guess, and no repair.
//!
//! A later version that changes the layout, or the format of a store, writes another mark
//! (`urd-local 2\n`), so that this version refuses its repositories rather than misread
//! them; its error shows the mark found, from which a user can tell that a later Urd made
//! the repository. That version reads the marks of the formats it knows; when it upgrades a
//! repository, it writes the new mark last, as `init` does, so that a crash midway leaves
//! the old mark on a repository the old version can still read.
//!
//! # Making a repository, and what a crash leaves
//!
//! [`Local::init`] makes `<dir>` (its parent must exist: only `<dir>` is made), and makes
//! its entry durable by syncing the parent, whether it made `<dir>` or found it. It takes
//! the lock, makes the two stores (each makes its directory durable in `<dir>` before it is
//! used), and writes `format` last: the mark under the name `format.new`, synced, renamed to
//! `format`, then `<dir>` synced. So `format` is always whole, or missing.
//!
//! A crash may stop `init` at any point. A half-made repository, `<dir>` without `format`,
//! can then hold only:
//!
//! - `lock` and `intent`, empty;
//! - `objects/`, empty: no object is put before `format` is written;
//! - `meta/`, empty, or with `meta.redb.new` (a metadata store being made, which the next
//!   making replaces) or `meta.redb` (an empty store);
//! - `format.new`, holding any part of the mark;
//! - whatever names that were there before, which `init` never touches.
//!
//! [`Local::init`] runs again on it, and finishes it: it opens what is there as it is,
//! overwrites `format.new`, and gives the same repository as a run without a crash. If a
//! store there does not open, it fails with an error that says so and names the store's
//! directory or file ([`OpenError::Objects`], [`OpenError::Meta`]), and removes nothing: it
//! never deletes what it did not make in the same call.
//!
//! # The lock
//!
//! Every opening takes the lock of `lock` (see [`Fs::try_lock`](urd_env::Fs::try_lock)),
//! after its turnstile (below), before it reads or writes anything else in the directory,
//! `format` included, and the repository holds it until [`Local::close`], or until its last
//! clone is dropped:
//!
//! - [`Local::init`] and [`Local::open`] take it **alone**: a repository that may write
//!   excludes every other opening, whether it writes or reads;
//! - [`Local::open_reading`] takes it **shared**, with any number of other readers and no
//!   writer: see [Reading only](#reading-only) for the one case where it takes it alone.
//!
//! So a reader always sees a repository that no writer is changing.
//!
//! **The turnstile.** A shared lock alone keeps no queue: readers that keep coming would
//! keep a writer out for as long as one of them holds the lock at each of its tries. So
//! every opening passes a turnstile first, the lock of `intent`:
//!
//! - **a writer** takes `intent` alone, then `lock` alone, and frees `intent` as soon as it
//!   holds `lock` (or gave up on it);
//! - **a reader** takes `intent` shared, frees it at once, then takes `lock` shared.
//!
//! A writer that waits for `lock` holds `intent`, so the readers that come after it wait at
//! the turnstile, and it waits only for those already past it: about one command. Then the
//! readers pass, and wait for `lock` until the writer closes. Writers among themselves are
//! in no order.
//!
//! This order can't deadlock: a writer that holds `intent` waits only for the holders of
//! `lock`, who passed `intent` already; and nobody waits for `intent` while holding `lock`,
//! as a reader frees `intent` before it takes `lock`, and a reader that must take the lock
//! alone (see [Reading only](#reading-only)) frees its shared hold first.
//!
//! When another holds the turnstile or the lock in a way that excludes the opening, it
//! tries again every [`LOCK_RETRY`] (50 ms) of the environment's time until
//! [`Options::with_lock_wait`] has passed, one wait for both, by default at once, then
//! fails with [`OpenError::Busy`], which names `lock` either way. Nothing else is tried
//! again.
//!
//! The two stores are opened only under the lock, and closed before it is freed: when the
//! last clone is dropped without a close, a task of the repository closes them, then frees
//! the lock. The system frees the locks of a process that ends, however it ends, `intent`
//! as well as `lock`, so neither is ever left behind to remove by hand, and a writer that
//! dies at the turnstile holds up nobody.
//!
//! # The index of the objects
//!
//! The store of objects keeps its index in the metadata store, under the keys that start
//! with [`OBJECT_INDEX_PREFIX`] (see [`urd_segstore::Index`]), so that opening a
//! repository reads no segment after a clean close, and only what follows the index's mark
//! after a crash. So the metadata store opens first, and is given to the store of objects;
//! at a close, the store of objects writes the entries it holds in memory and closes, and
//! only then does the metadata store close. Nothing but the store of objects may write under
//! the prefix.
//!
//! The lock binds only those who take it, which every program of Urd does. Opening a
//! directory that is no repository leaves an empty `intent` and an empty `lock` in it, as
//! the lock is taken before anything is read.
//!
//! # Reading only
//!
//! [`Local::open`] opens both stores for writing, and that writes and syncs even when the
//! command then only reads: the metadata store marks its file as in use and clears the mark
//! at the close, and the store of objects syncs its last segment and its directory.
//! [`Local::open_reading`] is for a command that writes nothing. It takes the lock shared
//! and reads `format` as `open` does, then opens both stores for reading only
//! ([`LocalMeta::open_reading`], [`SegStore::open_reading`]): after a clean close it writes
//! no byte and syncs nothing, and every write is refused ([`CallError::ReadOnly`] for an
//! object or a record, [`urd_meta::MetaError::ReadOnly`] for a transaction). Readers share
//! the files of the stores, each opened for reading only; the metadata store reads its file
//! through its own storage, so its database takes no lock of its own.
//!
//! A repository that a crash left is repaired first: its metadata store, marked as in use,
//! does not open for reading. The metadata store's mark says enough for both stores: a
//! process that wrote to either opened the metadata store for writing, which marked it,
//! and its clean close clears the mark only once the store of objects is closed, every put
//! answered or failed, every entry written. A repair writes, and a reader never writes
//! under a shared hold, so the reader that finds the mark:
//!
//! 1. closes what it opened, and frees its shared hold;
//! 2. takes the lock alone, through the turnstile as a writer does, waiting a whole
//!    [`Options::with_lock_wait`] again: the wait for the shared hold was for a writer, and
//!    this one is for the other readers of the same crash, one of which repairs while the
//!    others wait. So it waits at most twice the wait in all;
//! 3. **checks again**, as another process may have repaired the repository, or written to
//!    it, between 1 and 2: if the stores now open for reading, it reads; otherwise it
//!    repairs them, opening both for writing (see [`SegStore::open`] for the store of
//!    objects, which writes the entries of the frames past its index's mark as it closes),
//!    closing them, and opening them for reading. If the disk stops the metadata store
//!    meanwhile, as those entries may, the store closes as a crash would, still to repair,
//!    and the opening fails with the error that stopped it;
//! 4. keeps the lock alone until it closes. It does not turn it into a shared hold again:
//!    the systems do that by freeing it first, which would let a writer in under its reads.
//!
//! A writer that slips in between 1 and 2 changes nothing to this: step 3 opens the stores
//! afresh, and sees what it wrote.
//!
//! # Objects and records
//!
//! [`Local`] is an [`ObjectBackend`]. An object is a frame of the store of objects, and its
//! type is the tag of the frame: a frame whose tag is no type's, found when reading, is
//! reported as damage ([`CallError`]), never as an absent object.
//!
//! A `put` refuses as [`urd_store::check_object`] does, before anything reaches the disk,
//! but hashes the object once: it checks the length itself, and the store of objects, which
//! hashes the bytes anyway, checks the id; its refusals become the contract's
//! ([`StoreError::ObjectTooLong`], [`StoreError::WrongId`]). On a closed repository, or a
//! store of objects stopped by the disk, the failure comes before the check of the id.
//!
//! The store of objects compresses each object with zstd when that saves enough, at a level
//! per type ([`urd_segstore::Options::with_compression_of`]): the nodes of trees, roots and
//! shards, at a fast level ([`TREE_LEVEL`]), since their bytes are mostly ids, which are
//! random, and a slower level gains little on them for much more time; contents, chunks,
//! changesets and lists of file changes at zstd's default level. Reading does not depend on
//! the levels: a repository written at any of them reads the same.
//!
//! A set-once record lives in the metadata store, under the key `once/` followed by the
//! record's key ([`RECORD_PREFIX`]). Setting it is one transaction, "if the key is absent,
//! put it"; when the key is taken, its value is read and compared: equal, the answer is
//! [`SetOnce::Same`], else [`StoreError::RecordConflict`]. Many records are read in one read
//! of the metadata store ([`MetaBackend::get_many`]): one blocking work and one read
//! transaction for all of them, where a read of each would make one of each. The metadata
//! store takes keys long enough for the prefix and the longest record key. [`Local::meta`] gives it for
//! everything else; nothing but the records may write under `once/`, nothing but the store
//! of objects under `objects/`, nothing but the stores of the regions under `regions/`, and
//! nothing but the stores of the bubbles and their trash under `bubbles/` and
//! `bubbletrash/`.
//!
//! # Regions
//!
//! [`Local`] keeps regions ([`ObjectBackend::put_in`] and the rest, see
//! [`urd_store::Namespace`]). The public namespace is the store of objects in `objects/`,
//! as it always was: a repository that never puts in a region is the same, byte for byte,
//! as before regions, and the format mark stays. Each region has a store of objects of its
//! own, in `regions/<id>/`, whose index lives in the metadata store under the keys that
//! start with [`REGION_INDEX_PREFIX`], the region's id, then `/`: nothing else may write
//! there.
//!
//! A region's store is made by the first put in it: `regions/` is made, and made durable in
//! `<dir>`, then the store makes its own directory durable in it. It is opened at the first
//! call that needs it, under the lock the repository holds, for writing in a repository
//! open for writing and for reading only in one open for reading; a read of a region whose
//! store was never made finds nothing, and makes nothing. Every store open is closed at the
//! close, before the metadata store, as it writes the entries of its index as it closes; a
//! barrier syncs each before the metadata store commits, as it syncs the public one. After
//! a crash, a region's store recovers what follows its index's mark when it is next opened
//! for writing; one opened for reading scans it, and writes nothing.
//!
//! A region is dropped whole ([`ObjectBackend::drop_region`]) in three steps, each durable
//! before the next: its store is closed and its directory renamed to `regions/.<id>` (no
//! region's id starts with `.`), so that no call reads it any more; the keys of its index
//! and its records ([`urd_store::region_records_prefix`]) are deleted from the metadata
//! store; the renamed directory is removed. A drop stopped anywhere leaves a directory or
//! keys that [`ObjectBackend::regions_held`] names, and the same drop again finishes it.
//!
//! An older version of this crate ignores `regions/` and the keys of their indexes, as it
//! ignores every name it does not own: it sees the public namespace alone.
//!
//! # Bubbles
//!
//! [`Local`] keeps bubbles ([`urd_store::Namespace::Bubble`] and
//! [`urd_store::Namespace::BubbleRegion`]), as it keeps regions: each namespace of a bubble
//! is a store of objects of its own, made by the first put in it or by
//! [`ObjectBackend::make_bubble`], which starts its first segment too, on a task of its own
//! that the first call needing the store waits for, never by a read, opened at the first
//! call that needs it or ahead, several at once, by [`ObjectBackend::open_bubbles`], synced
//! by a barrier if it was put in since the last one, several at once, and closed by the
//! close. Stores open side by side: an opening waits for no other, only for another opening
//! of the same store. At most [`Options::open_bubbles`] stores stay open: past that,
//! opening one closes, each synced first, those no call took for the longest time, never
//! one a call holds. A bubble's stores
//! are in its folder, `bubbles/<id>/`: its public part in `objects/`, a region's namespace
//! in it in `regions/<region>/`. Their indexes live in the metadata store under the keys
//! that start with [`BUBBLE_INDEX_PREFIX`], the bubble's id, `/`, then the same names:
//! `objects/` or `regions/<region>/`. A bubble's records are records like the others,
//! under `once/` and the bubble's prefix ([`urd_store::bubble_records_prefix`]).
//!
//! A bubble goes through a trash, and the key [`BUBBLE_TRASH_PREFIX`] and its id, in the
//! metadata store, says that it is there: while the key is there, no store of the bubble
//! opens, and every call in its namespaces is refused with [`StoreError::InTrash`]. The key
//! holds `dropped`, or `removing` once a removal began.
//!
//! - A drop ([`ObjectBackend::drop_bubbles`]) writes the key, makes it durable with all
//!   that came before it (a barrier, in a repository that defers), closes the bubble's
//!   stores, each synced, and renames its folder to `trash/<id>/`, durably.
//! - A restore ([`ObjectBackend::restore_bubble`]) renames the folder back to `bubbles/`,
//!   durably, then deletes the key. It refuses a bubble whose key says `removing`, with
//!   [`StoreError::BeingRemoved`]: part of it may be gone.
//! - A removal ([`ObjectBackend::remove_bubbles`]), of a bubble whose key is there and no
//!   other, sets the key to `removing` and makes it durable with all that came before;
//!   then removes the folder, from the trash, or from `bubbles/` if a crash stopped the
//!   drop before it moved; then the keys of the bubble's indexes and its records; and the
//!   key of the trash last.
//!
//! A power cut anywhere leaves a bubble whole, out of the trash or in it, or being removed,
//! and the same call again finishes. A folder is never renamed onto another: a drop or a
//! restore that finds both fails rather than lose one. An older version of this crate
//! ignores `bubbles/`, `trash/` and their keys, as it ignores every name it does not own.
//!
//! # Durability, and errors of the disk
//!
//! A `put` or a `set_record` that returned survives a power cut: each store answers only
//! once what it wrote is durable, and this crate never answers before its store. A
//! repository opened to defer durability answers once applied, and its barrier makes it
//! durable: see below.
//!
//! After an error of the disk, the store that met it stops, in its own way: the store of
//! objects refuses every later put and get, the metadata store every later call, each until
//! it is opened again. Both are fail-stop: after a failed sync nobody knows what the disk
//! holds, and only opening finds out. [`Local`] adds nothing: a call to a stopped store
//! fails with [`StoreError::Failed`], whose cause, a [`CallError`], says which store
//! stopped and why, while the other store may go on. The remedy is to
//! [close](Local::close) the repository and open it again.
//!
//! # Deferring durability to a barrier
//!
//! Each call of a store that answers once durable pays its own syncs, and the layers above
//! make their calls one after the other: a commit of ten files would sync the disk about
//! thirty times. A repository opened for writing with [`Options::with_defer`] instead
//! answers its puts, its records and the transactions of its metadata store once they are
//! **applied**: every later call sees them, and none is promised to the disk yet.
//! [`Local::barrier`] makes everything answered before it durable, in this order:
//!
//! 1. the store of objects syncs what it wrote: its segment, and its directory if the
//!    session made a segment ([`SegStore::sync`]); so does the store of each region open;
//! 2. the index of the store of objects takes the entries of those frames, so that its
//!    mark is where the barrier is;
//! 3. the metadata store commits durably, in two phases, every transaction held back and
//!    the index's entries, in one commit ([`LocalMeta::barrier`]).
//!
//! So the metadata moves in one step: after a power cut it is as the last barrier left it,
//! or as the one in flight would have, never a part of it; and the objects written since
//! may be there or not, as nothing durable names them. **No durable commit of the metadata
//! comes before the objects it may name are synced**, whatever the callers do: in a
//! repository that defers, the metadata store commits durably only at a barrier and at the
//! close, each after the objects' sync; a put waits while a barrier runs, so that no object
//! is answered between the objects' sync and the metadata's commit; and if the objects'
//! sync fails, the metadata store is abandoned ([`LocalMeta::abandon`]): what it held back
//! never becomes durable. A barrier with nothing held back syncs nothing.
//!
//! **A drop of a region is a barrier first**, and again before its folder goes: what it
//! does to the disk is not undone by a power cut, so what came before it must not be either.
//!
//! **A close is a barrier first**: the objects synced and their entries written, then the
//! metadata store's close commits all it held back in its own commit. If that fails, the
//! close says so: a repository that held back writes never closes with `Ok` unless they are
//! durable.
//!
//! **Safe only alone.** A repository that writes holds the lock alone, so that no other
//! process sees a state a power cut could still undo; [`Local`] always takes it. A
//! repository opened for reading writes nothing, and the option changes nothing for it.

//! # The metadata as a group
//!
//! A repository opened with [`Options::with_group`] keeps its metadata as the state of a
//! group of one voter, a [`RaftMeta`]: every transaction of the metadata store, those of
//! the records and of the indexes of the stores of objects included, is an entry of the
//! group's log, durable before it is applied, then applied to the same `meta.redb` in the
//! log's order. A repository whose metadata is not a group yet is converted in place by
//! that opening: its log is made beside the store, in `meta/raft/`, and no data moves. Once
//! a group, a repository always opens as one, whatever the options ask: a write that
//! bypassed the log would part the store from it.
//!
//! The order of durable writes changes, and so does a barrier:
//!
//! - **No entry of the log becomes durable before the objects written before it**: before
//!   each durable write of the log, the stores of objects sync what they wrote, the
//!   permanent store, each region's open and each bubble's put in since
//!   ([`SegStore::sync_segments`], which does not wait for their indexes, whose own
//!   transactions go through the same log).
//! - A transaction is answered once its entry is durable, committed and applied: in a
//!   repository that defers durability, a barrier is left only the objects answered since
//!   the last write of the log to sync, and a power cut keeps every transaction answered.
//!   It then asks the group, which writes nothing but fails once the group stopped, as a
//!   plain store's barrier fails once a commit failed: after a write of the log failed, or
//!   the consensus stopped, no answer held back for a barrier is given until the
//!   repository is opened again.
//! - The store applies the entries held back, without a sync, with the group's record of
//!   what it applied in the same commit; after a crash, the group applies again what the
//!   log holds after that record (see the crate `urd-raft`).
//!
//! A repository opened for reading reads `meta.redb` as a plain store does. A clean close
//! of the group made every transaction it answered durable there; a crash left the store
//! to repair, and the repair opens the group, which applies its log again: either way,
//! the reads see every transaction answered.
//!
//! The group's log syncs the stores of objects through a hook that holds them weakly: the
//! stores hold the group, and a cycle would keep them, and the environment they hold,
//! alive once every handle of the repository is gone, as when a task that held one is
//! dropped unfinished.

/// Whether the deliberate bug `$bug` is on: always `false` without the feature `bugs`.
#[cfg(feature = "bugs")]
macro_rules! planted {
    ($options:expr, $bug:ident) => {
        $options.bug == Some($crate::Bug::$bug)
    };
}

/// Whether the deliberate bug `$bug` is on: always `false` without the feature `bugs`.
#[cfg(not(feature = "bugs"))]
macro_rules! planted {
    ($options:expr, $bug:ident) => {{
        let _ = &$options;
        false
    }};
}

mod activity;
mod bubbles;
mod error;
mod layout;
mod lock;
mod meta;
mod options;
mod regions;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use tokio::sync::{RwLock, mpsc, oneshot};
use urd_env::{Env, LockKind, LockOf};
use urd_meta::{Cond, KeyRange, LocalMeta, MetaBackend, Outcome, Txn, Write};
use urd_raft::{GroupOptions, RaftMeta};

use meta::Meta;
use urd_segstore::SegStore;
use urd_store::{
    BubbleId, Namespace, ObjectBackend, Put, RegionId, SetOnce, StoreError, Stored, check_key,
    check_keys, check_namespace, check_record, check_records,
};
use urd_types::Hash;
use urd_types::frame::MAX_PAYLOAD_LEN;
use urd_types::object::ObjectType;

pub use activity::{Activity, BarrierDoing};
pub use error::{CallError, OpenError, is_damage};
pub use layout::{
    FORMAT_DRAFT, FORMAT_FILE, FORMAT_MARK, INTENT_FILE, LOCK_FILE, META_DIR, OBJECTS_DIR,
};
pub use lock::LOCK_RETRY;
#[cfg(feature = "bugs")]
pub use options::Bug;
pub use options::{OPEN_BUBBLES, Options, TREE_LEVEL};

use bubbles::{Bubbles, bubble_failed};
use layout::MAX_FOUND;
use lock::Refused;
use regions::{Regions, index_prefix, region_failed};

/// What the key of a set-once record starts with in the metadata store.
pub const RECORD_PREFIX: &[u8] = b"once/";

/// What the keys of the index of the store of objects start with in the metadata store.
pub const OBJECT_INDEX_PREFIX: &[u8] = b"objects/";

/// What the keys of the indexes of the stores of the regions start with in the metadata
/// store: the region's id follows, then `/`.
pub const REGION_INDEX_PREFIX: &[u8] = b"regions/";

/// The name of the directory of the stores of the regions: the store of a region is in the
/// directory named by its id, in it.
pub const REGIONS_DIR: &str = "regions";

/// What the keys of the indexes of the stores of the bubbles start with in the metadata
/// store: the bubble's id follows, then `/`, then the name of the store's folder in the
/// bubble's, `objects/` or `regions/<region>/` (see [Bubbles](crate#bubbles)).
pub const BUBBLE_INDEX_PREFIX: &[u8] = b"bubbles/";

/// What the key of the metadata store that says a bubble is in the trash starts with: the
/// bubble's id follows (see [Bubbles](crate#bubbles)).
pub const BUBBLE_TRASH_PREFIX: &[u8] = b"bubbletrash/";

/// The name of the directory of the bubbles: each bubble's stores are in the directory
/// named by its id, in it.
pub const BUBBLES_DIR: &str = "bubbles";

/// The name of the directory of the trash: a bubble dropped is moved there whole, in the
/// directory named by its id.
pub const TRASH_DIR: &str = "trash";

/// A repository in one directory: see the [crate documentation](crate).
///
/// Cheap to clone: clones share one repository, and the lock. It is an [`ObjectBackend`],
/// and [`Local::meta`] gives its metadata store.
pub struct Local<E: Env> {
    inner: Arc<Inner<E>>,
}

impl<E: Env> Clone for Local<E> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

struct Inner<E: Env> {
    dir: PathBuf,
    stores: Stores<E>,
    /// Whether it was opened for writing: one opened for reading refuses every write.
    writable: bool,
    closed: AtomicBool,
    /// Asks the keeper of the lock to close the stores and free the lock. Dropped with the
    /// last clone, which asks the same.
    keeper: mpsc::UnboundedSender<Closed>,
}

/// The answer to a close.
type Closed = oneshot::Sender<Result<(), StoreError>>;

/// The two stores of a repository.
#[derive(Clone)]
struct Stores<E: Env> {
    objects: SegStore<E>,
    meta: Meta<E>,
    /// The stores of the regions, opened as calls come.
    regions: Arc<Regions<E>>,
    /// The stores of the bubbles, opened as calls come, and their trash.
    bubbles: Arc<Bubbles<E>>,
    /// Whether they defer durability to a barrier.
    defer: bool,
    /// The gate that a put passes while it runs, and that a barrier, or a close, shuts
    /// while it makes the stores durable: so no object is answered during a barrier, and
    /// no transaction that a barrier commits can name an object it did not sync.
    gate: Arc<RwLock<()>>,
    /// The options, for their deliberate bug.
    options: Options,
    /// What the puts and the barriers are doing.
    counts: Arc<activity::Counts>,
    /// In a group, what its log syncs before each durable write: held here, and only
    /// weakly by the log, which the stores hold.
    _for_log: Option<Arc<ForLog<E>>>,
}

/// The stores of objects, which a group syncs before each durable write of its log.
struct ForLog<E: Env> {
    objects: SegStore<E>,
    regions: Arc<Regions<E>>,
    bubbles: Arc<Bubbles<E>>,
}

impl<E: Env> Stores<E> {
    /// The two stores over `objects` and `meta`, of the repository in `dir`, opened with
    /// `options`.
    fn of(
        env: &E,
        dir: &Path,
        (objects, meta): (SegStore<E>, Meta<E>),
        options: &Options,
        writing: bool,
    ) -> Self {
        let regions = Arc::new(Regions::new(
            env.clone(),
            dir,
            options,
            meta.clone(),
            writing,
        ));
        let bubbles = Arc::new(Bubbles::new(
            env.clone(),
            dir,
            options,
            meta.clone(),
            writing,
        ));
        let for_log = match &meta {
            Meta::Group(group) => {
                let for_log = Arc::new(ForLog {
                    objects: objects.clone(),
                    regions: regions.clone(),
                    bubbles: bubbles.clone(),
                });
                group.set_before_flush(before_flush(Arc::downgrade(&for_log)));
                Some(for_log)
            }
            Meta::Plain(_) => None,
        };
        Self {
            objects,
            meta,
            regions,
            bubbles,
            defer: writing && options.defers(),
            gate: Arc::new(RwLock::new(())),
            options: options.clone(),
            counts: Arc::default(),
            _for_log: for_log,
        }
    }

    /// Opens the stores of the repository in `dir`; `half_made` says whether it has no
    /// `format`. The metadata store first, as it holds the index of the store of objects;
    /// if the store of objects fails, the metadata store is closed again.
    async fn open(
        env: &E,
        dir: &Path,
        options: &Options,
        half_made: bool,
    ) -> Result<Self, OpenError> {
        let meta_dir = dir.join(META_DIR);
        let meta = open_meta(env.clone(), &meta_dir, options)
            .await
            .map_err(|error| OpenError::Meta {
                file: meta_dir.join(urd_meta::LOCAL_FILE),
                half_made,
                error,
            })?;
        let objects_dir = dir.join(OBJECTS_DIR);
        let objects_options = options.objects(&meta).with_defer(options.defers());
        match SegStore::open(env.clone(), &objects_dir, objects_options).await {
            Ok((objects, _recovery)) => Ok(Self::of(env, dir, (objects, meta), options, true)),
            Err(error) => {
                // The error to report is the first one.
                let _ = meta.close().await;
                Err(OpenError::Objects {
                    dir: objects_dir,
                    half_made,
                    error,
                })
            }
        }
    }

    /// Opens the stores of the repository in `dir` for reading only, if it was closed
    /// cleanly: `None` if a crash left its metadata store to repair. Writes nothing.
    async fn open_reading(
        env: &E,
        dir: &Path,
        options: &Options,
    ) -> Result<Option<Self>, OpenError> {
        let meta_dir = dir.join(META_DIR);
        let meta_error = |error| OpenError::Meta {
            file: meta_dir.join(urd_meta::LOCAL_FILE),
            half_made: false,
            error,
        };
        let opened = LocalMeta::open_reading(env.clone(), &meta_dir, Options::meta()).await;
        let Some(meta) = opened.map_err(meta_error)? else {
            return Ok(None);
        };
        let objects_dir = dir.join(OBJECTS_DIR);
        match SegStore::open_reading(env.clone(), &objects_dir, options.objects(&meta)).await {
            Ok((objects, _recovery)) => Ok(Some(Self::of(
                env,
                dir,
                (objects, Meta::Plain(meta)),
                options,
                false,
            ))),
            Err(error) => {
                // The error to report is the first one.
                let _ = meta.close().await;
                Err(OpenError::Objects {
                    dir: objects_dir,
                    half_made: false,
                    error,
                })
            }
        }
    }

    /// Closes both stores: once it returns, neither writes any more. The store of objects
    /// first, as it writes its index to the metadata store as it closes. In stores that
    /// defer, a barrier first: the objects synced and their entries written, then the
    /// metadata store's close commits all it held back, or the close fails.
    async fn close(&self) -> Result<(), StoreError> {
        // In stores that defer, the gate stays shut until both stores are closed. A put that
        // passed the check of the close before the close began, and reached the gate only
        // after the objects' sync (another thread may run it), then finds the store of
        // objects closed: it is never answered after that sync, where a transaction naming
        // it could reach the metadata's closing commit while a failed sync of the objects'
        // close went unseen.
        let _shut = if self.defer {
            Some(self.gate.write().await)
        } else {
            None
        };
        let synced = if self.defer {
            self.sync_objects().await
        } else {
            Ok(())
        };
        self.regions.close().await;
        self.bubbles.close().await;
        self.objects.close().await;
        let closed = self.meta.close().await.map_err(meta_failed);
        synced.and(closed)
    }

    /// Makes everything answered before it durable, in order: the objects, then their index
    /// entries and every transaction held back, in one commit of the metadata store. Shuts
    /// the gate meanwhile. Nothing to do in stores that do not defer.
    async fn barrier(&self) -> Result<(), StoreError> {
        if !self.defer {
            return Ok(());
        }
        self.counts.barrier_asked();
        let made = self.make_durable().await;
        self.counts.barrier_answered();
        made
    }

    /// The barrier of stores that defer.
    async fn make_durable(&self) -> Result<(), StoreError> {
        let _shut = self.gate.write().await;
        self.counts.barrier(BarrierDoing::Objects);
        if self.meta.is_group() {
            // Each transaction answered is durable in the group's log already, after the
            // objects written before it: only the objects answered since are left. Then the
            // group's barrier, which writes nothing, fails once the group stopped: after a
            // write of its log failed, no later answer may take the log for durable.
            self.sync_segments().await?;
            self.counts.barrier(BarrierDoing::Meta);
            return self.meta.barrier().await.map_err(meta_failed);
        }
        if planted!(self.options, MetaBeforeObjects) {
            self.meta.barrier().await.map_err(meta_failed)?;
            return self.objects.sync().await.map_err(objects_failed);
        }
        self.sync_objects().await?;
        self.counts.barrier(BarrierDoing::Meta);
        self.meta.barrier().await.map_err(meta_failed)
    }

    /// Syncs what the stores of objects wrote, the permanent store's, the regions' and the
    /// bubbles', without waiting for their indexes. If that fails, the metadata store is
    /// abandoned.
    async fn sync_segments(&self) -> Result<(), StoreError> {
        let synced = match self.objects.sync_segments().await {
            Ok(()) => match self.regions.sync_segments().await {
                Ok(()) => self.bubbles.sync_segments().await,
                Err(error) => Err(error),
            },
            Err(error) => Err(objects_failed(error)),
        };
        if synced.is_err() {
            self.meta.abandon();
        }
        synced
    }

    /// Syncs what the store of objects wrote, and has its index take their entries. If that
    /// fails, the metadata store is abandoned: what it holds back may name objects that are
    /// not durable, and must never become durable.
    async fn sync_objects(&self) -> Result<(), StoreError> {
        let synced = match self.objects.sync().await {
            Ok(()) => match self.regions.sync().await {
                Ok(()) => self.bubbles.sync().await,
                Err(error) => Err(error),
            },
            Err(error) => Err(objects_failed(error)),
        };
        if synced.is_err() {
            self.meta.abandon();
        }
        synced
    }
}

/// Opens the metadata store in `dir` for writing, deferring durability if the options say
/// so, with the deliberate bug of the options if any: as a group if the options ask for
/// one, converting the store, or if the store is a group already.
async fn open_meta<E: Env>(
    env: E,
    dir: &Path,
    options: &Options,
) -> Result<Meta<E>, urd_meta::MetaError> {
    let meta_options = urd_meta::LocalOptions {
        defer: options.defers(),
        ..Options::meta()
    };
    let group = if let Some(node) = options.group() {
        Some(node)
    } else {
        let (probe, at) = (env.clone(), dir.to_path_buf());
        let found = env
            .blocking(move || RaftMeta::is_group(&probe, &at))
            .await
            .map_err(|error| urd_meta::MetaError::Io(Arc::new(error)))?;
        // The node matters only to a conversion: a group keeps its own.
        found.then_some(0)
    };
    if let Some(node) = group {
        let group_options = GroupOptions {
            meta: meta_options,
            ..GroupOptions::new(node)
        };
        // On the heap: the opening of a group is a large future, which every opening of a
        // repository would carry otherwise.
        return Box::pin(RaftMeta::open(env, dir, group_options))
            .await
            .map(Meta::Group);
    }
    #[cfg(feature = "bugs")]
    {
        let bug = if planted!(options, RecordBeforeDurable) {
            Some(urd_meta::Bug::AnswerBeforeDurable)
        } else if planted!(options, DurableMidSession) {
            Some(urd_meta::Bug::DurableMidSession)
        } else {
            None
        };
        if let Some(bug) = bug {
            return LocalMeta::open_with_bug(env, dir, meta_options, bug)
                .await
                .map(Meta::Plain);
        }
    }
    LocalMeta::open(env, dir, meta_options)
        .await
        .map(Meta::Plain)
}

/// What a group runs before entries of its log become durable: the sync of what the stores
/// of objects wrote, the permanent store's, the regions' and the bubbles', so that no
/// durable entry names an object a power cut could lose. A store closed has nothing more to
/// sync: its close synced what it wrote.
///
/// It holds the stores weakly: they hold the group, whose log holds this, and a cycle
/// would keep every store of a process cut short alive, with its environment. Once the
/// stores are gone, nothing more may be written.
fn before_flush<E: Env>(for_log: Weak<ForLog<E>>) -> urd_raft::BeforeFlush {
    Arc::new(move || {
        let for_log = for_log.upgrade();
        Box::pin(async move {
            let Some(for_log) = for_log else {
                return Err(std::io::Error::other("the repository is closed"));
            };
            match for_log.objects.sync_segments().await {
                Ok(()) | Err(urd_segstore::StoreError::Closed) => {}
                Err(error) => return Err(std::io::Error::other(error.to_string())),
            }
            let io = |error: StoreError| std::io::Error::other(error.to_string());
            for_log.regions.sync_segments().await.map_err(io)?;
            for_log.bubbles.sync_segments().await.map_err(io)
        })
    })
}

/// Holds the lock of a repository until its stores are closed: when a close asks it, or
/// when the last clone is dropped. Answers every close asked meanwhile.
async fn keep<E: Env>(
    stores: Stores<E>,
    lock: LockOf<E>,
    mut asked: mpsc::UnboundedReceiver<Closed>,
) {
    // `None` once every clone is dropped.
    let first = asked.recv().await;
    let closed = stores.close().await;
    drop(lock);
    asked.close();
    let mut answers: Vec<Closed> = first.into_iter().collect();
    while let Ok(answer) = asked.try_recv() {
        answers.push(answer);
    }
    for answer in answers {
        // The closer may have given up.
        let _ = answer.send(closed.clone());
    }
}

impl<E: Env> Local<E> {
    /// Makes a repository in `dir`, or finishes one that a crash left half made, and opens
    /// it. See the [crate documentation](crate#making-a-repository-and-what-a-crash-leaves)
    /// for what it does, in which order, and what a crash may leave.
    ///
    /// Give an absolute path: the entry of a directory in the working directory can't be
    /// made durable. Spawns tasks with `tokio::spawn`, so it must run inside a tokio runtime.
    ///
    /// # Errors
    ///
    /// - [`OpenError::Exists`] if `dir` holds `format`, of any version: nothing changed;
    /// - [`OpenError::Busy`] if another holds the lock for the whole wait;
    /// - [`OpenError::Io`] if the parent of `dir` is missing, or the disk fails;
    /// - [`OpenError::Objects`] or [`OpenError::Meta`] if a store found there does not open,
    ///   or the disk fails while a store is made.
    pub async fn init(env: E, dir: &Path, options: Options) -> Result<Self, OpenError> {
        let (fs, at) = (env.fs().clone(), dir.to_path_buf());
        env.blocking(move || layout::make_dir(&fs, &at)).await?;
        let lock = take_lock(&env, dir, &options).await?;
        let (fs, at) = (env.fs().clone(), dir.to_path_buf());
        if env
            .blocking(move || layout::read_format(&fs, &at))
            .await?
            .is_some()
        {
            return Err(OpenError::Exists {
                dir: dir.to_path_buf(),
            });
        }
        let stores = Stores::open(&env, dir, &options, true).await?;
        let (fs, at) = (env.fs().clone(), dir.to_path_buf());
        if let Err(error) = env.blocking(move || layout::write_format(&fs, &at)).await {
            // The error to report is the first one.
            let _ = stores.close().await;
            return Err(error);
        }
        Ok(Self::start(dir, stores, lock, true))
    }

    /// Opens the repository in `dir`.
    ///
    /// Spawns tasks with `tokio::spawn`, so it must run inside a tokio runtime.
    ///
    /// # Errors
    ///
    /// - [`OpenError::NotARepository`] if `dir` is missing, or holds no `format`;
    /// - [`OpenError::UnknownFormat`] if `format` holds anything but [`FORMAT_MARK`];
    /// - [`OpenError::Busy`] if another holds the lock for the whole wait;
    /// - [`OpenError::MissingStore`] if a store of the repository is gone;
    /// - [`OpenError::Objects`] or [`OpenError::Meta`] if a store does not open, with its
    ///   own error;
    /// - [`OpenError::Io`] if the disk fails.
    pub async fn open(env: E, dir: &Path, options: Options) -> Result<Self, OpenError> {
        if planted!(options, StoresBeforeLock) {
            return Self::open_stores_first(env, dir, options).await;
        }
        let lock = Self::locked(&env, dir, &options, LockKind::Exclusive).await?;
        let stores = Stores::open(&env, dir, &options, false).await?;
        Ok(Self::start(dir, stores, lock, true))
    }

    /// Opens the repository in `dir` for reading only, for a command that writes nothing:
    /// see the [crate documentation](crate#reading-only). It shares the lock with other
    /// readers; if a crash left the repository to repair, it takes the lock alone instead,
    /// repairs, and keeps the lock alone until it closes.
    ///
    /// Spawns tasks with `tokio::spawn`, so it must run inside a tokio runtime.
    ///
    /// # Errors
    ///
    /// Those of [`Local::open`].
    pub async fn open_reading(env: E, dir: &Path, options: Options) -> Result<Self, OpenError> {
        let shared = Self::locked(&env, dir, &options, LockKind::Shared).await?;
        if let Some(stores) = Stores::open_reading(&env, dir, &options).await? {
            return Ok(Self::start(dir, stores, shared, false));
        }
        if planted!(options, ReadingWithoutRepair) {
            return Err(OpenError::Meta {
                file: dir.join(META_DIR).join(urd_meta::LOCAL_FILE),
                half_made: false,
                error: urd_meta::MetaError::Corrupt("left by a crash".to_owned()),
            });
        }
        // A crash left the repository to repair, which writes: only the holder of the lock
        // alone may. The shared hold is given up first, as no system turns a shared lock
        // into an exclusive one without freeing it between.
        drop(shared);
        let alone = Self::locked(&env, dir, &options, LockKind::Exclusive).await?;
        // Another process may have repaired it meanwhile, or written to it.
        let stores = match Stores::open_reading(&env, dir, &options).await? {
            Some(stores) => stores,
            None => Self::repaired(&env, dir, &options).await?,
        };
        // Kept alone until the close: freed now, it would let a writer in under the reads.
        Ok(Self::start(dir, stores, alone, false))
    }

    /// Repairs the repository in `dir`, which a crash left to repair, and opens it for
    /// reading: an open for writing repairs both stores, and a close leaves them clean. Only
    /// under the lock alone.
    async fn repaired(env: &E, dir: &Path, options: &Options) -> Result<Stores<E>, OpenError> {
        let meta_error = |error| OpenError::Meta {
            file: dir.join(META_DIR).join(urd_meta::LOCAL_FILE),
            half_made: false,
            error,
        };
        let stores = Stores::open(env, dir, options, false).await?;
        stores.regions.close().await;
        stores.bubbles.close().await;
        stores.objects.close().await;
        // A metadata store that the disk stopped, as the entries the store of objects writes
        // as it closes may, closes as a crash would: still to repair, and its close answers
        // as a clean one does. Asked first, it says so, and the disk is the cause.
        let stopped = stores.meta.get(RECORD_PREFIX).await.err();
        let closed = stores.meta.close().await;
        if let Some(error) = stopped {
            return Err(meta_error(error));
        }
        closed.map_err(meta_error)?;
        Stores::open_reading(env, dir, options)
            .await?
            .ok_or_else(|| {
                meta_error(urd_meta::MetaError::Corrupt(
                    "the store needs a repair again right after one".to_owned(),
                ))
            })
    }

    /// Takes the lock of the repository in `dir` as `kind`, and checks its format and that
    /// both its stores are there.
    async fn locked(
        env: &E,
        dir: &Path,
        options: &Options,
        kind: LockKind,
    ) -> Result<LockOf<E>, OpenError> {
        let lock = match lock::take(env, dir, kind, options.lock_wait()).await {
            Ok(lock) => lock,
            Err(Refused::Failed(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(OpenError::NotARepository {
                    dir: dir.to_path_buf(),
                });
            }
            Err(refused) => return Err(refused_error(dir, refused)),
        };
        let (fs, at) = (env.fs().clone(), dir.to_path_buf());
        let found = env
            .blocking(move || {
                let found = layout::read_format(&fs, &at)?;
                if found.as_deref() == Some(FORMAT_MARK) {
                    layout::check_stores(&fs, &at)?;
                }
                Ok::<_, OpenError>(found)
            })
            .await?;
        match found {
            None => {
                return Err(OpenError::NotARepository {
                    dir: dir.to_path_buf(),
                });
            }
            Some(mut found) if found != FORMAT_MARK => {
                found.truncate(MAX_FOUND);
                return Err(OpenError::UnknownFormat {
                    file: dir.join(FORMAT_FILE),
                    found,
                });
            }
            Some(_) => {}
        }
        Ok(lock)
    }

    /// [`Local::open`] with the deliberate bug that opens the stores before it takes the
    /// lock, and reads nothing else first.
    async fn open_stores_first(env: E, dir: &Path, options: Options) -> Result<Self, OpenError> {
        let stores = Stores::open(&env, dir, &options, false).await?;
        let lock = take_lock(&env, dir, &options).await?;
        Ok(Self::start(dir, stores, lock, true))
    }

    /// The repository over `stores`, whose lock is `lock`, open for writing if `writable`.
    fn start(dir: &Path, stores: Stores<E>, lock: LockOf<E>, writable: bool) -> Self {
        let (keeper, asked) = mpsc::unbounded_channel();
        tokio::spawn(keep(stores.clone(), lock, asked));
        Self {
            inner: Arc::new(Inner {
                dir: dir.to_path_buf(),
                stores,
                writable,
                closed: AtomicBool::new(false),
                keeper,
            }),
        }
    }

    /// Whether the metadata store is a group (see the
    /// [crate documentation](crate#the-metadata-as-a-group)).
    pub fn is_group(&self) -> bool {
        self.inner.stores.meta.is_group()
    }

    /// Whether this opening converted the metadata store to a group.
    pub fn converted(&self) -> bool {
        self.inner.stores.meta.converted()
    }

    /// How many stores of bubbles are open now: at most [`Options::open_bubbles`], but for
    /// those calls hold.
    pub fn open_bubble_stores(&self) -> usize {
        self.inner.stores.bubbles.open_count()
    }

    /// The metadata store, for the state that is not a set-once record: references,
    /// workspaces, logs. Nothing may write under [`RECORD_PREFIX`], where the records live,
    /// nor under [`OBJECT_INDEX_PREFIX`] and [`REGION_INDEX_PREFIX`], where the indexes of
    /// the objects live.
    ///
    /// It fails every call once the repository is closed.
    pub fn meta(&self) -> &(impl MetaBackend + use<E>) {
        &self.inner.stores.meta
    }

    /// The ids of the objects of `ns` between `start` and `end`, in their order: at most
    /// `limit` of them, with where to go on (see [`SegStore::ids`]). A namespace whose
    /// store was never made holds none, and listing it makes nothing.
    ///
    /// # Errors
    ///
    /// [`StoreError::InTrash`] in a bubble in the trash; a failure if the store does not
    /// open, or its index's store fails.
    pub async fn ids_in(
        &self,
        ns: &Namespace,
        start: std::ops::Bound<Hash>,
        end: std::ops::Bound<Hash>,
        limit: usize,
    ) -> Result<urd_segstore::Listed, StoreError> {
        match self.objects_of(ns).await? {
            Some(objects) => objects
                .store
                .ids(start, end, limit)
                .await
                .map_err(|error| objects.failed(error)),
            None => Ok(urd_segstore::Listed::default()),
        }
    }

    /// Has the index of the store of `ns` take the entries of every object put in it before,
    /// as [`SegStore::sync`] does. A put of an object the store holds past the index's mark
    /// answers that it holds it, unchecked; one the index names is read and checked first,
    /// and a copy that fails its checks replaced. So a caller that found a copy damaged
    /// calls this before it puts the object again. In a namespace never made, nothing.
    ///
    /// # Errors
    ///
    /// [`StoreError::InTrash`] in a bubble in the trash; a failure if the store stopped or
    /// its disk fails.
    pub async fn index_now(&self, ns: &Namespace) -> Result<(), StoreError> {
        match self.objects_of(ns).await? {
            Some(objects) => objects
                .store
                .sync()
                .await
                .map_err(|error| objects.failed(error)),
            None => Ok(()),
        }
    }

    /// The namespaces the repository holds live, in their order: the public one; each
    /// region whose store's folder is in `regions/`, not set aside by a drop; and each
    /// namespace of a bubble whose store's folder is in `bubbles/`, out of the trash. A
    /// namespace dropped, in the trash or removed is not among them, even half way.
    ///
    /// # Errors
    ///
    /// A failure if a folder or the metadata store can't be read.
    pub async fn namespaces(&self) -> Result<Vec<Namespace>, StoreError> {
        self.check_open()?;
        let stores = &self.inner.stores;
        let mut live = vec![Namespace::Public];
        live.extend(
            stores
                .regions
                .live()
                .await?
                .into_iter()
                .map(Namespace::Region),
        );
        live.extend(stores.bubbles.live().await?);
        live.sort();
        Ok(live)
    }

    /// Closes the repository, for every clone: answers the calls made before, closes both
    /// stores, and frees the lock. After it, every call fails. Closing again does nothing
    /// more. A repository that defers durability makes a barrier first: what it held back
    /// is durable once the close answers `Ok`.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the disk fails while the metadata store closes its file,
    /// or, in a repository that defers, if what it held back can't be made durable: the
    /// stores are closed and the lock free all the same.
    pub async fn close(&self) -> Result<(), StoreError> {
        self.inner.closed.store(true, Ordering::SeqCst);
        let (answer, closed) = oneshot::channel();
        if self.inner.keeper.send(answer).is_err() {
            // The keeper has closed the stores, freed the lock and stopped.
            return Ok(());
        }
        // An error says that the keeper stopped without answering, with its runtime.
        closed.await.unwrap_or(Ok(()))
    }

    /// Returns once every write answered before it is durable: in a repository that defers
    /// durability ([`Options::with_defer`]), it syncs what the store of objects wrote, the
    /// segment and its directory if the session made it, then has the index take their
    /// entries, then commits the metadata store durably, in two phases, with every
    /// transaction held back: see [Deferring durability to a
    /// barrier](crate#deferring-durability-to-a-barrier). With nothing held back it syncs
    /// nothing. In a repository that does not defer, and in one open for reading, everything
    /// answered is durable already: it does nothing.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the repository is closed, or a store fails: a failure of
    /// the store of objects stops the metadata store too, so that nothing it held back ever
    /// becomes durable; after one of the metadata store, what it held back may or may not be
    /// durable, all of it or none. Either way, the repository must be closed and opened
    /// again.
    pub async fn barrier(&self) -> Result<(), StoreError> {
        self.check_open()?;
        if !self.inner.writable {
            return Ok(());
        }
        self.inner.stores.barrier().await
    }

    /// What the repository's puts and barriers, and its store of objects' writer and
    /// indexer, were asked and did, and what each waits on: for a caller that wants to say
    /// why the repository stopped answering. Reads memory only.
    pub fn activity(&self) -> Activity {
        let stores = &self.inner.stores;
        stores
            .counts
            .activity(stores.objects.activity(), stores.meta.activity())
    }

    /// Fails once the repository is closed, or if it was opened for reading.
    fn check_writable(&self) -> Result<(), StoreError> {
        self.check_open()?;
        if !self.inner.writable {
            return Err(StoreError::failed(CallError::ReadOnly));
        }
        Ok(())
    }

    /// Fails once the repository is closed.
    fn check_open(&self) -> Result<(), StoreError> {
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(StoreError::failed(CallError::Closed));
        }
        Ok(())
    }
}

/// Takes the lock of the repository in `dir` alone, as `init` does: a missing directory is
/// an error of the disk.
async fn take_lock<E: Env>(env: &E, dir: &Path, options: &Options) -> Result<LockOf<E>, OpenError> {
    lock::take(env, dir, LockKind::Exclusive, options.lock_wait())
        .await
        .map_err(|refused| refused_error(dir, refused))
}

/// The error of a lock not taken.
fn refused_error(dir: &Path, refused: Refused) -> OpenError {
    let lock = dir.join(LOCK_FILE);
    match refused {
        Refused::Busy => OpenError::Busy { lock },
        Refused::Failed(error) => OpenError::io(lock, error),
    }
}

impl<E: Env> fmt::Debug for Local<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Local")
            .field("dir", &self.inner.dir)
            .field("closed", &self.inner.closed.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

/// The key of the record `key` in the metadata store.
fn record_key(key: &[u8]) -> Vec<u8> {
    [RECORD_PREFIX, key].concat()
}

/// The most records one transaction of [`Local::set_records`] sets: each is a condition and
/// a write, and a transaction holds 1,024.
const RECORDS_AT_ONCE: usize = 512;

/// The most bytes of records one transaction of [`Local::set_records`] carries, as
/// [`record_bytes`] counts them: below the 4 MiB a transaction holds. A record larger alone
/// goes alone.
const RECORD_BYTES_AT_ONCE: usize = 3 << 20;

/// The bytes the record `key`, `value` takes in a transaction that sets it: its key in the
/// metadata store twice, in the condition and in the write, and its value.
fn record_bytes(key: &[u8], value: &[u8]) -> usize {
    2 * (RECORD_PREFIX.len() + key.len()) + value.len()
}

/// The most keys a transaction of a drop of a region deletes.
const DELETES: usize = 1000;

/// Deletes every key of `meta` that starts with `prefix`, a transaction of at most
/// [`DELETES`] keys at a time.
async fn delete_prefix(meta: &impl MetaBackend, prefix: &[u8]) -> Result<(), StoreError> {
    loop {
        let found = meta
            .scan(KeyRange::prefix(prefix), DELETES)
            .await
            .map_err(meta_failed)?
            .value;
        if found.is_empty() {
            return Ok(());
        }
        let deletes = found
            .into_iter()
            .map(|(key, _)| Write::Delete(key))
            .collect();
        meta.txn(Txn::new(Vec::new(), deletes))
            .await
            .map_err(meta_failed)?;
    }
}

/// The regions named by the keys of `meta` that start with `prefix`, followed by a region's
/// id and `/`: one read of a key per region, whatever the number of keys of each.
async fn regions_under(
    meta: &impl MetaBackend,
    prefix: &[u8],
    held: &mut std::collections::BTreeSet<RegionId>,
) -> Result<(), StoreError> {
    let mut range = KeyRange::prefix(prefix);
    loop {
        let found = meta
            .scan(range.clone(), 1)
            .await
            .map_err(meta_failed)?
            .value;
        let Some((key, _)) = found.into_iter().next() else {
            return Ok(());
        };
        let rest = &key[prefix.len()..];
        let id = rest.split(|&byte| byte == b'/').next().unwrap_or_default();
        if let Some(region) = std::str::from_utf8(id)
            .ok()
            .and_then(|id| RegionId::new(id).ok())
        {
            held.insert(region);
        }
        // The keys of the next region start after every key of this one: after the id
        // and `/` comes `0`, the byte after `/`.
        let next = [prefix, id, b"0"].concat();
        range = KeyRange::new(std::ops::Bound::Included(next), range.end);
    }
}

fn objects_failed(error: urd_segstore::StoreError) -> StoreError {
    StoreError::failed(CallError::Objects(error))
}

fn meta_failed(error: urd_meta::MetaError) -> StoreError {
    StoreError::failed(CallError::Meta(error))
}

/// Refuses an object longer than a frame holds, as [`urd_store::check_object`] does first.
fn check_length(ty: ObjectType, id: Hash, bytes: &[u8]) -> Result<(), StoreError> {
    // A `u32` fits in a `usize` on every platform Urd runs on.
    let max = usize::try_from(MAX_PAYLOAD_LEN).unwrap_or(usize::MAX);
    if bytes.len() > max {
        return Err(StoreError::ObjectTooLong {
            ty,
            id,
            len: bytes.len(),
        });
    }
    Ok(())
}

impl<E: Env> Local<E> {
    /// Checks the length of the object, then stores it in the store of objects, given with
    /// `frame` if it came in one, which checks its id before anything reaches the disk, and
    /// answers once it is durable there.
    async fn put_object(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Option<Vec<u8>>,
    ) -> Result<Put, StoreError> {
        check_length(ty, id, &bytes)?;
        check_namespace(ns, ty, id)?;
        self.check_writable()?;
        let stores = &self.inner.stores;
        // A store made on demand is there once made.
        let Some(objects) = self.store_of(ns, true).await? else {
            return Err(StoreError::failed(CallError::Closed));
        };
        let failed = |error| objects.failed(error);
        let objects = &objects.store;
        // In a repository that defers, a put waits for a barrier under way: an object
        // answered after the barrier synced the objects could be named by a transaction it
        // then makes durable.
        let passes = stores.defer && !planted!(stores.options, PutsPassBarrier);
        let mut putting = stores.counts.put();
        let _passing = if passes {
            Some(stores.gate.read().await)
        } else {
            None
        };
        putting.passed();
        let put = match frame {
            Some(frame) => objects.put_frame(id, ty.tag(), &bytes, frame).await,
            None => objects.put(id, ty.tag(), &bytes).await,
        };
        // A put in a bubble is noted before it is answered: a barrier that begins after
        // the answer syncs its store.
        stores.bubbles.put_in(ns);
        match put {
            Ok(urd_segstore::Put::Stored) => Ok(Put::Stored),
            Ok(urd_segstore::Put::AlreadyPresent) => Ok(Put::AlreadyThere),
            // The refusals of the contract, as every store gives them.
            Err(urd_segstore::StoreError::IdMismatch { id: given, actual }) => {
                Err(StoreError::WrongId { ty, given, actual })
            }
            Err(urd_segstore::StoreError::TooLarge { .. }) => Err(StoreError::ObjectTooLong {
                ty,
                id,
                len: bytes.len(),
            }),
            Err(error) => Err(failed(error)),
        }
    }

    /// The store of objects of `ns`, and how its failures read: `None` for a region or a
    /// bubble whose store was never made, which holds nothing.
    async fn objects_of(&self, ns: &Namespace) -> Result<Option<Objects<E>>, StoreError> {
        self.check_open()?;
        self.store_of(ns, false).await
    }

    /// The store of objects of `ns`, made if `make` asks, and how its failures read: `None`
    /// for a store of a region or a bubble never made, unless `make` asks to make it.
    ///
    /// # Errors
    ///
    /// [`StoreError::InTrash`] in a bubble in the trash; a failure if the store does not
    /// open.
    async fn store_of(&self, ns: &Namespace, make: bool) -> Result<Option<Objects<E>>, StoreError> {
        let stores = &self.inner.stores;
        let store = match ns {
            Namespace::Public => Some(Arc::new(stores.objects.clone())),
            Namespace::Region(region) => stores.regions.store(region, make).await?.map(Arc::new),
            Namespace::Bubble(bubble) => stores.bubbles.store(&(*bubble, None), make).await?,
            Namespace::BubbleRegion(bubble, region) => {
                let space = (*bubble, Some(region.clone()));
                stores.bubbles.store(&space, make).await?
            }
        };
        Ok(store.map(|store| Objects {
            store,
            ns: ns.clone(),
        }))
    }

    /// The object `id` of `objects`.
    async fn get_from(objects: &Objects<E>, id: Hash) -> Result<Option<Stored>, StoreError> {
        match objects.store.get(id).await {
            Ok(None) => Ok(None),
            Ok(Some(urd_segstore::Stored { tag, bytes })) => match ObjectType::from_tag(tag) {
                Some(ty) => Ok(Some(Stored { ty, bytes })),
                None => Err(StoreError::failed(CallError::UnknownTag { id, tag })),
            },
            Err(error) => Err(objects.failed(error)),
        }
    }
}

/// A store of objects of a repository, the public one, a region's or a bubble's, with its
/// namespace.
struct Objects<E: Env> {
    /// Shared, as a store of a bubble is with the stores open: it is never closed while a
    /// call holds it.
    store: Arc<SegStore<E>>,
    ns: Namespace,
}

impl<E: Env> Objects<E> {
    /// The failure of the store.
    fn failed(&self, error: urd_segstore::StoreError) -> StoreError {
        match &self.ns {
            Namespace::Public => objects_failed(error),
            Namespace::Region(region) => region_failed(region, error),
            Namespace::Bubble(bubble) | Namespace::BubbleRegion(bubble, _) => {
                bubble_failed(bubble, error)
            }
        }
    }
}

impl<E: Env> ObjectBackend for Local<E> {
    /// Checks the length of the object, then stores it in the store of objects, which
    /// checks its id before anything reaches the disk, and answers once it is durable there.
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        self.put_object(Namespace::PUBLIC, ty, id, bytes, None)
            .await
    }

    /// As a put, but the store of objects keeps `frame` as it came if it is a compressed
    /// frame of the object that saves bytes: see [`SegStore::put_frame`].
    async fn put_frame(
        &self,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Vec<u8>,
    ) -> Result<Put, StoreError> {
        self.put_object(Namespace::PUBLIC, ty, id, bytes, Some(frame))
            .await
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        self.check_open()?;
        match self.inner.stores.objects.get(id).await {
            Ok(None) => Ok(None),
            Ok(Some(urd_segstore::Stored { tag, bytes })) => match ObjectType::from_tag(tag) {
                Some(ty) => Ok(Some(Stored { ty, bytes })),
                None => Err(StoreError::failed(CallError::UnknownTag { id, tag })),
            },
            Err(error) => Err(objects_failed(error)),
        }
    }

    /// In a region, its store, made if it was not.
    async fn put_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> Result<Put, StoreError> {
        self.put_object(ns, ty, id, bytes, None).await
    }

    /// In a region, its store, made if it was not, which may keep the frame as it came.
    async fn put_frame_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Vec<u8>,
    ) -> Result<Put, StoreError> {
        self.put_object(ns, ty, id, bytes, Some(frame)).await
    }

    /// In a region whose store was never made, nothing.
    async fn get_in(&self, ns: &Namespace, id: Hash) -> Result<Option<Stored>, StoreError> {
        match self.objects_of(ns).await? {
            Some(objects) => Self::get_from(&objects, id).await,
            None => Ok(None),
        }
    }

    /// In a region whose store was never made, nothing.
    async fn frame_in(&self, ns: &Namespace, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        match self.objects_of(ns).await? {
            Some(objects) => objects
                .store
                .frame(id)
                .await
                .map_err(|error| objects.failed(error)),
            None => Ok(None),
        }
    }

    /// In a region whose store was never made, nothing.
    async fn has_in(&self, ns: &Namespace, id: Hash) -> Result<bool, StoreError> {
        match self.objects_of(ns).await? {
            Some(objects) => objects
                .store
                .contains(id)
                .await
                .map_err(|error| objects.failed(error)),
            None => Ok(false),
        }
    }

    /// In one look at the memory of the store of objects for all of them, then in one read
    /// of its index for every [`urd_segstore::CONTAINS_READ`] of them that it may hold: see
    /// [`SegStore::contains_many`]. In a region whose store was never made, nothing.
    async fn has_many_in(&self, ns: &Namespace, ids: &[Hash]) -> Result<Vec<bool>, StoreError> {
        match self.objects_of(ns).await? {
            Some(objects) => objects
                .store
                .contains_many(ids)
                .await
                .map_err(|error| objects.failed(error)),
            None => Ok(vec![false; ids.len()]),
        }
    }

    /// The frame the store of objects holds the object in, compressed or not, checked as
    /// far as its checksum goes: see [`SegStore::frame`].
    async fn frame(&self, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.check_open()?;
        self.inner
            .stores
            .objects
            .frame(id)
            .await
            .map_err(objects_failed)
    }

    /// Reads the index of the store of objects: in memory, then in the metadata store.
    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        self.check_open()?;
        self.inner
            .stores
            .objects
            .contains(id)
            .await
            .map_err(objects_failed)
    }

    /// One transaction, "if the key is absent, put the value"; when the key is taken, its
    /// value is read, once durable, and compared.
    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        check_record(&key, &value)?;
        self.check_writable()?;
        let meta = &self.inner.stores.meta;
        let stored = record_key(&key);
        let txn = Txn::new(
            vec![Cond::Absent(stored.clone())],
            vec![Write::Put(stored.clone(), value.clone())],
        );
        match meta.txn(txn).await.map_err(meta_failed)? {
            Outcome::Committed { .. } => Ok(SetOnce::Stored),
            Outcome::Conflict { .. } => match meta.get(&stored).await.map_err(meta_failed)?.value {
                Some(entry) if entry.value == value => Ok(SetOnce::Same),
                Some(entry) => Err(StoreError::RecordConflict {
                    key,
                    existing: entry.value,
                }),
                None => Err(StoreError::failed(CallError::RecordRemoved { key })),
            },
        }
    }

    /// One transaction for many, "if every key is absent, put every value", of at most 512
    /// records and 3 MiB, each key once, in their order; a transaction that finds a key
    /// taken sets its records one at a time, as `set_record` does, until one fails.
    async fn set_records(
        &self,
        records: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<SetOnce>, StoreError> {
        check_records(&records)?;
        self.check_writable()?;
        let meta = &self.inner.stores.meta;
        let mut answers = Vec::with_capacity(records.len());
        let mut records = records.into_iter().peekable();
        while records.peek().is_some() {
            let mut turn = Vec::new();
            let mut keys = std::collections::BTreeSet::new();
            let mut bytes = 0;
            // A key given twice goes to the next transaction, whose condition sees it set.
            while let Some((key, value)) = records.next_if(|(key, value)| {
                turn.is_empty()
                    || (turn.len() < RECORDS_AT_ONCE
                        && bytes + record_bytes(key, value) <= RECORD_BYTES_AT_ONCE
                        && !keys.contains(key))
            }) {
                bytes += record_bytes(&key, &value);
                keys.insert(key.clone());
                turn.push((key, value));
            }
            let (conditions, writes) = turn
                .iter()
                .map(|(key, value)| {
                    let stored = record_key(key);
                    (
                        Cond::Absent(stored.clone()),
                        Write::Put(stored, value.clone()),
                    )
                })
                .unzip();
            match meta
                .txn(Txn::new(conditions, writes))
                .await
                .map_err(meta_failed)?
            {
                Outcome::Committed { .. } => {
                    answers.extend(turn.iter().map(|_| SetOnce::Stored));
                }
                Outcome::Conflict { .. } => {
                    for (key, value) in turn {
                        answers.push(self.set_record(key, value).await?);
                    }
                }
            }
        }
        Ok(answers)
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        check_key(key)?;
        self.check_open()?;
        let read = self
            .inner
            .stores
            .meta
            .get(&record_key(key))
            .await
            .map_err(meta_failed)?;
        Ok(read.value.map(|entry| entry.value))
    }

    /// The folders of `regions/`, and the regions named by the keys of the indexes of
    /// their stores and by their records, which a drop stopped half way may leave without a
    /// folder.
    async fn regions_held(&self) -> Result<Vec<RegionId>, StoreError> {
        self.check_open()?;
        let stores = &self.inner.stores;
        let mut held: std::collections::BTreeSet<RegionId> =
            stores.regions.on_disk().await?.into_iter().collect();
        regions_under(&stores.meta, REGION_INDEX_PREFIX, &mut held).await?;
        regions_under(
            &stores.meta,
            &record_key(urd_store::REGION_RECORDS_PREFIX),
            &mut held,
        )
        .await?;
        Ok(held.into_iter().collect())
    }

    /// Closes the region's store and moves its folder aside, durably; deletes the keys of
    /// its index and its records; then removes the folder. Stopped anywhere, what is left
    /// is named by [`regions_held`](Self::regions_held), and the drop done again finishes.
    ///
    /// A repository that defers makes what it holds back durable first: a crash does not
    /// undo the move of the folder, so it must not undo what came before it either (the
    /// region's contents copied out, the record that it is gone). It does again before it
    /// removes the folder, so that a drop answered is whole after a crash, as in a
    /// repository that does not defer.
    async fn drop_region(&self, region: &RegionId) -> Result<(), StoreError> {
        self.check_writable()?;
        let stores = &self.inner.stores;
        stores.barrier().await?;
        stores.regions.set_aside(region).await?;
        delete_prefix(&stores.meta, &index_prefix(region)).await?;
        delete_prefix(
            &stores.meta,
            &record_key(&urd_store::region_records_prefix(region)),
        )
        .await?;
        stores.barrier().await?;
        stores.regions.remove_aside(region).await
    }

    /// Makes the store of the public part of `bubble` in its folder, durably, and opens it,
    /// as its first put would; and starts its first segment, durably with the folder's entry
    /// of it ([`SegStore::start`](urd_segstore::SegStore::start)), so that the first put in
    /// it starts none, and the barrier after it syncs no folder. See
    /// [Bubbles](crate#bubbles).
    ///
    /// It answers once the bubble is found out of the trash, and the making is under way on
    /// a task of its own, which no barrier waits for: a call that needs the store waits for
    /// it, and the close too. A failure there leaves the making to the first put.
    async fn make_bubble(&self, bubble: &BubbleId) -> Result<(), StoreError> {
        self.check_writable()?;
        let bubbles = &self.inner.stores.bubbles;
        if bubbles.marked(&[*bubble]).await?.contains_key(bubble) {
            return Err(StoreError::InTrash { bubble: *bubble });
        }
        let id = *bubble;
        let start = move |store: Arc<SegStore<E>>| async move {
            store
                .start()
                .await
                .map_err(|error| bubble_failed(&id, error))
        };
        bubbles.make_aside((id, None), start).await?;
        Ok(())
    }

    /// Opens the stores of the public parts of `bubbles` that are not open, at once, as
    /// many as stay open. See [Bubbles](crate#bubbles).
    async fn open_bubbles(&self, bubbles: &[BubbleId]) -> Result<(), StoreError> {
        self.check_open()?;
        let spaces = bubbles.iter().map(|bubble| (*bubble, None)).collect();
        self.inner.stores.bubbles.open_all(spaces).await
    }

    /// Writes the key of the trash of each bubble, and makes it durable with all that came
    /// before; then closes the bubble's stores, each synced, and moves its folder to the
    /// trash, durably. Stopped anywhere, the bubble is in the trash with its folder in one
    /// place or the other, and the drop done again finishes. See [Bubbles](crate#bubbles).
    async fn drop_bubbles(&self, bubbles: &[BubbleId]) -> Result<(), StoreError> {
        self.check_writable()?;
        let stores = &self.inner.stores;
        let moving = stores.bubbles.moving().await?;
        stores.bubbles.mark(&moving, bubbles).await?;
        stores.barrier().await?;
        stores.bubbles.move_to_trash(&moving, bubbles).await
    }

    /// Moves the folder back from the trash, durably, then takes the key of the trash away.
    async fn restore_bubble(&self, bubble: &BubbleId) -> Result<bool, StoreError> {
        self.check_writable()?;
        let stores = &self.inner.stores;
        let moving = stores.bubbles.moving().await?;
        stores.bubbles.restore(&moving, bubble).await
    }

    /// Marks each bubble in the trash as being removed, and makes that durable with all that
    /// came before; then removes its folder, the keys of its indexes, its records, and the
    /// key of the trash last.
    async fn remove_bubbles(&self, bubbles: &[BubbleId]) -> Result<(), StoreError> {
        self.check_writable()?;
        let stores = &self.inner.stores;
        let moving = stores.bubbles.moving().await?;
        let marked: Vec<BubbleId> = stores.bubbles.marked(bubbles).await?.into_keys().collect();
        if marked.is_empty() {
            return Ok(());
        }
        stores.bubbles.mark_removing(&moving, &marked).await?;
        // The drops that put them in the trash, and the marks of this removal, durable
        // before anything is removed: no power cut brings back what is gone.
        stores.barrier().await?;
        stores.bubbles.remove(&moving, &marked).await
    }

    async fn bubbles_in_trash(&self) -> Result<Vec<BubbleId>, StoreError> {
        self.check_open()?;
        self.inner.stores.bubbles.trash().await
    }

    /// The bytes of the files of the bubble's folder, wherever it is.
    async fn bubble_bytes(&self, bubble: &BubbleId) -> Result<u64, StoreError> {
        self.check_open()?;
        self.inner.stores.bubbles.bytes(bubble).await
    }

    /// One read of the metadata store for every key: one blocking work, one read
    /// transaction.
    async fn records(&self, keys: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        check_keys(keys)?;
        self.check_open()?;
        let read = self
            .inner
            .stores
            .meta
            .get_many(keys.iter().map(|key| record_key(key)).collect())
            .await
            .map_err(meta_failed)?;
        Ok(read
            .value
            .into_iter()
            .map(|entry| entry.map(|entry| entry.value))
            .collect())
    }
}
