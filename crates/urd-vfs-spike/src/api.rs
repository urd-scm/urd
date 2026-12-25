//! The shape of a request-driven filesystem: what every FUSE layer of the comparison calls,
//! and what the core calls back to drop what the kernel caches.
//!
//! Every operation names inodes by number, as FUSE (and NFSv3) does. The core answers from
//! memory; nothing here knows which layer carries the requests.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::sync::Arc;
use std::time::Duration;

/// The inode number of the top directory, as FUSE fixes it.
pub const ROOT: u64 = 1;

/// What an inode is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A directory.
    Dir,
    /// A regular file.
    File,
    /// A regular file with the executable bit.
    Exec,
    /// A symbolic link.
    Symlink,
}

impl Kind {
    /// The permission bits the mount shows (read-only).
    pub fn perm(self) -> u16 {
        match self {
            Kind::Dir | Kind::Exec => 0o555,
            Kind::File => 0o444,
            Kind::Symlink => 0o777,
        }
    }

    /// The `st_mode` type bits.
    pub fn type_bits(self) -> u32 {
        match self {
            Kind::Dir => libc::S_IFDIR,
            Kind::File | Kind::Exec => libc::S_IFREG,
            Kind::Symlink => libc::S_IFLNK,
        }
    }

    /// The `d_type` of a directory entry.
    pub fn dtype(self) -> u32 {
        match self {
            Kind::Dir => u32::from(libc::DT_DIR),
            Kind::File | Kind::Exec => u32::from(libc::DT_REG),
            Kind::Symlink => u32::from(libc::DT_LNK),
        }
    }
}

/// The attributes of an inode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attr {
    /// Its number.
    pub ino: u64,
    /// What it is.
    pub kind: Kind,
    /// Its size in bytes (a directory's: 0).
    pub size: u64,
    /// The time shown as mtime, ctime and atime, in seconds since the epoch.
    pub time: i64,
    /// The owner shown (the daemon's user).
    pub uid: u32,
    /// The group shown.
    pub gid: u32,
}

impl Attr {
    /// The full `st_mode`.
    pub fn mode(&self) -> u32 {
        self.kind.type_bits() | u32::from(self.kind.perm())
    }

    /// The link count shown.
    pub fn nlink(&self) -> u32 {
        if self.kind == Kind::Dir { 2 } else { 1 }
    }

    /// Blocks of 512 bytes.
    pub fn blocks(&self) -> u64 {
        self.size.div_ceil(512)
    }
}

/// The answer to a lookup.
#[derive(Clone, Copy, Debug)]
pub enum Lookup {
    /// The name is there.
    Found {
        /// Its attributes.
        attr: Attr,
        /// How long the kernel may keep the name.
        entry_ttl: Duration,
        /// How long the kernel may keep the attributes.
        attr_ttl: Duration,
    },
    /// The name is not there, and the kernel may remember that for `ttl` (a negative entry).
    Missing {
        /// How long the kernel may keep the absence.
        ttl: Duration,
    },
}

/// One entry of a directory listing.
#[derive(Clone, Debug)]
pub struct DirEntry {
    /// The inode number shown as `d_ino`.
    pub ino: u64,
    /// The offset of the *next* entry: what the kernel passes back to continue.
    pub next: u64,
    /// What it is.
    pub kind: Kind,
    /// Its name.
    pub name: Box<str>,
}

/// An open file.
#[derive(Clone, Debug)]
pub struct Opened {
    /// The handle the kernel passes back to `read` and `release`.
    pub fh: u64,
    /// The materialised file, which a layer may give the kernel for passthrough.
    pub backing: Arc<File>,
    /// Whether the kernel may keep the pages it cached at an earlier open.
    pub keep_cache: bool,
}

/// An error, as an errno.
pub type Errno = i32;

/// A filesystem the OS asks for every operation.
///
/// The methods are synchronous: the core answers from memory, and a layer that wants to
/// serve from tasks calls them from a task (they never block on the network in this
/// comparison; materialising a file writes to a local cache).
pub trait RequestFs: Send + Sync + 'static {
    /// The entry `name` in the directory `parent`. A found entry counts one lookup of its
    /// inode, which a later [`forget`](Self::forget) gives back.
    ///
    /// # Errors
    ///
    /// `ENOTDIR` if `parent` is not a directory, `ESTALE` if it is gone.
    fn lookup(&self, parent: u64, name: &OsStr) -> Result<Lookup, Errno>;

    /// The attributes of `ino`, and how long the kernel may keep them.
    ///
    /// # Errors
    ///
    /// `ESTALE` if it is gone.
    fn getattr(&self, ino: u64) -> Result<(Attr, Duration), Errno>;

    /// The entries of the directory `ino` from `offset` on (0 for the start), given to `add`
    /// one at a time until it returns `false` (the reply is full).
    ///
    /// # Errors
    ///
    /// `ENOTDIR`, `ESTALE`.
    fn readdir(&self, ino: u64, offset: u64, add: &mut dyn FnMut(&DirEntry) -> bool)
    -> Result<(), Errno>;

    /// The target of the symbolic link `ino`.
    ///
    /// # Errors
    ///
    /// `EINVAL` if it is not a link, `ESTALE`.
    fn readlink(&self, ino: u64) -> Result<Vec<u8>, Errno>;

    /// Opens the file `ino` for reading, materialising it in the file cache first.
    ///
    /// # Errors
    ///
    /// `EISDIR`, `EROFS` for a write, `EIO` if the cache fails, `ESTALE`.
    fn open(&self, ino: u64, flags: i32) -> Result<Opened, Errno>;

    /// At most `size` bytes of the open file `fh` from `offset`.
    ///
    /// # Errors
    ///
    /// `EBADF`, `EIO`.
    fn read(&self, ino: u64, fh: u64, offset: u64, size: u32) -> Result<Vec<u8>, Errno>;

    /// Closes the open file `fh`.
    fn release(&self, ino: u64, fh: u64);

    /// Gives back `nlookup` lookups of `ino`; at zero the core may drop it.
    fn forget(&self, ino: u64, nlookup: u64);

    /// Opens the directory `ino` (nothing to do but check it).
    ///
    /// # Errors
    ///
    /// `ENOTDIR`, `ESTALE`.
    fn opendir(&self, ino: u64) -> Result<(), Errno> {
        match self.getattr(ino)? {
            (attr, _) if attr.kind == Kind::Dir => Ok(()),
            _ => Err(libc::ENOTDIR),
        }
    }
}

/// What the kernel caches, as a layer lets the core drop it: called when the base moves,
/// never from inside a request.
pub trait KernelCache: Send + Sync {
    /// Drops the kernel's entry (positive or negative) for `name` in `parent`.
    ///
    /// # Errors
    ///
    /// Those of the device; `ENOENT` (nothing cached) is not an error.
    fn invalidate_entry(&self, parent: u64, name: &OsStr) -> io::Result<()>;

    /// Drops the kernel's attributes and cached pages of `ino`.
    ///
    /// # Errors
    ///
    /// Those of the device; `ENOENT` (nothing cached) is not an error.
    fn invalidate_inode(&self, ino: u64) -> io::Result<()>;

    /// Drops every cached entry of the mount at once (`FUSE_NOTIFY_INC_EPOCH`), if the
    /// layer and the kernel can: `Ok(false)` if not.
    ///
    /// # Errors
    ///
    /// Those of the device.
    fn increment_epoch(&self) -> io::Result<bool> {
        Ok(false)
    }
}

/// Whether an error from a notification only says that nothing was cached.
pub fn nothing_cached(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ENOENT)
}
