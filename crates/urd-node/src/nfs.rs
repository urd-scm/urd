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
//! - **Mounting takes root.** Urd's privileged helper mounts and unmounts where one answers
//!   ([`crate::helper`]); else the daemon runs `mount` and `umount` as root itself, or
//!   through `sudo -n` (see [`urd_nfs::mount`]).
//! - **The port is the mount's for its whole life.** The client connects again to whatever
//!   listens on it, so the server keeps listening until the mount is gone: a mount a
//!   program still uses when it is unmounted is detached, and served until the daemon
//!   ends.
//! - Redirected paths are not shown yet, nor is a file of the base held open counted as
//!   read by the passes of the caches.
//!
//! A mount found at the top of a working copy is never looked into before its server
//! answers: the system's table of mounts says what it is.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use urd_env::{Env, FileOf};
use urd_nfs::{Hidden, Server, Serving};
use urd_types::path::RepoPath;
use urd_vfs::{Overlay, Owner, ROOT, RequestFs, Source, Vfs};

use crate::helper::HelperLink;
use crate::mount::{HelperUse, MountedBy, ServeOptions};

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

/// Whether the NFS mount at `top` is to be taken as it is: an NFS mount of the loopback
/// on `port`, which a daemon before this one served. One on another port, which no record
/// names, is unmounted first. Read from the system's table of mounts, never through `top`.
pub async fn prepare<E: Env>(env: &E, top: &Path, port: u16) -> bool {
    let (fs, at) = (env.fs().clone(), top.to_path_buf());
    let found = env
        .blocking(move || urd_nfs::mount::mounted_port(&fs, &at))
        .await;
    match found {
        Ok(Some(found)) if port != 0 && found == port => true,
        Ok(Some(found)) => {
            tracing::info!(top = %top.display(), port = found, "an NFS mount of another port is unmounted");
            release(env, top).await;
            false
        }
        Ok(None) => false,
        Err(error) => {
            tracing::warn!(top = %top.display(), %error, "the table of mounts does not read");
            false
        }
    }
}

/// Unmounts what is left mounted over NFS at `top`, at once, the calls under way failed:
/// for a working copy that is forgotten unserved. Nothing if no NFS mount is there.
pub async fn release<E: Env>(env: &E, top: &Path) {
    let (fs, at) = (env.fs().clone(), top.to_path_buf());
    let mounted = env
        .blocking(move || urd_nfs::mount::mounted_port(&fs, &at))
        .await;
    if !matches!(mounted, Ok(Some(_))) {
        return;
    }
    let at = top.to_path_buf();
    let unmounted = move || match HelperLink::connect().map(|link| link.unmount(&at)) {
        Some(Ok(())) => Ok(()),
        _ => urd_nfs::mount::unmount(&at, true),
    };
    match env.blocking(unmounted).await {
        Ok(()) => {
            tracing::info!(top = %top.display(), "what was left mounted over NFS is unmounted");
        }
        Err(error) => {
            tracing::warn!(top = %top.display(), %error, "what was left mounted over NFS was not unmounted");
        }
    }
}

/// Whether an NFS mount of the loopback is at `top`, as the system's table of mounts says.
pub async fn is_mounted<E: Env>(env: &E, top: &Path) -> bool {
    let (fs, at) = (env.fs().clone(), top.to_path_buf());
    matches!(
        env.blocking(move || urd_nfs::mount::mounted_port(&fs, &at))
            .await,
        Ok(Some(_))
    )
}

/// A workspace served over NFS and mounted at a folder, until it is unmounted.
pub struct Served<E: Env, S: Source, O: Overlay<File = FileOf<E>>> {
    env: E,
    server: Arc<Server<E, S, O>>,
    serving: Option<Serving>,
    top: PathBuf,
    /// Whether it is mounted through the helper.
    helper: HelperUse,
    /// Who made the mount, once made.
    mounted_by: Option<MountedBy>,
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Served<E, S, O>
where
    E: 'static,
    S: 'static,
    O: 'static,
{
    /// Serves `vfs` on the port of `record` (one the system picks if it is 0, or if it is
    /// taken and `adopt` is not), as `options` say, without mounting it yet: see
    /// [`mount`](Self::mount). The core must count no lookups, and log its changes.
    ///
    /// # Errors
    ///
    /// If no port can be bound.
    pub async fn start(
        env: &E,
        vfs: Arc<Vfs<E, S, O>>,
        record: NfsRecord,
        adopt: bool,
        options: ServeOptions,
    ) -> io::Result<Self> {
        let hidden = hidden(&vfs, &options.hidden).await;
        let helper = options.helper.clone();
        let user = Owner {
            uid: rustix::process::getuid().as_raw(),
            gid: rustix::process::getgid().as_raw(),
        };
        let mut settings = urd_nfs::Options::new(user);
        settings.urd = options.urd;
        settings.hidden = hidden;
        // The kernel's client connects from a port only root binds: no other process of
        // the machine reaches the server.
        settings.reserved_ports = true;
        // New at each start: a client sends again what an earlier server answered as
        // written unstably, and not yet committed.
        let verifier = env.random_u64()?;
        let server = Arc::new(Server::new(
            env.clone(),
            vfs,
            record.salt,
            verifier,
            settings,
        ));
        let serving = match server.serve(record.port).await {
            Ok(serving) => serving,
            // A mount that needs no port of its own yet takes any.
            Err(error) if !adopt && record.port != 0 => {
                tracing::info!(port = record.port, %error, "a working copy's port is taken: another is picked");
                server.serve(0).await?
            }
            Err(error) => return Err(error),
        };
        Ok(Self {
            env: env.clone(),
            server,
            serving: Some(serving),
            top: PathBuf::new(),
            helper,
            mounted_by: None,
        })
    }

    /// Who made the mount: [`MountedBy::Helper`], [`MountedBy::Root`] or
    /// [`MountedBy::Sudo`]; `None` for one a daemon before made, taken as it is.
    pub fn mounted_by(&self) -> Option<MountedBy> {
        self.mounted_by
    }

    /// Whether reads are passed through to the files of the caches: never over NFS.
    pub fn passthrough(&self) -> bool {
        false
    }

    /// The port it listens on.
    pub fn port(&self) -> u16 {
        self.serving.as_ref().map_or(0, Serving::port)
    }

    /// Mounts it at the folder `top` with the system's NFS client; with `adopt`, takes the
    /// mount there as it is.
    ///
    /// # Errors
    ///
    /// Those of `mount`: `PermissionDenied` if the daemon is not root and `sudo` asks for a
    /// password. The server stops then.
    pub async fn mount(mut self, top: &Path, adopt: bool) -> io::Result<Self> {
        self.top = top.to_path_buf();
        if adopt {
            tracing::info!(top = %top.display(), port = self.port(), "an NFS mount a daemon before left is served again");
            return Ok(self);
        }
        let (at, port) = (top.to_path_buf(), self.port());
        let link = match &self.helper {
            HelperUse::Off => None,
            HelperUse::Auto => HelperLink::connect(),
            HelperUse::Link(link) => Some(Arc::clone(link)),
        };
        let mounted = self
            .env
            .blocking(move || {
                // The helper first; then root itself, or sudo.
                if let Some(link) = link {
                    match link.mount_nfs(port, &at) {
                        Ok(()) => return Ok(MountedBy::Helper),
                        Err(error) => {
                            tracing::info!(top = %at.display(), %error, "the privileged helper didn't mount NFS");
                        }
                    }
                }
                urd_nfs::mount::mount(&at, port).map(|()| {
                    if rustix::process::geteuid().is_root() {
                        MountedBy::Root
                    } else {
                        MountedBy::Sudo
                    }
                })
            })
            .await;
        match mounted {
            Ok(by) => {
                self.mounted_by = Some(by);
                Ok(self)
            }
            Err(error) => {
                self.stop().await;
                Err(if error.kind() == io::ErrorKind::PermissionDenied {
                    io::Error::new(
                        error.kind(),
                        format!(
                            "{error} (mounting NFS takes root: run the daemon as root, or let \
                             its user run mount and umount through sudo without a password)"
                        ),
                    )
                } else {
                    error
                })
            }
        }
    }

    /// The core it serves.
    pub fn vfs(&self) -> &Arc<Vfs<E, S, O>> {
        self.server.vfs()
    }

    /// The server.
    pub fn server(&self) -> &Arc<Server<E, S, O>> {
        &self.server
    }

    /// The folder it is mounted at.
    pub fn top(&self) -> &Path {
        &self.top
    }

    /// What touches the paths a move of the base changed, for a call that moves it.
    pub fn toucher(&self) -> Toucher<E> {
        Toucher {
            env: self.env.clone(),
            top: self.top.clone(),
        }
    }

    /// Drops what the core names as stale: NFS has no word for it, and the client asks
    /// again at each open of a file, and once its attributes expire.
    pub fn invalidate(&self) -> usize {
        self.vfs().take_invalidations().len()
    }

    /// Unmounts it, after making the workspace's changes durable, and stops the server.
    ///
    /// # Errors
    ///
    /// `ResourceBusy` if a process uses the mount: it is then unmounted lazily, out of the
    /// tree of folders at once, and the server serves the processes that still use it
    /// until the daemon stops. Or the failure of `umount` or of the sync.
    pub async fn unmount(mut self) -> io::Result<()> {
        let synced = self.vfs().sync().await;
        let at = self.top.clone();
        let port = self.port();
        let helper = !matches!(self.mounted_by, Some(MountedBy::Root | MountedBy::Sudo))
            && !matches!(self.helper, HelperUse::Off);
        let link = match &self.helper {
            HelperUse::Link(link) if link.is_open() => Some(Arc::clone(link)),
            _ => None,
        };
        let unmounted = self
            .env
            .blocking(move || {
                // The helper's (or one a daemon before made) through the helper, which
                // unmounts lazily only: whether the client still holds the server says if
                // a program uses it.
                if helper
                    && let Some(link) = link.or_else(HelperLink::connect)
                    && link.unmount(&at).is_ok()
                {
                    return if urd_nfs::mount::client_of(port) == Some(true) {
                        Err(io::Error::new(
                            io::ErrorKind::ResourceBusy,
                            format!(
                                "{} is in use: it is unmounted once the last program lets go",
                                at.display()
                            ),
                        ))
                    } else {
                        Ok(())
                    };
                }
                match urd_nfs::mount::unmount(&at, false) {
                    Err(error) if error.kind() == io::ErrorKind::ResourceBusy => {
                        urd_nfs::mount::unmount(&at, true)?;
                        Err(error)
                    }
                    other => other,
                }
            })
            .await;
        match unmounted {
            Ok(()) => {
                self.stop().await;
                synced.map_err(|error| io::Error::other(error.to_string()))
            }
            Err(error) if error.kind() == io::ErrorKind::ResourceBusy => {
                // Detached, still used: its port stays the server's.
                if let Some(serving) = self.serving.take() {
                    let server = Arc::clone(&self.server);
                    tokio::spawn(async move {
                        // Served until the daemon's runtime ends.
                        let _held = (serving, server);
                        std::future::pending::<()>().await;
                    });
                }
                Err(error)
            }
            Err(error) => {
                self.stop().await;
                Err(error)
            }
        }
    }

    /// Stops the server, and closes the handles of the core it kept.
    async fn stop(&mut self) {
        if let Some(serving) = self.serving.take() {
            serving.stop().await;
        }
        self.server.close_handles().await;
    }
}

/// Opens, through the mount, the paths a move of the base changed: a handle that a call
/// holds while the mount serves.
#[derive(Clone, Debug)]
pub struct Toucher<E: Env> {
    env: E,
    top: PathBuf,
}

impl<E: Env> Toucher<E> {
    /// Opens and closes each of `changed`, and each folder above it, from the top down, so
    /// that the client asks the server again for what it kept of them: how many paths were
    /// opened, or tried.
    ///
    /// # Errors
    ///
    /// None yet: a path that fails to open is no matter.
    pub async fn touch(&self, changed: &[RepoPath]) -> io::Result<usize> {
        let (top, changed) = (self.top.clone(), changed.to_vec());
        Ok(self
            .env
            .blocking(move || urd_nfs::mount::touch(&top, &changed))
            .await)
    }
}

/// The entries `paths` name in `vfs`, by directory: those found.
async fn hidden<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    paths: &[RepoPath],
) -> Hidden {
    let mut hidden = Hidden::new();
    'paths: for path in paths {
        let names: Vec<&str> = path.components().collect();
        let Some((last, above)) = names.split_last() else {
            continue;
        };
        let mut dir = ROOT;
        for name in above {
            match vfs.lookup(dir, name.as_bytes()).await {
                Ok(entry) => dir = entry.attr.ino,
                Err(_) => continue 'paths,
            }
        }
        hidden
            .entry(dir)
            .or_default()
            .insert(last.as_bytes().to_vec());
    }
    hidden
}
