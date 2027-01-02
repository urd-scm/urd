//! The integration tests of urd-local, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

#[path = "../harness/mod.rs"]
mod harness;
mod support;

mod bubbles;
mod contract;
mod deferred;
mod determinism;
mod dir;
mod group;
mod index;
mod init;
mod levels;
mod listing;
mod lock;
mod reading;
mod records;
mod records_speed;
mod regions;
