//! The integration tests of urd-segstore, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

#[path = "../support/mod.rs"]
mod support;

mod compression;
mod contains_many;
mod deferred;
mod determinism;
mod foreign_marks;
mod frames;
mod ids;
mod index;
mod memory;
mod older;
mod real;
mod scan;
mod segment;
mod sim;
mod speed;
