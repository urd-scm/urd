//! The integration tests of urd-git, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

mod against_git;
mod commit;
mod delta;
mod headed;
mod oid;
mod pack;
mod pack_git;
mod person;
mod speed;
mod stream;
mod stream_git;
mod stream_memory;
mod stream_roundtrip;
mod stream_speed;
mod tree;
