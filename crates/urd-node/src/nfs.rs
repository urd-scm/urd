//! Virtual working copies served over NFS version 3 on the loopback (`urd-nfs`) rather than
//! FUSE: the system's NFS client mounts the daemon's server, on a port of its own for each
//! working copy.
//!
//! # What differs from FUSE
//!
//! - **The kernel outlives the daemon.** The mount is hard: while the daemon is away, as
//!   when it restarts or crashes, the client waits for it and sends again each call it was
//!   not answered. So the daemon keeps the port and the salt of a working copy's file
//!   handles in its record, serves it again on the same port at its next start, and takes
//!   the mount it finds there as its own ([`prepare`]). The core counts no lookups (the
//!   client never says it forgot one) and logs each change before its call answers (see
//!   [`urd_nfs`]).
//! - **Nothing tells the client what is stale.** After a move of the base, the daemon opens
//!   and closes each path the move changed, and each folder above it, through the mount
//!   ([`Toucher`]): the client asks the server again at each open.
//! - **Mounting takes root.** Until a privileged helper does it, the daemon runs `mount`
//!   and `umount` as root itself, or through `sudo -n` (see [`urd_nfs::mount`]).
//! - Redirected paths are not shown yet, nor is a file of the base held open counted as
//!   read by the passes of the caches.
//!
//! A mount found at the top of a working copy is never looked into before its server
//! answers: the system's table of mounts says what it is.

use std::io;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use urd_env::{Env, FileOf};
use urd_vfs::{Overlay, Source, Vfs};

use crate::mount::ServeOptions;

/// What the record of a working copy served over NFS keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NfsRecord {
    /// The port of the loopback it is served on: 0 until it is first served.
    pub port: u16,
    /// The salt of its file handles, the same across the daemon's starts.
    pub salt: u64,
}

impl NfsRecord {
    /// The record of a new working copy, its salt drawn from `env`.
    ///
    /// # Errors
    ///
    /// If the system gives no randomness.
    pub fn new<E: Env>(env: &E) -> io::Result<Self> {
        Ok(Self {
            port: 0,
            salt: env.random_u64()?,
        })
    }
}

/// A workspace served over NFS and mounted at a folder, until it is unmounted.
pub struct Served<E: Env, S: Source, O: Overlay<File = FileOf<E>>> {
    vfs: Arc<Vfs<E, S, O>>,
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Served<E, S, O>
where
    E: 'static,
    S: 'static,
    O: 'static,
{
    /// Serves `vfs` on the port of `record`, as `options` say, without mounting it yet.
    ///
    /// # Errors
    ///
    /// Always, for now.
    pub async fn start(
        env: &E,
        vfs: Arc<Vfs<E, S, O>>,
        record: NfsRecord,
        adopt: bool,
        options: ServeOptions,
    ) -> io::Result<Self> {
        let _ = (env, vfs, record, adopt, options);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "not served over NFS yet",
        ))
    }

    /// The port it listens on.
    pub fn port(&self) -> u16 {
        0
    }

    /// Mounts it at the folder `top`.
    ///
    /// # Errors
    ///
    /// Always, for now.
    pub async fn mount(self, top: &Path, adopt: bool) -> io::Result<Self> {
        let _ = (top, adopt);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "not mounted over NFS yet",
        ))
    }

    /// The core it serves.
    pub fn vfs(&self) -> &Arc<Vfs<E, S, O>> {
        &self.vfs
    }

    /// Unmounts it.
    ///
    /// # Errors
    ///
    /// None, for now.
    pub async fn unmount(self) -> io::Result<()> {
        Ok(())
    }
}
