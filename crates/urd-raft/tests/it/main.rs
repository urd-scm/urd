//! The tests of a repository's metadata as the state of a group: one program.

// The generators, the comparison of answers and the runs in the simulation of the store's
// own tests: a group must agree with the store in memory as a plain store does.
#[path = "../../../urd-meta/tests/it/support/mod.rs"]
mod support;

mod agreement;
mod conversion;
mod crash;
mod determinism;
mod sizes;
mod speed;
mod suite;
