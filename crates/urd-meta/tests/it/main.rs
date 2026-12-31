//! The integration tests of urd-meta, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

#[path = "../harness/mod.rs"]
mod harness;
mod support;

mod agreement;
mod deferred;
mod determinism;
mod group;
mod local;
mod many;
mod placed;
mod rules;
