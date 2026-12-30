//! The integration tests of urd-derive, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

mod common;
mod scratch;

mod batch;
mod conflict;
mod content;
mod content_faults;
mod content_git;
mod content_regions;
mod cost;
mod framework;
mod graph;
mod graph_cost;
mod graph_failures;
mod graph_law;
mod law;
mod rules;
mod tree;
mod tree_id_by_hand;
mod tree_id_cache;
mod tree_id_cost;
mod tree_id_imported;
mod tree_id_kept;
mod tree_id_law;
mod tree_id_none;
mod tree_id_rules;
mod tree_id_value;
