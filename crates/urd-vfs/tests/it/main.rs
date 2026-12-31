//! The integration tests of urd-vfs, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

#[path = "../support/mod.rs"]
mod support;

mod access;
mod changed;
mod conflicts;
mod core;
mod crash;
mod durable;
mod ladder;
mod listing;
mod model;
mod moves;
mod speed;
mod uncounted;
