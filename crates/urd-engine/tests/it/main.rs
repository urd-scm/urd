//! The integration tests of urd-engine, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

#[path = "../common/mod.rs"]
mod common;
#[path = "../harness/mod.rs"]
mod harness;

mod agents;
mod amend;
mod attachment_history;
mod attachment_history_crash;
mod attachment_history_model;
mod attachments;
mod attestations;
mod bubble_crash;
mod bubble_races;
mod bubble_speed;
mod bubbles;
mod changes;
mod conflicted;
mod content_faults;
mod contents;
mod cost;
mod create;
mod determinism;
mod failures;
mod future_sizes;
mod history;
mod import_speed;
mod infos;
mod init;
mod land;
mod land_contended;
mod land_copies;
mod land_cost;
mod land_dst;
mod land_failures;
mod land_known;
mod land_known_crash;
mod land_known_speed;
mod land_merge;
mod land_rules;
mod land_rules_speed;
mod land_sim;
mod land_speed;
mod map_prefix;
mod model;
mod names;
mod ops_speed;
mod put;
mod put_batch;
mod put_speed;
mod put_time;
mod query_cost;
mod query_faults;
mod races;
mod reads;
mod ref_races;
mod refs;
mod refs_cost;
mod refs_model;
mod region_access;
mod region_crash;
mod region_history;
mod region_history_crash;
mod region_races;
mod regions;
mod state;
mod syncs;
mod tag_changesets;
mod tree_id;
mod tree_id_cache;
mod tree_id_speed;
mod workspace_onto;
mod workspace_sync;
mod workspaces;
