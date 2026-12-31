//! The integration tests of urd-store, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

mod broken;
mod bubbles;
mod contract;
mod faulty;
mod fetch;
mod mem;
mod props;
mod regions;
mod typed;
