//! The integration tests of urd-rpc, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

#[path = "../common/mod.rs"]
mod common;

mod amend;
mod answers;
mod attachments;
mod attestations;
mod auth;
mod auth_speed;
mod bounds;
mod conflicts;
mod differential;
mod errors;
mod fetch;
mod hostile;
mod land;
mod land_rules;
mod objects;
mod objects_answers;
mod objects_speed;
mod protocols;
mod region_access;
mod regions;
mod server_ops;
mod speed;
mod sync;
mod transport;
mod view;
mod view_speed;
mod watch;
mod watch_workspaces;
mod workspace_onto;
