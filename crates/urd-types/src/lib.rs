//! Core data types of Urd.
//!
//! This crate performs no I/O. It defines how Urd names things ([`Hash`](struct@Hash) and the typed
//! identifiers in [`id`]) and how structured objects become bytes ([`cbor`]).

pub mod cbor;
pub mod hash;
pub mod id;

pub use hash::{Domain, Hash};
