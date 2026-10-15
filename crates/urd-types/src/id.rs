//! Typed identifiers.
//!
//! An identifier is a [`Hash`](crate::Hash) that knows which kind of object it names. All
//! identifiers share one representation (32 bytes), but each kind is a distinct type,
//! so passing a tree id where a changeset id is expected is a compile error.
//!
//! # Specification
//!
//! Provide these identifier types, one per [`Domain`](crate::Domain):
//!
//! | Type          | Domain                | Debug output            |
//! |---------------|-----------------------|-------------------------|
//! | `ContentId`   | `Domain::Content`     | `ContentId(<hex>)`      |
//! | `ChunkId`     | `Domain::Chunk`       | `ChunkId(<hex>)`        |
//! | `ChangesetId` | `Domain::Changeset`   | `ChangesetId(<hex>)`    |
//! | `TreeId`      | `Domain::Tree`        | `TreeId(<hex>)`         |
//!
//! Each of them must:
//!
//! - be `Copy`, `Eq`, `Ord`, `Hash`, `Send`, `Sync`, and exactly 32 bytes in memory;
//! - have `fn of(bytes: &[u8]) -> Self` (hash in its own domain),
//!   `fn from_hash(hash: Hash) -> Self` and `fn hash(&self) -> Hash`;
//! - `Display` as the plain 64-character hex of its hash;
//! - parse from that hex with `FromStr` (same errors as [`Hash`](crate::Hash)).
//!
//! Adding a fifth kind later should be a few lines, not a copy of everything above.
//! The tests in `tests/id.rs` are the executable version of this list.
//!
//! ```
//! use urd_types::id::{ChangesetId, TreeId};
//!
//! let cs = ChangesetId::of(b"a changeset");
//! let tree = TreeId::of(b"a tree");
//! assert_ne!(cs.hash(), tree.hash());
//! ```
//!
//! Mixing kinds must not compile:
//!
//! ```compile_fail
//! use urd_types::id::{ChangesetId, TreeId};
//!
//! fn wants_tree(_: TreeId) {}
//! wants_tree(ChangesetId::of(b"a changeset"));
//! ```
