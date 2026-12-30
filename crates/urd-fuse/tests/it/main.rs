//! The integration tests of urd-fuse, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

#[path = "../kernel/mod.rs"]
mod kernel;

mod abi;
mod mount;
mod request;
mod session;
mod speed;
