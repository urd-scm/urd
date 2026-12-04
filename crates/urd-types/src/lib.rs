//! Core data types of Urd.
//!
//! This crate performs no I/O. It defines how Urd names things ([`Hash`](struct@Hash) and the
//! typed identifiers in [`id`]), how structured objects become bytes ([`cbor`] and
//! [`object`]), and the objects of history ([`path`], [`changeset`], [`tree`]).

pub mod cbor;
pub mod changeset;
pub mod hash;
pub mod id;
pub mod object;
pub mod path;
pub mod tree;

mod schema;

pub use hash::{Domain, Hash};
