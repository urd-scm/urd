//! Repositories on a server: published, cloned, and worked on through it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests may panic on bad fixtures"
)]

#[path = "../support/mod.rs"]
mod support;

mod apply;
mod attachments;
mod attestations;
mod cache;
mod common;
mod exit;
mod guards;
mod interrupted;
mod links;
#[cfg(target_os = "linux")]
mod mount_writes;
#[cfg(target_os = "linux")]
mod mounts;
mod node;
mod node_speed;
#[cfg(target_os = "linux")]
mod redirect;
mod regions;
mod restricted;
mod same;
mod server;
mod speed;
mod workspaces;
