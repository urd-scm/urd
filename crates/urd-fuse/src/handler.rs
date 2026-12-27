//! The filesystem: one method per operation, on node ids.

use std::ffi::OsStr;

use crate::Errno;
use crate::connection::Connection;
use crate::reply::{
    ReplyAttr, ReplyCopy, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty,
    ReplyEntry, ReplyLseek, ReplyOpen, ReplyStatfs, ReplyWrite, ReplyXattr,
};
use crate::request::{
    CopyFileRange, Create, Extensions, Fallocate, Flush, Forgets, Fsync, Lseek, Mkdir, Mknod, Open,
    Read, Release, Rename, SetAttr, Setxattr, Write,
};

/// Who makes a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Context<'a> {
    /// The request's `unique`, which an interrupt names and its reply carries.
    pub unique: u64,
    /// The caller's user id (or [`INVALID_UIDGID`](crate::abi::INVALID_UIDGID) in an
    /// idmapped mount that has none for it).
    pub uid: u32,
    /// The caller's group id.
    pub gid: u32,
    /// The caller's process id (its thread group).
    pub pid: u32,
    /// The request's extensions: see [`Extensions`].
    pub extensions: Extensions<'a>,
}

/// A filesystem served over FUSE: the operations of a read-write filesystem, each on node
/// ids (the root is [`ROOT_ID`](crate::abi::ROOT_ID)), each answered through its reply.
///
/// Every operation has a default that answers `ENOSYS` (LINK: `EPERM`), after which the
/// kernel stops sending some of them (FLUSH, ACCESS, OPEN, OPENDIR, FSYNC, the extended
/// attributes, ...) and does without. An operation answers inline, which is the fast path,
/// or keeps its reply, which is `Send + 'static`, and answers later from any thread or
/// task. Names and data borrow the request's buffer for the length of the call.
///
/// The session calls the methods from several threads at once, so the filesystem is
/// `Sync`. A notification about a node is best sent from outside the handling of a request
/// on that node: the kernel may hold the node's lock while it waits for the answer.
#[allow(unused_variables, reason = "the defaults ignore their arguments")]
pub trait Filesystem: Send + Sync + 'static {
    /// Called once, before any request is served, with the connection that sends
    /// notifications and registers backing files.
    fn init(&self, connection: &Connection) {}

    /// The kernel ends the connection (only block-device mounts and virtio-fs send it; a
    /// plain mount ends when it is unmounted, which ends the session).
    fn destroy(&self) {}

    /// Whether the request of `ctx` is served: one refused is answered `EACCES` before its
    /// method is called. `FORGET`, `BATCH_FORGET`, `INTERRUPT`, `RELEASE` and `RELEASEDIR` are always
    /// served: they give back what the kernel holds. All are served by default; a mount
    /// every user may enter (`allow_other`) narrows it to the users it serves.
    fn admits(&self, ctx: &Context<'_>) -> bool {
        true
    }

    /// Looks `name` up in the directory `parent`. An entry answered gives the kernel a
    /// reference to the node, which FORGET gives back.
    fn lookup(&self, ctx: &Context<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        reply.error(Errno::ENOSYS);
    }

    /// The kernel drops `nlookup` references to `ino`: once none are left, the node id may
    /// be forgotten. Takes no reply.
    fn forget(&self, ctx: &Context<'_>, ino: u64, nlookup: u64) {}

    /// [`forget`](Filesystem::forget) for several nodes; by default, one call each.
    fn batch_forget(&self, ctx: &Context<'_>, nodes: Forgets<'_>) {
        for (ino, nlookup) in nodes {
            self.forget(ctx, ino, nlookup);
        }
    }

    /// The attributes of `ino`, called through the open file `fh` if any.
    fn getattr(&self, ctx: &Context<'_>, ino: u64, fh: Option<u64>, reply: ReplyAttr) {
        reply.error(Errno::ENOSYS);
    }

    /// Changes the attributes of `ino` (mode, owner, size, times) and answers them all.
    fn setattr(&self, ctx: &Context<'_>, ino: u64, set: &SetAttr, reply: ReplyAttr) {
        reply.error(Errno::ENOSYS);
    }

    /// The target of the symbolic link `ino`.
    fn readlink(&self, ctx: &Context<'_>, ino: u64, reply: ReplyData) {
        reply.error(Errno::ENOSYS);
    }

    /// Makes the symbolic link `name` to `target` in `parent`.
    fn symlink(
        &self,
        ctx: &Context<'_>,
        parent: u64,
        name: &OsStr,
        target: &OsStr,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::ENOSYS);
    }

    /// Makes a node of any type in `parent` (a regular file when CREATE is not served).
    fn mknod(&self, ctx: &Context<'_>, parent: u64, args: &Mknod<'_>, reply: ReplyEntry) {
        reply.error(Errno::ENOSYS);
    }

    /// Makes a directory in `parent`.
    fn mkdir(&self, ctx: &Context<'_>, parent: u64, args: &Mkdir<'_>, reply: ReplyEntry) {
        reply.error(Errno::ENOSYS);
    }

    /// Removes `name`, not a directory, from `parent`.
    fn unlink(&self, ctx: &Context<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    /// Removes the empty directory `name` from `parent`.
    fn rmdir(&self, ctx: &Context<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    /// Renames `args.name` of `parent` to `args.newname` of `args.newparent`, with
    /// `renameat2(2)`'s flags.
    fn rename(&self, ctx: &Context<'_>, parent: u64, args: &Rename<'_>, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    /// Gives `ino` the new name `newname` in `newparent`. `EPERM` by default, as for a
    /// filesystem without hard links.
    fn link(
        &self,
        ctx: &Context<'_>,
        ino: u64,
        newparent: u64,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::EPERM);
    }

    /// Opens the file `ino`. With passthrough agreed, the answer may name a backing file
    /// whose reads and writes the kernel then serves itself.
    fn open(&self, ctx: &Context<'_>, ino: u64, args: &Open, reply: ReplyOpen) {
        reply.error(Errno::ENOSYS);
    }

    /// Reads the open file `args.fh`.
    fn read(&self, ctx: &Context<'_>, ino: u64, args: &Read, reply: ReplyData) {
        reply.error(Errno::ENOSYS);
    }

    /// Writes to the open file `args.fh`.
    fn write(&self, ctx: &Context<'_>, ino: u64, args: &Write<'_>, reply: ReplyWrite) {
        reply.error(Errno::ENOSYS);
    }

    /// A close of the open file `args.fh` (each `close(2)` of each descriptor).
    fn flush(&self, ctx: &Context<'_>, ino: u64, args: &Flush, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    /// The last close of the open file `args.fh`: its handle may be freed.
    fn release(&self, ctx: &Context<'_>, ino: u64, args: &Release, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    /// Syncs the open file `args.fh` to stable storage.
    fn fsync(&self, ctx: &Context<'_>, ino: u64, args: &Fsync, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    /// Opens the directory `ino`.
    fn opendir(&self, ctx: &Context<'_>, ino: u64, args: &Open, reply: ReplyOpen) {
        reply.error(Errno::ENOSYS);
    }

    /// Lists the open directory `args.fh` from `args.offset`.
    fn readdir(&self, ctx: &Context<'_>, ino: u64, args: &Read, reply: ReplyDirectory) {
        reply.error(Errno::ENOSYS);
    }

    /// Lists the open directory `args.fh` from `args.offset`, with each entry's node (with
    /// `DO_READDIRPLUS` or `READDIRPLUS_AUTO` agreed).
    fn readdirplus(&self, ctx: &Context<'_>, ino: u64, args: &Read, reply: ReplyDirectoryPlus) {
        reply.error(Errno::ENOSYS);
    }

    /// The last close of the open directory `args.fh`.
    fn releasedir(&self, ctx: &Context<'_>, ino: u64, args: &Release, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    /// Syncs the open directory `args.fh`.
    fn fsyncdir(&self, ctx: &Context<'_>, ino: u64, args: &Fsync, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    /// The filesystem's statistics.
    fn statfs(&self, ctx: &Context<'_>, ino: u64, reply: ReplyStatfs) {
        reply.error(Errno::ENOSYS);
    }

    /// Sets an extended attribute of `ino`.
    fn setxattr(&self, ctx: &Context<'_>, ino: u64, args: &Setxattr<'_>, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    /// Gets the extended attribute `name` of `ino`: its size if `size` is 0, else its value
    /// if it fits (see [`ReplyXattr::value`]).
    fn getxattr(&self, ctx: &Context<'_>, ino: u64, name: &OsStr, size: u32, reply: ReplyXattr) {
        reply.error(Errno::ENOSYS);
    }

    /// Lists the extended attributes of `ino`, as [`getxattr`](Filesystem::getxattr)
    /// answers a value.
    fn listxattr(&self, ctx: &Context<'_>, ino: u64, size: u32, reply: ReplyXattr) {
        reply.error(Errno::ENOSYS);
    }

    /// Removes the extended attribute `name` of `ino`.
    fn removexattr(&self, ctx: &Context<'_>, ino: u64, name: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    /// Checks the caller's access to `ino` (`access(2)`'s mask). Not sent with the mount
    /// option `default_permissions`, with which the kernel checks itself.
    fn access(&self, ctx: &Context<'_>, ino: u64, mask: u32, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    /// Makes and opens a file in `parent`. Without it, the kernel makes the file with
    /// MKNOD and opens it with OPEN.
    fn create(&self, ctx: &Context<'_>, parent: u64, args: &Create<'_>, reply: ReplyCreate) {
        reply.error(Errno::ENOSYS);
    }

    /// The caller of the request `unique` gave up waiting: the filesystem may answer it
    /// `EINTR` (or answer it as usual). Takes no reply.
    fn interrupt(&self, ctx: &Context<'_>, unique: u64) {}

    /// Allocates or frees space in the open file `args.fh`.
    fn fallocate(&self, ctx: &Context<'_>, ino: u64, args: &Fallocate, reply: ReplyEmpty) {
        reply.error(Errno::ENOSYS);
    }

    /// Finds data or a hole in the open file `args.fh`.
    fn lseek(&self, ctx: &Context<'_>, ino: u64, args: &Lseek, reply: ReplyLseek) {
        reply.error(Errno::ENOSYS);
    }

    /// Copies a range of the open file `args.fh_in` of `ino` into `args.fh_out` of
    /// `args.ino_out`.
    fn copy_file_range(&self, ctx: &Context<'_>, ino: u64, args: &CopyFileRange, reply: ReplyCopy) {
        reply.error(Errno::ENOSYS);
    }
}
