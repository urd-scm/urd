//! The integration tests of urd-env, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

#[path = "../contract/mod.rs"]
mod contract;
#[path = "../toy/mod.rs"]
mod toy;

mod identity_across_processes;
mod lock_across_processes;
mod metadata_cost;
mod real;
mod trial_real;
