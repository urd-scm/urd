//! The integration tests of urd-wc, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

mod ignore_cases;
mod ignore_trees;
mod scenarios;
#[path = "../support/mod.rs"]
mod support;

mod cache;
mod clock;
mod conflict;
mod determinism;
mod ignore;
mod ignore_git;
mod ignore_props;
mod law;
mod level;
mod props;
mod real;
mod sim;
