//! The integration tests of urd-import, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

mod exports;
#[path = "../imports/mod.rs"]
mod imports;
#[path = "../streams/mod.rs"]
mod streams;
#[path = "../support/mod.rs"]
mod support;

mod agree;
mod convert_changes;
mod convert_git;
mod convert_irregular;
mod convert_props;
mod convert_reads;
mod convert_speed;
mod environment;
mod errors;
mod export_from;
mod export_git;
mod export_law;
mod export_made;
mod export_memory;
mod export_speed;
mod export_unusual;
mod import_git;
mod import_held;
mod import_memory;
mod import_progress;
mod import_speed;
mod import_tags;
mod import_turns;
mod import_watch;
mod memory;
mod names;
mod objects;
mod processes;
mod speed;
mod stream_commands;
mod stream_git;
mod stream_marks;
mod stream_refusals;
mod stream_roundtrip;
mod verify;
