//! Workspaces served over NFS version 3 on the loopback, mounted for real by the system's
//! NFS client through `sudo mount`, and used as programs use a folder: the model of the FUSE
//! mounts run over NFS, a daemon's working copy across its restarts, its moves and its
//! crashes, a folder of thousands of names, and what it all costs beside FUSE.
//!
//! Mounting NFS takes root, so the tests run only where `URD_NFS_MOUNT_TESTS=required` (as
//! in CI's job of NFS mounts), which also makes a missing `mount.nfs` or a `sudo` that asks
//! for a password a failure; elsewhere they are skipped, the reason printed. Each test
//! mounts at a folder of its own under the build's folder for tests, and unmounts even when
//! it fails. They mount one at a time.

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
    clippy::cast_precision_loss,
    reason = "a model test names each call in one place, with sizes that fit"
)]

// The repositories in memory and the servers on the loopback of the tests of the client and
// server of objects, upstream of the daemon.
#[path = "../../../urd-rpc/tests/common/mod.rs"]
mod rpc;

// What the FUSE mount tests share, of which the NFS tests take what is not about mounting.
#[path = "../mount/support.rs"]
mod fuse;

mod support;

// The model of the FUSE mounts, over NFS: `crate::support` serves its workspaces.
#[path = "../mount/model.rs"]
mod model;

mod crash;
mod daemon;
mod listener;
mod speed;
