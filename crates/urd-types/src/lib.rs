//! Core data types of Urd.
//!
//! This crate performs no I/O. It defines how Urd names things ([`Hash`](struct@Hash) and the
//! typed identifiers in [`id`]), how structured objects become bytes ([`cbor`]), and paths
//! inside a repository ([`path`]).

pub mod cbor;
pub mod hash;
pub mod id;
pub mod path;

pub use hash::{Domain, Hash};
