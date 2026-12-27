//! The checks: what the helper does for whom, against a [`System`] that makes the calls.
//!
//! [`Helper`] holds what the helper remembers: the mounts it made, by user (kept in a state
//! file through [`System::save_state`], so that a restarted helper still knows them), and
//! the mounts reserved by requests under way. A [`Connection`] holds what lasts as long as
//! one client's connection: the FUSE devices it mounted and the backing files it
//! registered, which [`Helper::disconnect`] unregisters.
//!
//! Each verb checks everything before it acts, and refuses with the first check that fails
//! ([`Refusal`]); after a mount, it checks the mount landed where it was asked, and undoes
//! it otherwise. The checks are written against [`System`], so that the tests run each of
//! them against a fake system; [`crate::linux::LinuxSystem`] is the real one.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::mountinfo::MountEntry;
use crate::protocol::{CheckedPath, Refusal};
use crate::state::{Kind, Record};

/// An error number of the system (`errno`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Errno(pub i32);

impl Errno {
    /// `ENOENT`.
    pub const NOENT: Errno = Errno(2);
    /// `EIO`.
    pub const IO: Errno = Errno(5);
    /// `EBADF`.
    pub const BADF: Errno = Errno(9);
    /// `EACCES`.
    pub const ACCES: Errno = Errno(13);
    /// `EPERM`.
    pub const PERM: Errno = Errno(1);
    /// `ENOTDIR`.
    pub const NOTDIR: Errno = Errno(20);
    /// `EINVAL`.
    pub const INVAL: Errno = Errno(22);
    /// `ENOTTY`: an ioctl the kernel doesn't know.
    pub const NOTTY: Errno = Errno(25);
    /// `ENOSYS`: a system call the kernel doesn't have.
    pub const NOSYS: Errno = Errno(38);
    /// `ELOOP`: a symbolic link where none is followed.
    pub const LOOP: Errno = Errno(40);
    /// `EXDEV`: `openat2` left the tree it was confined to.
    pub const XDEV: Errno = Errno(18);
    /// `EOPNOTSUPP`.
    pub const OPNOTSUPP: Errno = Errno(95);
}

impl fmt::Debug for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "errno {}", self.0)
    }
}

/// Who calls, from the socket's peer credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caller {
    /// The user id.
    pub uid: u32,
    /// The group id, which a FUSE mount takes as `group_id`.
    pub gid: u32,
    /// The process id, for the log.
    pub pid: i32,
}

/// Where an object lies: its mount, read without asking the filesystem (no request to a
/// FUSE or NFS server, no permission check of a FUSE mount).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ident {
    /// The mount's id, as `/proc/self/mountinfo` gives it.
    pub mnt_id: u64,
    /// The filesystem's device (major, minor).
    pub dev: (u32, u32),
    /// Whether the object is the root of its mount.
    pub mount_root: bool,
}

/// What an object is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileType {
    /// A folder.
    Dir,
    /// A regular file.
    File,
    /// Anything else (a link, a device, a socket, a pipe).
    Other,
}

/// An object's type, owner and mode, read from its filesystem's cached attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    /// Its type.
    pub kind: FileType,
    /// Its owner.
    pub uid: u32,
    /// Its mode's permission bits, set-id bits included (`0o7777`).
    pub mode: u32,
}

/// A TCP socket that listens on a port, from `/proc/net/tcp` and `/proc/net/tcp6`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Listener {
    /// Whether it takes connections to 127.0.0.1 (it listens on 127.0.0.1, on every
    /// address, or on IPv6's every address or mapped loopback).
    pub loopback: bool,
    /// Its owner.
    pub uid: u32,
}

/// The system calls the checks need. Every call on a descriptor acts on that descriptor:
/// nothing here resolves a path again once it is open.
pub trait System: Send + Sync {
    /// A descriptor: an open file of the helper on the real system.
    type Fd: Send;

    /// Opens the folder at `path`, walked from `/` without following any symbolic link
    /// (`ELOOP` if a component is one), as an `O_PATH` descriptor.
    ///
    /// # Errors
    ///
    /// The system's.
    fn open_folder(&self, path: &CheckedPath) -> Result<Self::Fd, Errno>;

    /// Where `fd` lies, without asking its filesystem anything.
    ///
    /// # Errors
    ///
    /// The system's; `ENOSYS` on a kernel that can't tell (before Linux 5.8).
    fn identify(&self, fd: &Self::Fd) -> Result<Ident, Errno>;

    /// What `fd` is, from the cached attributes of its filesystem.
    ///
    /// # Errors
    ///
    /// The system's.
    fn stat(&self, fd: &Self::Fd) -> Result<Stat, Errno>;

    /// Whether the folder `fd` holds nothing but `.` and `..`.
    ///
    /// # Errors
    ///
    /// The system's.
    fn is_empty(&self, fd: &Self::Fd) -> Result<bool, Errno>;

    /// The mounts of the helper's mount namespace.
    ///
    /// # Errors
    ///
    /// The system's, or `EIO` if the table can't be read.
    fn mounts(&self) -> Result<Vec<MountEntry>, Errno>;

    /// The TCP sockets that listen on `port`.
    ///
    /// # Errors
    ///
    /// The system's, or `EIO` if the tables can't be read.
    fn listeners(&self, port: u16) -> Result<Vec<Listener>, Errno>;

    /// Opens the FUSE device and mounts it on the folder `at`, for `uid` and `gid`, with
    /// the fixed options; gives the device and the root of the new mount.
    ///
    /// # Errors
    ///
    /// The system's.
    fn mount_fuse(&self, at: &Self::Fd, uid: u32, gid: u32) -> Result<(Self::Fd, Self::Fd), Errno>;

    /// Mounts the NFS server on `port` of 127.0.0.1 on the folder `at`, with the fixed
    /// options; gives the root of the new mount.
    ///
    /// # Errors
    ///
    /// The system's.
    fn mount_nfs(&self, at: &Self::Fd, port: u16) -> Result<Self::Fd, Errno>;

    /// Binds the folder `source` onto the folder `target`, `nosuid` and `nodev`; gives the
    /// root of the new mount.
    ///
    /// # Errors
    ///
    /// The system's.
    fn bind(&self, source: &Self::Fd, target: &Self::Fd) -> Result<Self::Fd, Errno>;

    /// Detaches the mount whose root `root` is (a lazy unmount).
    ///
    /// # Errors
    ///
    /// The system's.
    fn detach(&self, root: &Self::Fd) -> Result<(), Errno>;

    /// Registers the open file `file` as a backing file of the FUSE connection of
    /// `device`; gives its id.
    ///
    /// # Errors
    ///
    /// The system's: `ENOTTY` or `EOPNOTSUPP` on a kernel without passthrough, `EPERM` if
    /// the connection didn't agree on it.
    fn backing_open(&self, device: &Self::Fd, file: &Self::Fd) -> Result<u32, Errno>;

    /// Unregisters the backing file `id` of the FUSE connection of `device`.
    ///
    /// # Errors
    ///
    /// The system's.
    fn backing_close(&self, device: &Self::Fd, id: u32) -> Result<(), Errno>;

    /// The state file's bytes, if there is one.
    ///
    /// # Errors
    ///
    /// The system's.
    fn load_state(&self) -> Result<Option<Vec<u8>>, Errno>;

    /// Replaces the state file with `bytes`, whole or not at all. Without a state folder,
    /// does nothing.
    ///
    /// # Errors
    ///
    /// The system's.
    fn save_state(&self, bytes: &[u8]) -> Result<(), Errno>;
}

/// The places the helper never mounts on nor binds from, by path: the system's trees.
/// Mount points and sources must be owned by the caller already; this keeps a folder a
/// user happens to own there out as well.
pub const FORBIDDEN: &[&str] = &[
    "/bin",
    "/boot",
    "/dev",
    "/efi",
    "/etc",
    "/lib",
    "/lib32",
    "/lib64",
    "/libx32",
    "/nix",
    "/proc",
    "/root",
    "/run",
    "/sbin",
    "/snap",
    "/sys",
    "/usr",
    "/var/cache",
    "/var/db",
    "/var/empty",
    "/var/lib",
    "/var/lock",
    "/var/log",
    "/var/mail",
    "/var/run",
    "/var/spool",
];

/// The filesystems the helper mounts on, binds from and takes backing files from, by the
/// type `/proc/self/mountinfo` gives: local disks and memory. Not FUSE or NFS (whose
/// servers a user may run, and whose calls may never return), not the kernel's own
/// (`proc`, `sysfs`, ...).
pub const LOCAL_FILESYSTEMS: &[&str] = &[
    "bcachefs", "btrfs", "ext2", "ext3", "ext4", "f2fs", "tmpfs", "xfs", "zfs",
];

/// The type a FUSE mount of the helper shows.
pub const FUSE_TYPE: &str = "fuse.urd";

/// The type an NFS mount of the helper shows.
pub const NFS_TYPE: &str = "nfs";

/// Whether `path` lies under a [`FORBIDDEN`] place.
pub fn is_forbidden(path: &CheckedPath) -> bool {
    let _ = path;
    todo!()
}

/// The limits of the helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// FUSE and NFS mounts per user.
    pub mounts_per_user: usize,
    /// Binds per user.
    pub binds_per_user: usize,
    /// FUSE mounts held (as handles) per connection.
    pub handles_per_connection: usize,
    /// Backing files registered per connection.
    pub backing_per_connection: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            mounts_per_user: 64,
            binds_per_user: 256,
            handles_per_connection: 64,
            backing_per_connection: 4096,
        }
    }
}

/// How a verb ended, when not done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// A check failed; nothing was done (or what was done was undone).
    Refused(Refusal, String),
    /// The system can't.
    Unsupported(String),
    /// The checks passed and a system call failed.
    Failed(Errno, String),
}

impl Answer {
    /// The refusal, if it is one.
    pub fn refusal(&self) -> Option<Refusal> {
        match self {
            Answer::Refused(r, _) => Some(*r),
            _ => None,
        }
    }
}

/// A FUSE mount a connection made: the helper's copy of its device, and the backing files
/// registered through it.
struct Handle<Fd> {
    device: Fd,
    mnt_id: u64,
    ids: BTreeSet<u32>,
}

/// What one client's connection holds.
pub struct Connection<Fd> {
    caller: Caller,
    handles: BTreeMap<u32, Handle<Fd>>,
    next_handle: u32,
    backing: usize,
}

impl<Fd> fmt::Debug for Connection<Fd> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("caller", &self.caller)
            .field("handles", &self.handles.keys().collect::<Vec<_>>())
            .field("backing", &self.backing)
            .finish_non_exhaustive()
    }
}

impl<Fd> Connection<Fd> {
    /// Who the connection is for.
    pub fn caller(&self) -> Caller {
        self.caller
    }

    /// How many backing files it has registered and not unregistered.
    pub fn backing(&self) -> usize {
        self.backing
    }
}

/// The mounts the helper made, and those under way.
#[derive(Default)]
struct Table {
    records: Vec<Record>,
    /// Mounts (FUSE and NFS) being made, by user, counted against the limit.
    pending: BTreeMap<u32, usize>,
}

/// The helper: the checks, over a system.
pub struct Helper<S: System> {
    sys: S,
    limits: Limits,
    table: Mutex<Table>,
}

impl<S: System> Helper<S> {
    /// A helper over `sys` with `limits`, which knows again the mounts of the state file
    /// (an unreadable or malformed one is ignored: the helper then refuses to unmount what
    /// it made before, rather than guess).
    pub fn new(sys: S, limits: Limits) -> Helper<S> {
        let _ = (sys, limits);
        todo!()
    }

    /// The system.
    pub fn system(&self) -> &S {
        &self.sys
    }

    /// The mounts the helper knows, for the tests and the log.
    pub fn records(&self) -> Vec<Record> {
        self.table().records.clone()
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts a connection for `caller`.
    ///
    /// # Errors
    ///
    /// [`Refusal::RootCaller`] for root.
    pub fn connect(&self, caller: Caller) -> Result<Connection<S::Fd>, Answer> {
        let _ = caller;
        todo!()
    }

    /// `mount-fuse`: mounts FUSE at `mountpoint` for the caller; gives the handle and the
    /// device, which the response hands over (the helper keeps its own copy until the
    /// connection ends).
    ///
    /// # Errors
    ///
    /// A refusal, or the system's error.
    pub fn mount_fuse<'c>(
        &self,
        conn: &'c mut Connection<S::Fd>,
        mountpoint: &CheckedPath,
    ) -> Result<(u32, &'c S::Fd), Answer> {
        let _ = (conn, mountpoint);
        todo!()
    }

    /// `backing-open`: registers `file` as a backing file of the mount `handle`.
    ///
    /// # Errors
    ///
    /// A refusal, [`Answer::Unsupported`] on a kernel without passthrough, or the system's
    /// error.
    pub fn backing_open(
        &self,
        conn: &mut Connection<S::Fd>,
        handle: u32,
        file: &S::Fd,
    ) -> Result<u32, Answer> {
        let _ = (conn, handle, file);
        todo!()
    }

    /// `backing-close`: unregisters the backing file `id` of the mount `handle`.
    ///
    /// # Errors
    ///
    /// A refusal, or the system's error.
    pub fn backing_close(
        &self,
        conn: &mut Connection<S::Fd>,
        handle: u32,
        id: u32,
    ) -> Result<(), Answer> {
        let _ = (conn, handle, id);
        todo!()
    }

    /// `bind`: binds `source` onto `target`, inside a mount the helper made for the caller.
    ///
    /// # Errors
    ///
    /// A refusal, or the system's error.
    pub fn bind(
        &self,
        conn: &Connection<S::Fd>,
        source: &CheckedPath,
        target: &S::Fd,
    ) -> Result<(), Answer> {
        let _ = (conn, source, target);
        todo!()
    }

    /// `mount-nfs`: mounts the caller's NFS server on `port` of 127.0.0.1 at `mountpoint`.
    ///
    /// # Errors
    ///
    /// A refusal, or the system's error.
    pub fn mount_nfs(
        &self,
        conn: &Connection<S::Fd>,
        port: u16,
        mountpoint: &CheckedPath,
    ) -> Result<(), Answer> {
        let _ = (conn, port, mountpoint);
        todo!()
    }

    /// `unmount`: detaches the mount whose root `root` is, which the helper made for the
    /// caller (and forgets the binds inside it, which go with it).
    ///
    /// # Errors
    ///
    /// A refusal, or the system's error.
    pub fn unmount(&self, conn: &Connection<S::Fd>, root: &S::Fd) -> Result<(), Answer> {
        let _ = (conn, root);
        todo!()
    }

    /// Ends a connection: unregisters the backing files it registered, and lets go of its
    /// devices (the mounts stay, until unmounted).
    pub fn disconnect(&self, conn: Connection<S::Fd>) {
        let _ = conn;
        todo!()
    }
}

#[cfg(test)]
mod tests;
