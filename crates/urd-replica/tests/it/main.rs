//! The integration tests of urd-replica, in one program: each file beside this one is a
//! module of it, declared below.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests, which fail by panicking"
)]

mod contract;
mod cuts;
mod digest;
mod entropy;
mod entropy_speed;
mod node;
mod placement;
mod quorum;
mod reads;
mod records;
mod sim;
mod speed;
mod support;
