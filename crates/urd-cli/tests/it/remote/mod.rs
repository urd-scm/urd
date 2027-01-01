//! Repositories on a server: published, cloned, and worked on through it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests may panic on bad fixtures"
)]

mod amend;
mod apply;
mod attachments;
mod attestations;
mod cache;
mod common;
mod conflicts;
mod exit;
mod guards;
mod interrupted;
mod links;
#[cfg(unix)]
mod login;
#[cfg(target_os = "linux")]
mod mount_conflicts;
#[cfg(target_os = "linux")]
mod mount_writes;
#[cfg(target_os = "linux")]
mod mounts;
mod moved;
mod node;
mod node_speed;
mod onto;
mod public;
#[cfg(target_os = "linux")]
mod redirect;
mod regions;
mod restricted;
mod same;
mod server;
mod speed;
mod workspaces;
