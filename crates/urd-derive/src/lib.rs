//! Values derived from changesets, computed once and stored.
//!
//! A changeset stores what changed: a list of paths, each with a new file or a deletion. It
//! does not store what the repository looks like after it. What shows files (a checkout, a
//! status, a diff, a listing) needs the directory tree of the changeset: it is **derived**,
//! computed from the changeset and from the tree of its first parent, stored, and never
//! computed again.
//!
//! This crate holds what every derived value shares. It reads and writes only through a
//! store ([`ObjectBackend`](urd_store::ObjectBackend)): it reads no clock, draws no random
//! number, spawns no task and opens no file. Which changesets to derive, and when, is left
//! to its callers.
//!
//! # A derived value
//!
//! A type of derived value implements [`Derived`]: a name and a version, how to compute the
//! value of a changeset from the changeset and the values of its parents, and the bytes the
//! value is stored as. [`derive()`] gives the value of a changeset, deriving and storing on the
//! way what is missing; [`derived`] reads it if it was derived, and derives nothing.
//!
//! # The mapping
//!
//! The value of type `T` for a changeset is a set-once record of the store (see
//! [`urd_store`]), its **mapping**:
//!
//! - key: the ASCII bytes `derived/<NAME>/<VERSION>/`, then the 32 bytes of the changeset's
//!   id, `NAME` and `VERSION` being those of `T`, the version in decimal with no leading zero
//!   ([`mapping_key`]);
//! - value: [`Derived::to_bytes`] of the value.
//!
//! Another version is another set of mappings: a type whose values change meaning, or
//! bytes, takes a new version, and the mappings of the old one stay, unread.
//!
//! # The rules
//!
//! 1. **Closure.** A mapping is written only when everything its value points to is in the
//!    store and durable, and the mappings of **all** the changeset's parents are written.
//!    So if a mapping is there, its data is there, and so are the mappings of every
//!    ancestor.
//! 2. **Order.** [`derive()`] reads the mapping. If it is missing, it finds the ancestors
//!    without one, reading changesets from the store and walking to their parents, and
//!    stops at every ancestor that has one. It derives them parents first, each once.
//! 3. **No recursion on history, no history in memory.** Nothing recurses once per
//!    changeset, and what is held for each changeset waiting to be derived is its id and
//!    its parents' ids, never its content: a chain of 100,000 changesets never derived is
//!    derived in one call, on a small stack.
//! 4. **Races are harmless.** Two derivations of one changeset at the same time, in one
//!    process or two, write the same objects and the same mapping, and both succeed.
//!    Nothing takes a lock.
//! 5. **A mapping that differs is a bug, said loudly.** If the store holds another value
//!    for a mapping being written, [`DeriveError::Conflict`] names the type, the changeset
//!    and both values. It is never retried, never overwritten.
//! 6. **Errors keep their kind**: the store failed ([`DeriveError::Store`], worth a retry);
//!    an object that must be there is missing ([`DeriveError::Missing`], with its id); an
//!    object does not decode, or a stored map is not laid out as its rule says
//!    ([`DeriveError::Damaged`]); the changeset is refused ([`DeriveError::Refused`]).
//!    After any error, rule 1 still holds for everything in the store, and the same call
//!    again finishes the work.
//! 7. No clock, no randomness, no task spawned, no file: only the store.

mod derived;
mod error;

pub use derived::{Derived, derive, derived, mapping_key};
pub use error::{DeriveError, Refusal, What};
