//! The integration tests of urd-nfs, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

mod support;

mod listing;
mod parse;
mod protocol;
mod restart;
