//! The calls a mount makes: [`RequestFs`], and what its calls take and give.
//!
//! Every operation names inodes by number, as FUSE and NFS do. The core answers what it
//! holds at once: the future of a call that needs nothing fetched completes on its first
//! poll, so that a backend can poll it once on the thread that read the request and answer
//! inline, and hand only the calls that wait for a fetch to a task.

use std::future::Future;
use std::path::PathBuf;
use std::time::SystemTime;

use crate::error::Errno;

/// The inode number of the top directory, as FUSE fixes it.
pub const ROOT: u64 = 1;

/// What an inode is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A regular file.
    File,
    /// A directory.
    Dir,
    /// A symbolic link.
    Symlink,
}

/// The attributes of an inode.
///
/// There is no owner: a backend shows the daemon's user and group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attr {
    /// Its number.
    pub ino: u64,
    /// What it is.
    pub kind: Kind,
    /// Its size in bytes: a file's length, a link's target's length, 0 for a directory.
    pub size: u64,
    /// The permission bits, `0o7777` at most. A repository keeps only whether the owner may
    /// execute a file; the rest is the workspace's.
    pub perm: u16,
    /// The number of links: 1 for a file or a link (there are no hard links), and 1 for a
    /// directory, which says "unknown" to the tools that count subdirectories by it.
    pub nlink: u32,
    /// The time of the last change to the content.
    pub mtime: SystemTime,
    /// The time of the last change to the inode.
    pub ctime: SystemTime,
    /// The time of the last access: the core keeps none, and gives the time of the last
    /// change to the content.
    pub atime: SystemTime,
}

/// The answer to a call that names an entry: lookup, create, mkdir, symlink.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The attributes of the inode.
    pub attr: Attr,
    /// The generation of the inode number: always 0, as the core never gives a number
    /// twice, even across restarts.
    pub generation: u64,
}

/// A time a call sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeSet {
    /// The time of the call.
    Now,
    /// This time.
    At(SystemTime),
}

/// What a `setattr` changes: each field that is `Some`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SetAttr {
    /// The new length of a file: cut, or extended with zeros.
    pub size: Option<u64>,
    /// The new permission bits (`& 0o7777`). A link keeps its own, `0o777`.
    pub perm: Option<u16>,
    /// The new time of access, which the core keeps as nothing (see [`Attr::atime`]).
    pub atime: Option<TimeSet>,
    /// The new time of the last change to the content.
    pub mtime: Option<TimeSet>,
}

/// How a file is opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the independent flags of open(2), which readers already know"
)]
pub struct OpenFlags {
    /// To read.
    pub read: bool,
    /// To write.
    pub write: bool,
    /// Every write goes to the end of the file, whatever its offset.
    pub append: bool,
    /// Cut the file to nothing first.
    pub truncate: bool,
    /// For `create`: fail if the name is taken, rather than open what is there.
    pub exclusive: bool,
}

impl OpenFlags {
    /// To read only.
    pub const fn read_only() -> Self {
        Self {
            read: true,
            write: false,
            append: false,
            truncate: false,
            exclusive: false,
        }
    }

    /// To read and write.
    pub const fn read_write() -> Self {
        Self {
            write: true,
            ..Self::read_only()
        }
    }
}

/// How a rename treats a name that is taken.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenameFlags {
    /// Fail with [`Errno::Exist`] rather than replace (`RENAME_NOREPLACE`).
    pub no_replace: bool,
    /// Swap the two entries, which must both exist (`RENAME_EXCHANGE`).
    pub exchange: bool,
}

/// An open file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opened {
    /// The handle the backend passes back to `read`, `write` and `release`.
    pub fh: u64,
    /// Whether the kernel may keep the pages it cached at an earlier open: true for a file
    /// whose content is still the base's, which never changes under a mount.
    pub keep_cache: bool,
    /// The file that holds the content, for a backend that passes reads through to the
    /// kernel: for a handle opened to read only, the file in the content cache (unchanged
    /// file) or in the overlay (changed file). A path of the environment's file system.
    pub backing: Option<PathBuf>,
    /// The content's length at the open (after a truncation it asks for): what a backend
    /// that passes reads through decides by, without asking for the attributes again.
    pub size: u64,
}

/// An entry of a directory listing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirEntry<'a> {
    /// Its name.
    pub name: &'a str,
    /// Its inode number.
    pub ino: u64,
    /// What it is.
    pub kind: Kind,
    /// The offset of the next entry: what the backend passes back to go on after this one.
    pub next: u64,
    /// Its attributes, in a listing with attributes (readdirplus): taking such an entry
    /// counts a lookup of its inode, as a lookup does.
    pub attr: Option<Attr>,
}

/// The totals of the file system, for `statfs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatFs {
    /// The size of a block, in bytes.
    pub block_size: u32,
    /// The blocks the files take.
    pub blocks: u64,
    /// The blocks free.
    pub blocks_free: u64,
    /// The blocks free to a user.
    pub blocks_available: u64,
    /// The inodes: files and directories.
    pub files: u64,
    /// The inodes free.
    pub files_free: u64,
    /// The longest name, in bytes.
    pub name_max: u32,
}

/// A file system the operating system asks for every operation, by inode number: what FUSE
/// and NFS backends call.
///
/// # Answers at once
///
/// The future of a call that needs nothing fetched from the source completes on its first
/// poll: a backend polls it once where it read the request and answers inline, and moves
/// only a call that returns `Pending` to a task. The calls that may wait are those that
/// read what the core has not loaded yet: a directory's tree (lookup, opendir, readdir,
/// and the calls that change a directory), a file's content (open, a first write or a cut
/// that keeps bytes, readlink), and [`fsync`](Self::fsync), which waits for the disk.
///
/// # Lookups
///
/// Each entry the core gives by name (lookup, create, mkdir, symlink, an entry of a listing
/// with attributes) counts one lookup of its inode, which [`forget`](Self::forget) gives
/// back. The core never relies on it: an unreferenced inode that holds no change can be
/// dropped at any time and made again from its number.
///
/// # Names
///
/// Names are bytes, as the kernel gives them; the core takes only those a path of a
/// repository can hold: UTF-8 ([`Errno::IlSeq`] otherwise), at most 255 bytes
/// ([`Errno::NameTooLong`]), with no `/` or NUL ([`Errno::Inval`]).
pub trait RequestFs: Send + Sync {
    /// The entry `name` of the directory `parent`. `.` is the directory itself and `..` its
    /// parent.
    ///
    /// # Errors
    ///
    /// [`Errno::NoEnt`] if there is none, [`Errno::NotDir`] if `parent` is not a directory,
    /// [`Errno::Stale`] if it is gone.
    fn lookup(&self, parent: u64, name: &[u8])
    -> impl Future<Output = Result<Entry, Errno>> + Send;

    /// Gives back `count` lookups of `ino`.
    fn forget(&self, ino: u64, count: u64);

    /// The attributes of `ino`.
    ///
    /// # Errors
    ///
    /// [`Errno::Stale`] if it is gone.
    fn getattr(&self, ino: u64) -> impl Future<Output = Result<Attr, Errno>> + Send;

    /// Changes the attributes of `ino` that `set` names, and gives them all. `fh` is the
    /// handle the change goes through, if any.
    ///
    /// # Errors
    ///
    /// [`Errno::IsDir`] to cut a directory, [`Errno::Inval`] to cut a link,
    /// [`Errno::Stale`].
    fn setattr(
        &self,
        ino: u64,
        fh: Option<u64>,
        set: SetAttr,
    ) -> impl Future<Output = Result<Attr, Errno>> + Send;

    /// The target of the link `ino`.
    ///
    /// # Errors
    ///
    /// [`Errno::Inval`] if it is not a link.
    fn readlink(&self, ino: u64) -> impl Future<Output = Result<Vec<u8>, Errno>> + Send;

    /// Makes a link `name` in `parent`, to `target`.
    ///
    /// # Errors
    ///
    /// [`Errno::Exist`] if the name is taken.
    fn symlink(
        &self,
        parent: u64,
        name: &[u8],
        target: &[u8],
    ) -> impl Future<Output = Result<Entry, Errno>> + Send;

    /// Makes a directory `name` in `parent`, with the permission bits of `mode`.
    ///
    /// # Errors
    ///
    /// [`Errno::Exist`] if the name is taken.
    fn mkdir(
        &self,
        parent: u64,
        name: &[u8],
        mode: u32,
    ) -> impl Future<Output = Result<Entry, Errno>> + Send;

    /// Removes the file or link `name` of `parent`. A handle open on it keeps working.
    ///
    /// # Errors
    ///
    /// [`Errno::NoEnt`], [`Errno::IsDir`] for a directory.
    fn unlink(&self, parent: u64, name: &[u8]) -> impl Future<Output = Result<(), Errno>> + Send;

    /// Removes the empty directory `name` of `parent`.
    ///
    /// # Errors
    ///
    /// [`Errno::NoEnt`], [`Errno::NotDir`], [`Errno::NotEmpty`].
    fn rmdir(&self, parent: u64, name: &[u8]) -> impl Future<Output = Result<(), Errno>> + Send;

    /// Moves the entry `name` of `parent` to `new_name` in `new_parent`, as `renameat2`
    /// does with `flags`.
    ///
    /// # Errors
    ///
    /// [`Errno::NoEnt`]; [`Errno::Inval`] for both flags, or a directory moved into itself;
    /// [`Errno::Exist`] with `no_replace`; [`Errno::NotDir`], [`Errno::IsDir`] or
    /// [`Errno::NotEmpty`] for a replacement that may not be.
    fn rename(
        &self,
        parent: u64,
        name: &[u8],
        new_parent: u64,
        new_name: &[u8],
        flags: RenameFlags,
    ) -> impl Future<Output = Result<(), Errno>> + Send;

    /// Opens the file `ino`. Opened to write, or to cut, the file is copied into the overlay
    /// first; opened to read, an unchanged file is fetched into the content cache.
    ///
    /// # Errors
    ///
    /// [`Errno::IsDir`], [`Errno::Loop`] for a link, [`Errno::Io`] if the source fails.
    fn open(
        &self,
        ino: u64,
        flags: OpenFlags,
    ) -> impl Future<Output = Result<Opened, Errno>> + Send;

    /// At most `size` bytes of the open file from `offset`: fewer only at its end.
    ///
    /// # Errors
    ///
    /// [`Errno::BadF`] if `fh` is not open to read.
    fn read(
        &self,
        ino: u64,
        fh: u64,
        offset: u64,
        size: u32,
    ) -> impl Future<Output = Result<Vec<u8>, Errno>> + Send;

    /// Writes `data` at `offset` (at the end for a handle opened to append), and gives the
    /// number of bytes written: all of them.
    ///
    /// # Errors
    ///
    /// [`Errno::BadF`] if `fh` is not open to write, [`Errno::NoSpc`].
    fn write(
        &self,
        ino: u64,
        fh: u64,
        offset: u64,
        data: &[u8],
    ) -> impl Future<Output = Result<u32, Errno>> + Send;

    /// A close of a descriptor of the handle: records the attributes that writes changed.
    ///
    /// # Errors
    ///
    /// [`Errno::BadF`].
    fn flush(&self, ino: u64, fh: u64) -> impl Future<Output = Result<(), Errno>> + Send;

    /// Closes the handle.
    ///
    /// # Errors
    ///
    /// [`Errno::BadF`].
    fn release(&self, ino: u64, fh: u64) -> impl Future<Output = Result<(), Errno>> + Send;

    /// Makes the file's content durable, and with it every change the core recorded so far.
    ///
    /// # Errors
    ///
    /// [`Errno::Io`] if the disk or the store fails.
    fn fsync(
        &self,
        ino: u64,
        fh: u64,
        datasync: bool,
    ) -> impl Future<Output = Result<(), Errno>> + Send;

    /// Opens the directory `ino`: its listing is taken now, and served from the handle.
    ///
    /// # Errors
    ///
    /// [`Errno::NotDir`].
    fn opendir(&self, ino: u64) -> impl Future<Output = Result<u64, Errno>> + Send;

    /// The entries of the open directory from `offset` (0 for the start, which takes the
    /// listing again), given to `add` one at a time until it returns `false`: that entry
    /// was not taken, and is the next one. `.` and `..` are not listed: a backend that shows
    /// them adds them. With `plus`, each entry carries its attributes, and each one taken
    /// counts a lookup.
    ///
    /// # Errors
    ///
    /// [`Errno::BadF`].
    fn readdir(
        &self,
        ino: u64,
        fh: u64,
        offset: u64,
        plus: bool,
        add: &mut (dyn FnMut(DirEntry<'_>) -> bool + Send),
    ) -> impl Future<Output = Result<(), Errno>> + Send;

    /// Closes the open directory.
    ///
    /// # Errors
    ///
    /// [`Errno::BadF`].
    fn releasedir(&self, ino: u64, fh: u64) -> impl Future<Output = Result<(), Errno>> + Send;

    /// Makes the directory's entries durable, and with them every change the core recorded
    /// so far.
    ///
    /// # Errors
    ///
    /// [`Errno::Io`] if the disk or the store fails.
    fn fsyncdir(
        &self,
        ino: u64,
        fh: u64,
        datasync: bool,
    ) -> impl Future<Output = Result<(), Errno>> + Send;

    /// Makes a file `name` in `parent` with the permission bits of `mode`, and opens it. A
    /// name taken by a file is opened (and cut, with `truncate`) unless `exclusive`.
    ///
    /// # Errors
    ///
    /// [`Errno::Exist`] with `exclusive`, or for a link; [`Errno::IsDir`].
    fn create(
        &self,
        parent: u64,
        name: &[u8],
        mode: u32,
        flags: OpenFlags,
    ) -> impl Future<Output = Result<(Entry, Opened), Errno>> + Send;

    /// The totals of the file system.
    ///
    /// # Errors
    ///
    /// [`Errno::Stale`].
    fn statfs(&self, ino: u64) -> impl Future<Output = Result<StatFs, Errno>> + Send;
}
