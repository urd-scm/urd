//! The local store of immutable objects named by their hash.
//!
//! Objects are kept in **segments**: files that are only ever appended to, each a header
//! then one frame per object ([`segment`]). Recovery trusts no position, only frames that
//! verify: [`scan`] finds them in the bytes of a segment, whatever damage lies between them.

pub mod scan;
pub mod segment;
