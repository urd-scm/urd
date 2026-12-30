//! The integration tests of urd-cli, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

mod support;

mod agents;
mod amend;
mod apply;
mod attachments;
mod attestations;
mod binary;
mod codes;
mod commit;
mod config;
mod cost;
mod documents;
mod export;
mod export_git;
mod git_rules;
mod help_tree;
mod import;
mod import_power;
mod import_stream;
mod import_verify;
mod init;
mod land;
mod land_rules;
mod model;
mod nested;
mod output;
mod parts;
mod patch;
mod patch_git;
mod power;
mod process;
mod props;
mod read_cost;
mod reading;
mod redirect;
mod refs;
mod remote;
mod repository;
mod resolve;
mod revision;
mod status;
mod together;
mod view;
mod walk_speed;
mod workspaces;
mod writes;
