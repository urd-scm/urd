//! The two ways the daemon serves a virtual working copy: FUSE, by default, or NFS version 3
//! on the loopback ([`crate::nfs`]), as its record says. The working copies call both alike.

use std::io;
use std::sync::Arc;

use urd_env::{Env, FileOf};
use urd_types::path::RepoPath;
use urd_vfs::{Overlay, Source, Vfs};

use crate::mount;
use crate::nfs::{self, Toucher};

/// A workspace mounted at a folder, and served there until it is unmounted.
pub(crate) enum Served<E: Env, S: Source, O: Overlay<File = FileOf<E>>> {
    /// By FUSE.
    Fuse(mount::Served<E, S, O>),
    /// By NFS.
    Nfs(nfs::Served<E, S, O>),
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Served<E, S, O>
where
    E: 'static,
    S: 'static,
    O: 'static,
{
    /// The core it serves.
    pub(crate) fn vfs(&self) -> &Arc<Vfs<E, S, O>> {
        match self {
            Self::Fuse(served) => served.vfs(),
            Self::Nfs(served) => served.vfs(),
        }
    }

    /// Who made its mount: `None` for an NFS mount a daemon before made.
    pub(crate) fn mounted_by(&self) -> Option<mount::MountedBy> {
        match self {
            Self::Fuse(served) => Some(served.mounted_by()),
            Self::Nfs(served) => served.mounted_by(),
        }
    }

    /// Whether its large files' reads are passed through to the files of the caches.
    pub(crate) fn passthrough(&self) -> bool {
        match self {
            Self::Fuse(served) => served.passthrough(),
            Self::Nfs(served) => served.passthrough(),
        }
    }

    /// What tells the kernel what is stale, for a call that changes the workspace while
    /// it is served.
    pub(crate) fn notifier(&self) -> Notifier<E, S, O> {
        match self {
            Self::Fuse(served) => Notifier::Fuse(served.notifier()),
            Self::Nfs(served) => Notifier::Nfs(served.toucher()),
        }
    }

    /// Tells the kernel what the changes it didn't make left stale, as the core names it:
    /// over NFS, which has no word for it, only forgets them. How many there were.
    ///
    /// # Errors
    ///
    /// The first failure of the FUSE device.
    pub(crate) async fn invalidate(&self) -> io::Result<usize> {
        match self {
            Self::Fuse(served) => Box::pin(served.invalidate()).await,
            Self::Nfs(served) => Ok(served.invalidate()),
        }
    }

    /// Unmounts it, after making the workspace's changes durable.
    ///
    /// # Errors
    ///
    /// `ResourceBusy` if a process uses the mount: it is then unmounted lazily. Or the
    /// failure of unmounting or of the sync.
    pub(crate) async fn unmount(self) -> io::Result<()> {
        // Boxed, as the futures of the daemon are deep enough.
        match self {
            Self::Fuse(served) => Box::pin(served.unmount()).await,
            Self::Nfs(served) => Box::pin(served.unmount()).await,
        }
    }
}

/// Tells the kernel of a mount what changes it didn't make left stale: a handle that a call
/// holds while the mount serves.
pub(crate) enum Notifier<E: Env, S: Source, O: Overlay<File = FileOf<E>>> {
    /// Of a FUSE mount: notifications through the device.
    Fuse(mount::Notifier<E, S, O>),
    /// Of an NFS mount: opens through the mount.
    Nfs(Toucher<E>),
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Notifier<E, S, O> {
    /// Tells the kernel what a move of the base, which changed the paths `changed`, made
    /// stale: how many notifications were sent, or paths opened.
    ///
    /// # Errors
    ///
    /// The first failure of the FUSE device.
    pub(crate) async fn moved(&self, changed: &[RepoPath]) -> io::Result<usize> {
        match self {
            Self::Fuse(notifier) => notifier.tell(true).await,
            Self::Nfs(toucher) => toucher.touch(changed).await,
        }
    }

    /// Binds the folder of the redirection `path`, asked as a bind, into the mount: whether
    /// it is bound (a link, where it can't be).
    ///
    /// # Errors
    ///
    /// The failure of the FUSE device.
    pub(crate) async fn bind_redirection(&self, path: &RepoPath) -> io::Result<bool> {
        match self {
            Self::Fuse(notifier) => notifier.bind_redirection(path).await,
            Self::Nfs(_) => Ok(false),
        }
    }

    /// Undoes the bind of the redirection `path`, if it is bound.
    ///
    /// # Errors
    ///
    /// The helper's failure: the bind stays.
    pub(crate) async fn unbind_redirection(&self, path: &RepoPath) -> io::Result<()> {
        match self {
            Self::Fuse(notifier) => notifier.unbind_redirection(path).await,
            Self::Nfs(_) => Ok(()),
        }
    }

    /// Tells the kernel to drop what it holds of the entry at `path`, once `path` is
    /// redirected or no longer is.
    ///
    /// # Errors
    ///
    /// The failure of the FUSE device.
    pub(crate) async fn forget_redirection(&self, path: &RepoPath) -> io::Result<()> {
        match self {
            Self::Fuse(notifier) => notifier.forget_redirection(path).await,
            Self::Nfs(_) => Ok(()),
        }
    }
}
