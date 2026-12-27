//! The privileged helper (`urd-privhelper`), as the daemon uses it: one connection, shared
//! by the mounts it made, for as long as they are served.
//!
//! The helper is optional. [`HelperLink::connect`] gives `None` where none answers, and
//! the daemon mounts as it would without it: FUSE through `fusermount3`, NFS as root or
//! through `sudo -n`, redirections as links. With one, the daemon mounts FUSE through it,
//! so that reads of large files can be passed through to the files of its caches (see
//! [`crate::mount`]), binds the folders of the redirections asked as binds, and mounts NFS.
//!
//! A FUSE mount's handle, and the backing files registered through it, belong to the
//! connection that made it: the link keeps that connection while the daemon runs. Each
//! request is bounded in time ([`REQUEST_TIME`]); one that fails on the connection itself
//! (it ended, or an answer didn't come in time) ends the link, after which every call
//! fails at once, and the mounts it made go on without passthrough. Unmounting needs no
//! handle: a link that ended unmounts through a new connection.

use std::io;
use std::os::fd::BorrowedFd;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use urd_privhelper::client::{Client, Error, FuseMount, SOCKET, SOCKET_VAR};

/// The longest a request to the helper may take, sent and answered.
pub const REQUEST_TIME: Duration = Duration::from_secs(10);

/// A connection to the privileged helper, shared by the mounts it made.
pub struct HelperLink {
    client: Mutex<Option<Client>>,
}

impl std::fmt::Debug for HelperLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HelperLink")
            .field("open", &self.is_open())
            .finish()
    }
}

impl HelperLink {
    /// Connects to the helper, at its socket (or where `URD_PRIVHELPER_SOCKET` says):
    /// `None` if none answers there, or this user may not reach it.
    pub fn connect() -> Option<Arc<Self>> {
        let path = std::env::var_os(SOCKET_VAR).unwrap_or_else(|| SOCKET.into());
        let client = Client::connect_to(Path::new(&path)).ok()?;
        client.set_timeout(Some(REQUEST_TIME)).ok()?;
        Some(Self::from_client(client))
    }

    /// The link of a connected client: for a test, a fake helper's.
    pub fn from_client(client: Client) -> Arc<Self> {
        Arc::new(Self {
            client: Mutex::new(Some(client)),
        })
    }

    /// Whether the connection is still open: it ends once a request fails on it.
    pub fn is_open(&self) -> bool {
        self.lock().is_some()
    }

    fn lock(&self) -> MutexGuard<'_, Option<Client>> {
        self.client.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `call` on the connection; one that fails on the connection itself ends it.
    fn with<T>(&self, call: impl FnOnce(&mut Client) -> Result<T, Error>) -> Result<T, Error> {
        let mut held = self.lock();
        let Some(client) = held.as_mut() else {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::NotConnected,
                "the connection to the helper ended",
            )));
        };
        let result = call(client);
        if matches!(result, Err(Error::Io(_) | Error::Malformed(_))) {
            *held = None;
        }
        result
    }

    /// Mounts FUSE at the folder `at`, which root may enter too if `allow_root`.
    ///
    /// # Errors
    ///
    /// The helper's refusal, or the failure of the request.
    pub fn mount_fuse(&self, at: &Path, allow_root: bool) -> Result<FuseMount, Error> {
        self.with(|client| {
            if allow_root {
                client.mount_fuse_allow_root(at)
            } else {
                client.mount_fuse(at)
            }
        })
    }

    /// Registers the open file `file` as a backing file of the FUSE mount `handle`.
    ///
    /// # Errors
    ///
    /// The helper's refusal; [`Error::Unsupported`] on a kernel without passthrough.
    pub fn backing_open(&self, handle: u32, file: BorrowedFd<'_>) -> Result<u32, Error> {
        self.with(|client| client.backing_open(handle, file))
    }

    /// Unregisters the backing file `id` of the FUSE mount `handle`.
    ///
    /// # Errors
    ///
    /// The helper's refusal, or the failure of the request.
    pub fn backing_close(&self, handle: u32, id: u32) -> Result<(), Error> {
        self.with(|client| client.backing_close(handle, id))
    }

    /// Binds the folder `source` onto the folder `target`, inside a mount the helper made.
    ///
    /// # Errors
    ///
    /// The helper's refusal, or the failure of the request.
    pub fn bind(&self, source: &Path, target: &Path) -> Result<(), Error> {
        self.with(|client| client.bind(source, target))
    }

    /// Mounts the NFS server on `port` of the loopback at the folder `at`.
    ///
    /// # Errors
    ///
    /// The helper's refusal, or the failure of the request.
    pub fn mount_nfs(&self, port: u16, at: &Path) -> Result<(), Error> {
        self.with(|client| client.mount_nfs(port, at))
    }

    /// Unmounts, lazily, the mount at `at` the helper made for this user: through a new
    /// connection if this one ended.
    ///
    /// # Errors
    ///
    /// The helper's refusal, or the failure of the request.
    pub fn unmount(&self, at: &Path) -> Result<(), Error> {
        if self.is_open() {
            return self.with(|client| client.unmount(at));
        }
        match Self::connect() {
            Some(fresh) => fresh.with(|client| client.unmount(at)),
            None => Err(Error::Io(io::Error::new(
                io::ErrorKind::NotConnected,
                "no helper answers",
            ))),
        }
    }
}

#[cfg(test)]
mod tests;
