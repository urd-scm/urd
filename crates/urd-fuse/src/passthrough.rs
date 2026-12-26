//! Passthrough: an open file whose reads and writes the kernel serves itself from a
//! backing file, with no request.
//!
//! The filesystem registers an open file with the connection
//! ([`Connection::open_backing`]), which gives a [`BackingId`], and answers an open with it
//! ([`ReplyOpen::passthrough`](crate::reply::ReplyOpen::passthrough)). From the open on, the
//! kernel holds its own reference to the backing file: the id may be closed
//! ([`Connection::close_backing`]) as soon as the open is answered, or kept for other opens
//! and closed after their release.
//!
//! The kernel lets only a process with `CAP_SYS_ADMIN` in the initial user namespace
//! register backing files: elsewhere [`Connection::open_backing`] fails with `EPERM`
//! (`PermissionDenied`), and the filesystem answers a plain open and serves the reads
//! itself. A privileged helper that holds a descriptor of the same connection may register
//! files for it and hand over the ids ([`BackingId::from_raw`]).

use std::io;
use std::os::fd::{AsFd, BorrowedFd};

use crate::connection::Connection;
use crate::device;

/// The id of a backing file registered with a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BackingId(u32);

impl BackingId {
    /// The id `id`, registered with the connection by another holder of its descriptor.
    pub const fn from_raw(id: u32) -> BackingId {
        BackingId(id)
    }

    /// The id's number.
    pub const fn raw(self) -> u32 {
        self.0
    }
}

impl Connection {
    /// Registers the open file `file` as a backing file, for opens passed through to it.
    ///
    /// # Errors
    ///
    /// `PermissionDenied` (`EPERM`) without `CAP_SYS_ADMIN`; `Unsupported` if the
    /// connection didn't agree on passthrough; those of the device.
    pub fn open_backing(&self, file: BorrowedFd<'_>) -> io::Result<BackingId> {
        if !self.negotiated().passthrough() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the connection didn't agree on passthrough",
            ));
        }
        device::backing_open(self.fd().as_fd(), file).map(BackingId)
    }

    /// Unregisters the backing file `id`. Opens already passed through to it go on.
    ///
    /// # Errors
    ///
    /// Those of the device (`ENOENT` for an id not registered).
    pub fn close_backing(&self, id: BackingId) -> io::Result<()> {
        device::backing_close(self.fd().as_fd(), id.0)
    }
}
