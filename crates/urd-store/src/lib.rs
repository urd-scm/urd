//! What Urd asks of a store of objects.
//!
//! Nearly everything a repository holds is **immutable and named by its hash**: file
//! contents, changesets, trees. Two stores can never disagree about the bytes behind a
//! hash, only about whether they have them. So the code above the store doesn't need to
//! know where objects live (in memory in its tests, in files on a laptop, on several
//! machines on a server): it talks to the [`ObjectBackend`] trait, which this crate
//! defines, with [`MemObjects`], the simplest store that keeps its promises.
//!
//! This crate reads no file, opens no connection and reads no clock.
//!
//! # The model
//!
//! A store is **one keyspace** with two kinds of things in it. Nothing is ever removed or
//! changed, but the namespace of a region dropped whole (see [Namespaces](#namespaces)), and
//! a bubble removed from the trash (see [Bubbles](#bubbles)).
//!
//! - **Objects.** An object is `(type, bytes)`, named by its id,
//!   [`type.hash(bytes)`](urd_types::object::ObjectType::hash). Types hash in separate
//!   domains, so an id says which type it is of, and two types never share an id. An
//!   object is at most [`MAX_PAYLOAD_LEN`](urd_types::frame::MAX_PAYLOAD_LEN) bytes long.
//! - **Set-once records.** A record is `key → value`, both byte strings: a small fact
//!   that is written once and never changes, found again by a name rather than a hash,
//!   such as "the tree of changeset X is T". A key is 1 to [`MAX_KEY_LEN`] bytes long, a
//!   value at most [`MAX_VALUE_LEN`]. The store knows no schema: the layers above choose
//!   key prefixes as their tables. Recomputing a record always gives the same value: that
//!   is why writing it once is enough, and why a second write with **another** value is a
//!   bug somewhere, never something to settle.
//!
//! Objects and records live apart: a record whose key is the bytes of an id says nothing
//! about that object.
//!
//! # Namespaces
//!
//! A store may also keep **regions**: the contents of the files of a folder that only some
//! readers may read. Each region is a namespace of objects of its own
//! ([`Namespace::Region`]), beside the public one ([`Namespace::Public`]) that every reader
//! reads and that holds everything else. Only the bytes of files live in a region, contents
//! and chunks: trees, changesets and the nodes of lists of file changes are public, so a
//! listing, a history or a diff of names reads no region; records are never in a namespace.
//! An object put in a region is found there alone, and the same bytes in two namespaces are
//! two copies: ids never depend on the namespace.
//!
//! The methods of [`ObjectBackend`] without a namespace reach the public one; those that
//! take one ([`ObjectBackend::put_in`], [`ObjectBackend::get_in`] and the rest) reach any.
//! By default a store keeps no regions, and refuses every call in a region's namespace
//! ([`StoreError::NoRegions`]); [`MemObjects`] keeps them.
//!
//! A region removed from its repository goes whole: once its contents are copied where they
//! belong, [`ObjectBackend::drop_region`] drops its objects, and the records that say what it
//! holds (those under [`region_records_prefix`]).
//!
//! # Bubbles
//!
//! A store may also keep **bubbles**: the unlanded work of a workspace, kept apart so that
//! dropping it is cheap ([`BubbleId`]). A bubble has namespaces of its own, beside the
//! permanent ones: its public part ([`Namespace::Bubble`]), which admits every type, and
//! the namespace of each region inside it ([`Namespace::BubbleRegion`]), which admits the
//! bytes of files alone, so that a region keeps its rights inside a bubble. The records its
//! work sets live under its prefix ([`bubble_records_prefix`]). Nothing reads a bubble but
//! a call that names one of its namespaces: an object put only in a bubble is unknown to
//! every other call. Which bubble a call reads, for which workspace, and when its objects
//! are copied to the permanent namespaces (when its work lands), is the layer above's
//! business.
//!
//! A bubble is removed in two steps, so that no work is lost by mistake:
//! [`ObjectBackend::drop_bubbles`] puts it in a **trash**, where every call in its
//! namespaces is refused ([`StoreError::InTrash`]) and from where
//! [`ObjectBackend::restore_bubble`] brings it back whole; [`ObjectBackend::remove_bubbles`]
//! removes a bubble in the trash for good, objects and records, and never one that is not.
//! With a region dropped, that is the only removal a store makes. By default a store keeps
//! no bubbles, and refuses every call in their namespaces ([`StoreError::NoBubbles`]);
//! [`MemObjects`] keeps them.
//!
//! # The promises
//!
//! Every [`ObjectBackend`] keeps thirteen promises, which its documentation spells out:
//!
//! 1. `put` returns once the object is durable: every later `get` finds it. A store opened
//!    to defer durability answers once the object is applied, and its barrier makes it
//!    durable.
//! 2. `put` checks that the bytes hash to the id, under the type, and the length; if not,
//!    it stores nothing.
//! 3. `put` of an object that is there already stores nothing and says so; many tasks may
//!    put one object at once, and all succeed.
//! 4. `get` returns the object or nothing, never other bytes; a damaged copy is an error.
//! 5. `has` is true exactly when `get` would return the object.
//! 6. `set_record` sets a key once: the same value again is fine, another one is an error
//!    that carries the value already there; of tasks that race, exactly one wins.
//! 7. `record` returns the value or nothing; `records` reads many keys at once, and answers
//!    for each what `record` would.
//! 8. After an error other than a refusal, the call may or may not have happened, never in
//!    part, and doing it again is safe.
//! 9. Many tasks may call a store at once, and clones share one store.
//! 10. A store that keeps regions keeps each namespace apart, and only the bytes of files in
//!     a region's.
//! 11. A region dropped holds nothing, and the rest is as it was.
//! 12. A store that keeps bubbles keeps each of their namespaces apart, as those of regions.
//! 13. A bubble goes through the trash, where it is refused, and from where it is restored
//!     whole or removed for good; nothing else is removed.
//!
//! [`MemObjects`] is the reference model: when it and the promises disagree, one of them
//! has a bug.
//!
//! # Typed helpers
//!
//! The rest of Urd thinks in objects, not in tags and bytes. [`ObjectBackendExt`], which
//! every store has, puts and gets any [`Object`](urd_types::object::Object) as a value of
//! its type, and contents by their [`ContentId`](urd_types::id::ContentId):
//!
//! ```
//! use urd_store::{MemObjects, ObjectBackend, ObjectBackendExt, SetOnce, StoreError};
//! use urd_types::changeset::{Changeset, Person, Timestamp};
//!
//! # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
//! let store = MemObjects::new();
//!
//! // An object is put, and found again by its id.
//! let author = Person { name: "Ada".into(), email: "ada@example.com".into() };
//! let changeset = Changeset::new(author, Timestamp { millis: 0, offset_minutes: 0 });
//! let id = store.put_object(&changeset).await?;
//! assert_eq!(store.get_object::<Changeset>(id).await?, Some(changeset));
//!
//! // A record is set once: the same value again is fine, another one is refused.
//! let key = [b"generation/".as_slice(), id.hash().as_bytes()].concat();
//! assert_eq!(store.set_record(key.clone(), b"1".to_vec()).await?, SetOnce::Stored);
//! assert_eq!(store.set_record(key.clone(), b"1".to_vec()).await?, SetOnce::Same);
//! let refused = store.set_record(key.clone(), b"2".to_vec()).await;
//! assert!(matches!(refused, Err(StoreError::RecordConflict { .. })));
//! assert_eq!(store.record(&key).await?, Some(b"1".to_vec()));
//! # Ok::<(), StoreError>(())
//! # }).unwrap();
//! ```
//!
//! # Frames
//!
//! A reader that sends objects on without reading them, such as a server, asks for an
//! object's frame ([`ObjectBackend::frame`]): the bytes of
//! [`urd_types::frame`], with the object's id, its type and its payload, whole or
//! compressed. A store that keeps frames gives them as they are, never encoded again;
//! others give one of the object whole. A frame's payload is not hashed on the way:
//! whoever reads the object last checks it against its id.
//!
//! The other way, a writer that received an object in a frame, such as a fetch, gives the
//! frame with the object ([`ObjectBackend::put_frame`]): a store that keeps frames may keep
//! it as it came, rather than compress the object again, once it has checked that the
//! frame is one of the object. Others store the object as a put does.
//!
//! # Reading stored trees
//!
//! The readers of stored trees and of long lists of file changes in [`urd_types`] take a
//! [`Fetch`](urd_types::shard::Fetch), which gives the bytes of an object from its hash.
//! [`StoreFetch`] is any store seen as one.
//!
//! # A store that fails on purpose
//!
//! The code above a store must be right when the store fails half way. [`Faulty`] wraps
//! any store and fails the calls a test chooses, by their number or by a predicate:
//! [before](Fault::Before) they reach the store below, or [after](Fault::After) it did
//! them. There is no randomness inside.
//!
//! # The contract
//!
//! With the `contract` feature, the `contract` module holds the tests every implementation
//! must pass, so that the crates that implement the trait run them in their own tests:
//! `contract::check` tests each promise that one process can observe (with
//! `contract::check_regions` and `contract::check_bubbles` for a store that keeps them), and
//! `contract::agrees_with_model` compares the store with a [`MemObjects`] on calls drawn
//! from a seed. Both are `async` and bring no runtime of their own, so a simulated runtime
//! can run them too.

mod backend;
mod bubble;
#[cfg(feature = "contract")]
pub mod contract;
mod error;
mod faulty;
mod fetch;
mod mem;
mod namespace;
mod typed;

pub use backend::{
    MAX_KEY_LEN, MAX_RECORDS_READ, MAX_VALUE_LEN, ObjectBackend, Put, SetOnce, Stored, check_key,
    check_keys, check_namespace, check_object, check_record, check_records,
};
pub use bubble::{BUBBLE_RECORDS_PREFIX, BubbleId, InvalidBubbleId, bubble_records_prefix};
pub use error::StoreError;
pub use faulty::{Call, Fault, Faulty, InjectedFault};
pub use fetch::StoreFetch;
pub use mem::{Counts, MemObjects};
pub use namespace::{
    InvalidRegionId, Namespace, REGION_RECORDS_PREFIX, RegionId, region_records_prefix,
};
pub use typed::ObjectBackendExt;
