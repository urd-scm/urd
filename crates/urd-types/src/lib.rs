//! Core data types of Urd.
//!
//! This crate performs no I/O. It defines how Urd names things ([`Hash`](struct@Hash) and the
//! typed identifiers in [`id`]), how structured objects become bytes ([`cbor`] and
//! [`object`]), the objects of history ([`path`], [`changeset`], [`tree`]), the disagreements
//! a workspace keeps as data ([`conflict`]), how large
//! directories and long lists of file changes are cut into objects ([`shard`]), and how
//! objects are framed on disk and on the wire ([`frame`]); and who did a piece of work beside
//! its person, when an agent did it ([`agent`]).

pub mod agent;
pub mod cbor;
pub mod changeset;
pub mod conflict;
pub mod frame;
pub mod hash;
pub mod id;
pub mod object;
pub mod path;
pub mod shard;
pub mod tree;

mod schema;

pub use hash::{Domain, Hash};
