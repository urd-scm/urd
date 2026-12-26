//! The daemon of a machine: what it fetches upstream, what it serves and to whom, and the
//! refs it keeps.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests may panic on bad fixtures"
)]

// The repositories in memory, the servers on the loopback and the random trees of the
// tests of the client and server of objects, which this daemon stands between.
#[path = "../../../urd-rpc/tests/common/mod.rs"]
mod rpc;

mod answers;
mod cache;
mod calls;
mod common;
mod flights;
mod region_access;
mod regions;
mod repos;
mod secret;
mod spoilt;
mod trust;
mod watch;
