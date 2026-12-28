//! Workspaces mounted for real, through `fusermount3`, and used as programs use a folder.
//!
//! Each test mounts at a folder of its own under the build's folder for tests
//! (`CARGO_TARGET_TMPDIR`), and unmounts even when it fails. Without `/dev/fuse` or
//! `fusermount3` the tests are skipped with the reason printed, unless
//! `URD_FUSE_MOUNT_TESTS=required` (as in CI), which makes that a failure. They mount one at
//! a time.

#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests and their helpers, which may panic on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests use a real mount as programs do: files, folders, threads and processes"
)]
#![allow(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a model test names each call in one place, with sizes that fit"
)]

// The repositories in memory and the servers on the loopback of the tests of the client and
// server of objects, upstream of the daemon.
#[path = "../../../urd-rpc/tests/common/mod.rs"]
mod rpc;

// The kernel's side of a session, on a fake device: requests written as the kernel writes
// them, and the answers read back.
#[path = "../../../urd-fuse/tests/kernel/mod.rs"]
mod kernel;

mod support;

mod adapter;
mod bind;
mod daemon;
mod helper;
mod invalidate;
mod model;
mod redirect;
mod sandbox;
mod service;
mod shown;
mod speed;
