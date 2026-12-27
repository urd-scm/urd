//! The real system: the calls of [`System`] made with `rustix` on Linux 5.8 or later (the
//! new mount API, `openat2`, the mount id and mount-root attribute of `statx`).

use std::io;
use std::os::fd::OwnedFd;
use std::path::Path;

use crate::mountinfo::MountEntry;
use crate::policy::{Errno, Ident, Listener, Stat, System};
use crate::protocol::CheckedPath;

/// The system the helper runs on.
pub struct LinuxSystem {
    root: OwnedFd,
    state_dir: Option<OwnedFd>,
}

impl LinuxSystem {
    /// The system, keeping the state file in `state_dir` if given: a folder owned by this
    /// process's user, which no one else may write, reached without links.
    ///
    /// # Errors
    ///
    /// If `/` can't be opened, or `state_dir` is not such a folder.
    pub fn new(state_dir: Option<&Path>) -> io::Result<LinuxSystem> {
        let _ = state_dir;
        todo!()
    }
}

impl System for LinuxSystem {
    type Fd = OwnedFd;

    fn open_folder(&self, path: &CheckedPath) -> Result<OwnedFd, Errno> {
        let _ = (path, &self.root, &self.state_dir);
        todo!()
    }

    fn identify(&self, fd: &OwnedFd) -> Result<Ident, Errno> {
        let _ = fd;
        todo!()
    }

    fn stat(&self, fd: &OwnedFd) -> Result<Stat, Errno> {
        let _ = fd;
        todo!()
    }

    fn is_empty(&self, fd: &OwnedFd) -> Result<bool, Errno> {
        let _ = fd;
        todo!()
    }

    fn mounts(&self) -> Result<Vec<MountEntry>, Errno> {
        todo!()
    }

    fn listeners(&self, port: u16) -> Result<Vec<Listener>, Errno> {
        let _ = port;
        todo!()
    }

    fn mount_fuse(&self, at: &OwnedFd, uid: u32, gid: u32) -> Result<(OwnedFd, OwnedFd), Errno> {
        let _ = (at, uid, gid);
        todo!()
    }

    fn mount_nfs(&self, at: &OwnedFd, port: u16) -> Result<OwnedFd, Errno> {
        let _ = (at, port);
        todo!()
    }

    fn bind(&self, source: &OwnedFd, target: &OwnedFd) -> Result<OwnedFd, Errno> {
        let _ = (source, target);
        todo!()
    }

    fn detach(&self, root: &OwnedFd) -> Result<(), Errno> {
        let _ = root;
        todo!()
    }

    fn backing_open(&self, device: &OwnedFd, file: &OwnedFd) -> Result<u32, Errno> {
        let _ = (device, file);
        todo!()
    }

    fn backing_close(&self, device: &OwnedFd, id: u32) -> Result<(), Errno> {
        let _ = (device, id);
        todo!()
    }

    fn load_state(&self) -> Result<Option<Vec<u8>>, Errno> {
        todo!()
    }

    fn save_state(&self, bytes: &[u8]) -> Result<(), Errno> {
        let _ = bytes;
        todo!()
    }
}
