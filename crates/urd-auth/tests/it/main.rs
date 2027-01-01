//! The integration tests of urd-auth, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

mod created;
mod ids;
mod kept;
mod mint;
mod people;
mod rights;
mod ssh;
mod tokens;
