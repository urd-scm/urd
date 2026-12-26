//! Notifications: the filesystem tells the kernel to drop what it caches.
//!
//! A notification is a message with no request behind it, written on the session's
//! descriptor from any thread. The kernel answers it at once, as the result of the write;
//! a notification about something the kernel doesn't hold (`ENOENT`) is a success here,
//! since the kernel then has nothing stale.
//!
//! When the base of a tree moves under the mount, an epoch increment drops every name the
//! kernel caches at once, but leaves the cached pages of a file that is open, mapped or
//! someone's working directory: every changed node the kernel may hold also needs
//! [`Connection::inval_inode`].

use std::ffi::OsStr;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;

use rustix::io::Errno as Raw;

use crate::abi::{self, flags, init_flags, notify_code};
use crate::connection::Connection;
use crate::device;

/// The first minor version that knows `FUSE_NOTIFY_INC_EPOCH`.
const INC_EPOCH_MINOR: u32 = 44;

impl Connection {
    /// Drops the cached attributes of the node `ino`, and its cached pages from `offset`
    /// for `len` bytes: a negative `offset` keeps the pages, a `len` of 0 or less means to
    /// the end.
    ///
    /// # Errors
    ///
    /// Those of the device (`ENODEV` once the connection is gone).
    pub fn inval_inode(&self, ino: u64, offset: i64, len: i64) -> io::Result<()> {
        let out = abi::NotifyInvalInodeOut {
            ino,
            off: offset,
            len,
        };
        self.notify(notify_code::INVAL_INODE, &[&out.to_bytes()])
    }

    /// Drops the cached name `name` in the directory `parent`, and the attributes of
    /// `parent`.
    ///
    /// # Errors
    ///
    /// A name longer than the protocol carries, or those of the device.
    pub fn inval_entry(&self, parent: u64, name: &OsStr) -> io::Result<()> {
        self.entry(parent, name, 0)
    }

    /// Marks the cached name `name` in `parent` expired without dropping it: the kernel
    /// asks again on its next lookup, but a working directory or a mount under it stays
    /// (`FUSE_EXPIRE_ONLY`, from 7.38).
    ///
    /// # Errors
    ///
    /// `Unsupported` if the kernel doesn't offer it, a name too long, or those of the
    /// device.
    pub fn expire_entry(&self, parent: u64, name: &OsStr) -> io::Result<()> {
        if !self.negotiated().offers(init_flags::HAS_EXPIRE_ONLY) {
            return Err(unsupported("expiring an entry"));
        }
        self.entry(parent, name, flags::EXPIRE_ONLY)
    }

    /// Tells the kernel that the name `name` in `parent`, which named the node `child`, is
    /// gone: as [`inval_entry`](Connection::inval_entry), and the kernel also drops a
    /// mount on it and stops anyone from opening it.
    ///
    /// # Errors
    ///
    /// A name too long, or those of the device.
    pub fn delete(&self, parent: u64, child: u64, name: &OsStr) -> io::Result<()> {
        let name = name.as_bytes();
        let out = abi::NotifyDeleteOut {
            parent,
            child,
            namelen: name_len(name)?,
            padding: 0,
        };
        self.notify(notify_code::DELETE, &[&out.to_bytes(), name, &[0]])
    }

    /// Increments the epoch of the mount: every name the kernel cached before is looked up
    /// again (`FUSE_NOTIFY_INC_EPOCH`, from 7.44). Cached pages of nodes in use stay: see
    /// the module's documentation.
    ///
    /// # Errors
    ///
    /// `Unsupported` before 7.44, or those of the device.
    pub fn inc_epoch(&self) -> io::Result<()> {
        if self.negotiated().minor < INC_EPOCH_MINOR {
            return Err(unsupported("incrementing the epoch"));
        }
        self.notify(notify_code::INC_EPOCH, &[])
    }

    /// Asks the kernel to send again every request it still waits for an answer to, each
    /// with [`UNIQUE_RESEND`](abi::UNIQUE_RESEND) in its `unique` (`FUSE_NOTIFY_RESEND`,
    /// with [`HAS_RESEND`](init_flags::HAS_RESEND)): for a process that took the
    /// connection over from one that read requests it never answered.
    ///
    /// # Errors
    ///
    /// `Unsupported` if the kernel doesn't offer it, or those of the device.
    pub fn resend(&self) -> io::Result<()> {
        if !self.negotiated().offers(init_flags::HAS_RESEND) {
            return Err(unsupported("resending requests"));
        }
        self.notify(notify_code::RESEND, &[])
    }

    fn entry(&self, parent: u64, name: &OsStr, flags: u32) -> io::Result<()> {
        let name = name.as_bytes();
        let out = abi::NotifyInvalEntryOut {
            parent,
            namelen: name_len(name)?,
            flags,
        };
        self.notify(notify_code::INVAL_ENTRY, &[&out.to_bytes(), name, &[0]])
    }

    fn notify(&self, code: i32, parts: &[&[u8]]) -> io::Result<()> {
        match device::write_message(self.fd().as_fd(), 0, code, parts) {
            Err(e) if e.raw_os_error() == Some(Raw::NOENT.raw_os_error()) => Ok(()),
            r => r,
        }
    }
}

/// The length of a name, which the kernel takes up to `FUSE_NAME_MAX` (1024) bytes.
fn name_len(name: &[u8]) -> io::Result<u32> {
    const NAME_MAX: usize = 1024;
    if name.len() > NAME_MAX {
        return Err(io::Error::from(Raw::NAMETOOLONG));
    }
    u32::try_from(name.len()).map_err(|_| io::Error::from(Raw::NAMETOOLONG))
}

fn unsupported(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("the kernel doesn't support {what}"),
    )
}
