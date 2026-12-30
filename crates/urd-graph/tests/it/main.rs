//! The integration tests of urd-graph, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

mod histories;
mod sources;

mod cost;
mod graph;
mod graph_props;
mod stored_cost;
mod stored_failures;
mod stored_props;
mod stored_record;
