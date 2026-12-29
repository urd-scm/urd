//! The integration tests of urd-text, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

mod unified_cases;
#[path = "../unified_reader/mod.rs"]
mod unified_reader;

mod diff;
mod diff_props;
mod merge;
mod merge_exact;
mod merge_props;
mod render;
mod resolve_format;
mod resolve_known;
mod resolve_props;
mod resolve_realign;
mod resolve_rules;
mod size;
mod unified;
mod unified_git;
mod unified_props;
