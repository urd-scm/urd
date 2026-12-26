//! Replies: owned objects that answer one request, once, from any thread or task.
//!
//! Each operation of [`Filesystem`](crate::Filesystem) gets a reply of the type its answer
//! takes ([`ReplyEntry`] for a lookup, [`ReplyData`] for a read, ...). A reply holds the
//! descriptor its request was read from (the kernel takes a reply only there) and the
//! request's `unique`, and is `Send + 'static`: a handler answers inline, which is the fast
//! path, or keeps the reply and answers later from another thread or an async task.
//!
//! Answering consumes the reply, so a request is answered at most once. A reply dropped
//! unanswered answers `EIO` and logs a warning, so a request is never left waiting; a
//! handler that panics answers `EIO` the same way. A reply the kernel no longer waits for
//! (its caller was interrupted, or the connection ended) is dropped without an error.
//!
//! # References to nodes
//!
//! The answers that hand the kernel a node ([`ReplyEntry::entry`], [`ReplyCreate`]'s, and
//! [`ReplyDirectoryPlus::ok`] for each entry) give it a lookup reference, which it gives
//! back with FORGET. They say whether the kernel took them: a [`Delivery`]. A filesystem
//! that counts references counts one only for [`Delivery::Delivered`]; the kernel sends no
//! FORGET for an answer it didn't take.

use std::ffi::OsStr;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::sync::Arc;
use std::time::Duration;

use rustix::io::Errno as Raw;

use crate::Errno;
use crate::abi::{self, fopen};
use crate::device;
use crate::passthrough::BackingId;
use crate::request::Timestamp;

/// Whether the kernel took an answer that hands it references to nodes: see
/// [References to nodes](self#references-to-nodes).
#[must_use = "a lost answer handed the kernel no reference: the filesystem must not count one"]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// The kernel took the answer, and with it a lookup reference to each node it hands
    /// over, which it gives back with FORGET in time.
    Delivered,
    /// The kernel took no answer: it no longer waited for it (the request was interrupted
    /// and ended, or queued again by [`Connection::resend`](crate::Connection::resend)),
    /// it refused it, or the connection is gone. It holds no reference from this answer,
    /// will send no FORGET for it, and holds no open file from it (no RELEASE either): the
    /// filesystem must not count them.
    Lost,
}

impl Delivery {
    /// Whether the kernel took the answer.
    pub fn is_delivered(self) -> bool {
        self == Delivery::Delivered
    }

    fn of(taken: bool) -> Delivery {
        if taken {
            Delivery::Delivered
        } else {
            Delivery::Lost
        }
    }
}

/// The attributes of a node, as `stat(2)` shows them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attr {
    /// The inode number `stat(2)` shows; usually the node id.
    pub ino: u64,
    /// The size in bytes.
    pub size: u64,
    /// The 512-byte blocks allocated.
    pub blocks: u64,
    /// The last access.
    pub atime: Timestamp,
    /// The last change of the contents.
    pub mtime: Timestamp,
    /// The last change of the attributes.
    pub ctime: Timestamp,
    /// The type and permission bits (`S_IFREG | 0o644`, ...).
    pub mode: u32,
    /// The number of names.
    pub nlink: u32,
    /// The owner.
    pub uid: u32,
    /// The group.
    pub gid: u32,
    /// The device number, for a device.
    pub rdev: u32,
    /// The preferred size of an I/O.
    pub blksize: u32,
    /// `FUSE_ATTR_SUBMOUNT`, `FUSE_ATTR_DAX` (from 7.32; 0 before).
    pub flags: u32,
}

impl Attr {
    fn to_abi(self) -> abi::Attr {
        abi::Attr {
            ino: self.ino,
            size: self.size,
            blocks: self.blocks,
            atime: self.atime.secs.cast_unsigned(),
            mtime: self.mtime.secs.cast_unsigned(),
            ctime: self.ctime.secs.cast_unsigned(),
            atimensec: self.atime.nanos,
            mtimensec: self.mtime.nanos,
            ctimensec: self.ctime.nanos,
            mode: self.mode,
            nlink: self.nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: self.rdev,
            blksize: self.blksize,
            flags: self.flags,
        }
    }
}

/// A name's node, as a lookup (or a creation) answers it.
///
/// Answering an entry with a node id other than 0 gives the kernel one reference to the
/// node, which it gives back with FORGET: the filesystem keeps the node at least until
/// then.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    /// The node id, which every later request on the node names; never 0 (which means no
    /// node) nor reused while the kernel holds a reference, unless `generation` differs.
    pub ino: u64,
    /// The generation of the node id, for ids that are reused.
    pub generation: u64,
    /// The attributes.
    pub attr: Attr,
    /// How long the kernel may keep the name without asking again.
    pub entry_ttl: Duration,
    /// How long the kernel may keep the attributes without asking again.
    pub attr_ttl: Duration,
}

impl Entry {
    fn encode(&self) -> abi::EntryOut {
        abi::EntryOut {
            nodeid: self.ino,
            generation: self.generation,
            entry_valid: self.entry_ttl.as_secs(),
            attr_valid: self.attr_ttl.as_secs(),
            entry_valid_nsec: self.entry_ttl.subsec_nanos(),
            attr_valid_nsec: self.attr_ttl.subsec_nanos(),
            attr: self.attr.to_abi(),
        }
    }
}

/// The statistics of the filesystem, as `statfs(2)` shows them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Statfs {
    /// The blocks in all, in units of `frsize`.
    pub blocks: u64,
    /// The free blocks.
    pub bfree: u64,
    /// The free blocks an unprivileged user may take.
    pub bavail: u64,
    /// The inodes in all.
    pub files: u64,
    /// The free inodes.
    pub ffree: u64,
    /// The preferred size of an I/O.
    pub bsize: u32,
    /// The longest name.
    pub namelen: u32,
    /// The size of a block.
    pub frsize: u32,
}

/// The type of a node in a listing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileType {
    /// A named pipe.
    Fifo,
    /// A character device.
    CharDevice,
    /// A directory.
    Directory,
    /// A block device.
    BlockDevice,
    /// A regular file.
    RegularFile,
    /// A symbolic link.
    Symlink,
    /// A socket.
    Socket,
}

impl FileType {
    /// The type of a node with the mode `mode`, if its type bits name one.
    pub const fn from_mode(mode: u32) -> Option<FileType> {
        Some(match mode & 0o170_000 {
            0o010_000 => FileType::Fifo,
            0o020_000 => FileType::CharDevice,
            0o040_000 => FileType::Directory,
            0o060_000 => FileType::BlockDevice,
            0o100_000 => FileType::RegularFile,
            0o120_000 => FileType::Symlink,
            0o140_000 => FileType::Socket,
            _ => return None,
        })
    }

    /// The `DT_*` number of the type, which a listing carries.
    pub const fn dtype(self) -> u32 {
        match self {
            FileType::Fifo => 1,
            FileType::CharDevice => 2,
            FileType::Directory => 4,
            FileType::BlockDevice => 6,
            FileType::RegularFile => 8,
            FileType::Symlink => 10,
            FileType::Socket => 12,
        }
    }
}

/// The answer to one request, owned: the descriptor to write it on and the request's
/// `unique`. Answered at most once; answered `EIO` if dropped unanswered.
struct Reply {
    fd: Option<Arc<OwnedFd>>,
    unique: u64,
    opcode: u32,
}

impl Reply {
    /// Writes the answer; whether the kernel took it.
    fn send(mut self, error: i32, parts: &[&[u8]]) -> bool {
        self.fd
            .take()
            .is_some_and(|fd| send(&fd, self.unique, self.opcode, error, parts))
    }

    fn ok(self) {
        self.send(0, &[]);
    }

    fn error(self, e: Errno) {
        self.send(-e.raw(), &[]);
    }
}

/// Writes a reply, and logs what goes wrong: there is no one else to tell. Whether the
/// kernel took it: it takes a reply whole or not at all.
fn send(fd: &OwnedFd, unique: u64, opcode: u32, error: i32, parts: &[&[u8]]) -> bool {
    match device::write_message(fd.as_fd(), unique, error, parts) {
        Ok(()) => true,
        // The kernel no longer waits for the request: its caller was interrupted, or the
        // connection ended.
        Err(e) if matches!(e.raw_os_error(), Some(code) if code == Raw::NOENT.raw_os_error() || code == Raw::NODEV.raw_os_error()) => {
            false
        }
        Err(e) => {
            tracing::warn!(unique, opcode, error, "a reply was not taken: {e}");
            false
        }
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        if let Some(fd) = self.fd.take() {
            tracing::warn!(
                unique = self.unique,
                opcode = self.opcode,
                "a request was left unanswered: answering EIO"
            );
            send(&fd, self.unique, self.opcode, -Errno::EIO.raw(), &[]);
        }
    }
}

/// A constructor for the replies of the session, which only it makes.
pub(crate) struct Maker {
    pub(crate) fd: Arc<OwnedFd>,
    pub(crate) unique: u64,
    pub(crate) opcode: u32,
}

impl Maker {
    fn reply(&self) -> Reply {
        Reply {
            fd: Some(self.fd.clone()),
            unique: self.unique,
            opcode: self.opcode,
        }
    }

    /// Answers the request at once.
    pub(crate) fn answer(&self, error: Errno) {
        self.reply().error(error);
    }

    /// Answers the request at once with success and no body.
    pub(crate) fn answer_ok(&self) {
        self.reply().ok();
    }

    pub(crate) fn empty(&self) -> ReplyEmpty {
        ReplyEmpty {
            reply: self.reply(),
        }
    }

    pub(crate) fn entry(&self) -> ReplyEntry {
        ReplyEntry {
            reply: self.reply(),
        }
    }

    pub(crate) fn attr(&self) -> ReplyAttr {
        ReplyAttr {
            reply: self.reply(),
        }
    }

    pub(crate) fn data(&self, max: Option<u32>) -> ReplyData {
        ReplyData {
            reply: self.reply(),
            max,
        }
    }

    pub(crate) fn open(&self, passthrough: bool) -> ReplyOpen {
        ReplyOpen {
            reply: self.reply(),
            passthrough,
        }
    }

    pub(crate) fn create(&self, passthrough: bool) -> ReplyCreate {
        ReplyCreate {
            reply: self.reply(),
            passthrough,
        }
    }

    pub(crate) fn write(&self) -> ReplyWrite {
        ReplyWrite {
            reply: self.reply(),
        }
    }

    pub(crate) fn statfs(&self) -> ReplyStatfs {
        ReplyStatfs {
            reply: self.reply(),
        }
    }

    pub(crate) fn xattr(&self, size: u32) -> ReplyXattr {
        ReplyXattr {
            reply: self.reply(),
            size,
        }
    }

    pub(crate) fn lseek(&self) -> ReplyLseek {
        ReplyLseek {
            reply: self.reply(),
        }
    }

    pub(crate) fn copy(&self, wide: bool) -> ReplyCopy {
        ReplyCopy {
            reply: self.reply(),
            wide,
        }
    }

    pub(crate) fn directory(&self, size: u32) -> ReplyDirectory {
        let max = usize::try_from(size).unwrap_or(usize::MAX);
        ReplyDirectory {
            reply: self.reply(),
            buf: Vec::with_capacity(max.min(1 << 20)),
            max,
        }
    }

    pub(crate) fn directory_plus(&self, size: u32) -> ReplyDirectoryPlus {
        let max = usize::try_from(size).unwrap_or(usize::MAX);
        ReplyDirectoryPlus {
            reply: self.reply(),
            buf: Vec::with_capacity(max.min(1 << 20)),
            max,
        }
    }
}

macro_rules! common {
    ($($t:ident),*) => {$(
        impl $t {
            /// Answers the error `e`.
            pub fn error(self, e: Errno) {
                self.reply.error(e);
            }

            /// The `unique` of the request this answers, which an interrupt names.
            pub fn unique(&self) -> u64 {
                self.reply.unique
            }
        }
    )*};
}

common!(
    ReplyEmpty,
    ReplyEntry,
    ReplyAttr,
    ReplyData,
    ReplyOpen,
    ReplyCreate,
    ReplyWrite,
    ReplyStatfs,
    ReplyXattr,
    ReplyLseek,
    ReplyCopy,
    ReplyDirectory,
    ReplyDirectoryPlus
);

/// The answer of an operation that answers only success or an error.
pub struct ReplyEmpty {
    reply: Reply,
}

impl ReplyEmpty {
    /// Answers success.
    pub fn ok(self) {
        self.reply.ok();
    }
}

/// The answer of a lookup or a creation: a node, or no node.
pub struct ReplyEntry {
    reply: Reply,
}

impl ReplyEntry {
    /// Answers the node `entry`, which hands the kernel a lookup reference to it if it
    /// takes the answer: see [`Delivery`]. A node id of 0 is a negative entry, as
    /// [`negative`](ReplyEntry::negative) answers, and hands over nothing.
    pub fn entry(self, entry: &Entry) -> Delivery {
        Delivery::of(self.reply.send(0, &[&entry.encode().to_bytes()]))
    }

    /// Answers that the name has no node, which the kernel may remember for `ttl` (an
    /// `ENOENT` it would not remember).
    pub fn negative(self, ttl: Duration) {
        let none = abi::EntryOut {
            entry_valid: ttl.as_secs(),
            attr_valid: ttl.as_secs(),
            entry_valid_nsec: ttl.subsec_nanos(),
            attr_valid_nsec: ttl.subsec_nanos(),
            ..abi::EntryOut::default()
        };
        self.reply.send(0, &[&none.to_bytes()]);
    }
}

/// The answer of GETATTR and SETATTR: attributes.
pub struct ReplyAttr {
    reply: Reply,
}

impl ReplyAttr {
    /// Answers the attributes `attr`, which the kernel may keep for `ttl`.
    pub fn attr(self, attr: &Attr, ttl: Duration) {
        let out = abi::AttrOut {
            attr_valid: ttl.as_secs(),
            attr_valid_nsec: ttl.subsec_nanos(),
            dummy: 0,
            attr: attr.to_abi(),
        };
        self.reply.send(0, &[&out.to_bytes()]);
    }
}

/// The answer of READ and READLINK: bytes.
pub struct ReplyData {
    reply: Reply,
    max: Option<u32>,
}

impl ReplyData {
    /// Answers `data`: for a read, at most the size asked for (fewer at the end of the
    /// file); more answers `EIO`, as the kernel would refuse it.
    pub fn data(self, data: &[u8]) {
        self.data_parts(&[data]);
    }

    /// Answers the bytes of `parts`, one after the other, without joining them first.
    /// At most three parts.
    pub fn data_parts(self, parts: &[&[u8]]) {
        let len: usize = parts.iter().map(|p| p.len()).sum();
        if let Some(max) = self.max
            && len > usize::try_from(max).unwrap_or(usize::MAX)
        {
            tracing::warn!(
                unique = self.reply.unique,
                len,
                max,
                "a read answered more bytes than asked: answering EIO"
            );
            return self.reply.error(Errno::EIO);
        }
        self.reply.send(0, parts);
    }
}

/// The flags a passthrough open may carry beside `FOPEN_PASSTHROUGH`: the kernel refuses
/// the open with any other.
const PASSTHROUGH_FLAGS: u32 = fopen::DIRECT_IO | fopen::PARALLEL_DIRECT_WRITES | fopen::NOFLUSH;

/// The `fuse_open_out` of an open: plain, or passed through to `backing` if the connection
/// agreed on passthrough.
fn open_out(fh: u64, flags: u32, backing: Option<&BackingId>, passthrough: bool) -> abi::OpenOut {
    match backing {
        Some(id) if passthrough => abi::OpenOut {
            fh,
            open_flags: flags & PASSTHROUGH_FLAGS | fopen::PASSTHROUGH,
            backing_id: id.raw().cast_signed(),
        },
        _ => abi::OpenOut {
            fh,
            open_flags: flags,
            backing_id: 0,
        },
    }
}

/// The answer of OPEN and OPENDIR: an open file.
pub struct ReplyOpen {
    reply: Reply,
    passthrough: bool,
}

impl ReplyOpen {
    /// Answers the open file `fh`, which later requests on it name, with the flags
    /// `flags` ([`fopen`]).
    pub fn opened(self, fh: u64, flags: u32) {
        let out = open_out(fh, flags, None, false);
        self.reply.send(0, &[&out.to_bytes()]);
    }

    /// Answers the open file `fh` with its reads and writes passed through to the backing
    /// file `backing`, served by the kernel without a request. Of `flags`, only
    /// `DIRECT_IO`, `PARALLEL_DIRECT_WRITES` and `NOFLUSH` are kept: the kernel refuses
    /// any other with passthrough. If the connection did not agree on passthrough, this is
    /// [`opened`](ReplyOpen::opened) with `flags`.
    pub fn passthrough(self, fh: u64, flags: u32, backing: &BackingId) {
        let out = open_out(fh, flags, Some(backing), self.passthrough);
        self.reply.send(0, &[&out.to_bytes()]);
    }
}

/// The answer of CREATE: the new node and its open file.
pub struct ReplyCreate {
    reply: Reply,
    passthrough: bool,
}

impl ReplyCreate {
    /// Answers the new node `entry` and its open file `fh` with the flags `flags`, which
    /// hands the kernel a lookup reference to the node and the open file if it takes the
    /// answer: see [`Delivery`].
    pub fn created(self, entry: &Entry, fh: u64, flags: u32) -> Delivery {
        self.send(entry, &open_out(fh, flags, None, false))
    }

    /// Answers the new node `entry` and its open file `fh`, passed through to `backing`:
    /// see [`ReplyOpen::passthrough`], and [`created`](ReplyCreate::created) for the
    /// [`Delivery`].
    pub fn created_passthrough(
        self,
        entry: &Entry,
        fh: u64,
        flags: u32,
        backing: &BackingId,
    ) -> Delivery {
        let open = open_out(fh, flags, Some(backing), self.passthrough);
        self.send(entry, &open)
    }

    fn send(self, entry: &Entry, open: &abi::OpenOut) -> Delivery {
        Delivery::of(
            self.reply
                .send(0, &[&entry.encode().to_bytes(), &open.to_bytes()]),
        )
    }
}

/// The answer of WRITE: the bytes written.
pub struct ReplyWrite {
    reply: Reply,
}

impl ReplyWrite {
    /// Answers that `size` bytes were written.
    pub fn written(self, size: u32) {
        let out = abi::WriteOut { size, padding: 0 };
        self.reply.send(0, &[&out.to_bytes()]);
    }
}

/// The answer of STATFS.
pub struct ReplyStatfs {
    reply: Reply,
}

impl ReplyStatfs {
    /// Answers the statistics `st`.
    pub fn statfs(self, st: &Statfs) {
        let out = abi::StatfsOut {
            st: abi::Kstatfs {
                blocks: st.blocks,
                bfree: st.bfree,
                bavail: st.bavail,
                files: st.files,
                ffree: st.ffree,
                bsize: st.bsize,
                namelen: st.namelen,
                frsize: st.frsize,
                padding: 0,
                spare: [0; 6],
            },
        };
        self.reply.send(0, &[&out.to_bytes()]);
    }
}

/// The answer of GETXATTR and LISTXATTR, which ask for the size of the value or the list
/// (with a size of 0) or for the value itself.
pub struct ReplyXattr {
    reply: Reply,
    size: u32,
}

impl ReplyXattr {
    /// Answers with `value` (for LISTXATTR, the names each followed by a NUL) as the
    /// request asks: its size if asked for the size, the value if it fits in the room the
    /// caller has, and `ERANGE` if not.
    pub fn value(self, value: &[u8]) {
        if self.size == 0 {
            match u32::try_from(value.len()) {
                Ok(size) => {
                    let out = abi::GetxattrOut { size, padding: 0 };
                    self.reply.send(0, &[&out.to_bytes()]);
                }
                Err(_) => self.reply.error(Errno::E2BIG),
            }
        } else if value.len() > usize::try_from(self.size).unwrap_or(usize::MAX) {
            self.reply.error(Errno::ERANGE);
        } else {
            self.reply.send(0, &[value]);
        }
    }
}

/// The answer of LSEEK: an offset.
pub struct ReplyLseek {
    reply: Reply,
}

impl ReplyLseek {
    /// Answers the offset `offset`.
    pub fn offset(self, offset: u64) {
        let out = abi::LseekOut { offset };
        self.reply.send(0, &[&out.to_bytes()]);
    }
}

/// The answer of `COPY_FILE_RANGE`: the bytes copied.
pub struct ReplyCopy {
    reply: Reply,
    wide: bool,
}

impl ReplyCopy {
    /// Answers that `copied` bytes were copied. The older request counts in 32 bits, and
    /// the kernel asks it for no more: a count beyond answers `EIO`.
    pub fn copied(self, copied: u64) {
        if self.wide {
            let out = abi::CopyFileRangeOut {
                bytes_copied: copied,
            };
            self.reply.send(0, &[&out.to_bytes()]);
            return;
        }
        match u32::try_from(copied) {
            Ok(size) => {
                let out = abi::WriteOut { size, padding: 0 };
                self.reply.send(0, &[&out.to_bytes()]);
            }
            Err(_) => self.reply.error(Errno::EIO),
        }
    }
}

/// The answer of READDIR: entries packed up to the size the kernel asked for.
///
/// Each entry carries the `offset` of the next one: the kernel sends it back to read on
/// after it, so it is stable for an open directory, never 0, and the entries after it
/// are those not yet given. A name is never empty and holds no `/` or NUL: the kernel
/// refuses the whole listing otherwise.
pub struct ReplyDirectory {
    reply: Reply,
    buf: Vec<u8>,
    max: usize,
}

impl ReplyDirectory {
    /// Adds an entry if it fits; `false` if it doesn't, after which the listing is full.
    pub fn push(&mut self, ino: u64, offset: u64, kind: FileType, name: &OsStr) -> bool {
        let name = name.as_bytes();
        let size = abi::dirent_size(name.len());
        let Ok(namelen) = u32::try_from(name.len()) else {
            return false;
        };
        if self.buf.len().saturating_add(size) > self.max {
            return false;
        }
        let start = self.buf.len();
        let dirent = abi::Dirent {
            ino,
            off: offset,
            namelen,
            typ: kind.dtype(),
        };
        self.buf.extend_from_slice(&dirent.to_bytes());
        self.buf.extend_from_slice(name);
        self.buf.resize(start + size, 0);
        true
    }

    /// Answers the entries added: none means the end of the directory.
    pub fn ok(self) {
        self.reply.send(0, &[&self.buf]);
    }
}

/// The answer of READDIRPLUS: entries with their nodes' attributes, packed up to the size
/// the kernel asked for.
///
/// As for [`ReplyDirectory`], each carries the offset of the next one. Each entry with a
/// node id other than 0 is a lookup too: the kernel takes a reference to the node, which
/// it gives back with FORGET, except for `.` and `..`, which the kernel doesn't look up.
pub struct ReplyDirectoryPlus {
    reply: Reply,
    buf: Vec<u8>,
    max: usize,
}

impl ReplyDirectoryPlus {
    /// Adds an entry if it fits; `false` if it doesn't, after which the listing is full.
    /// Its type is that of `entry.attr.mode`.
    pub fn push(&mut self, entry: &Entry, offset: u64, name: &OsStr) -> bool {
        let name = name.as_bytes();
        let size = abi::direntplus_size(name.len());
        let Ok(namelen) = u32::try_from(name.len()) else {
            return false;
        };
        if self.buf.len().saturating_add(size) > self.max {
            return false;
        }
        let start = self.buf.len();
        let plus = abi::Direntplus {
            entry_out: entry.encode(),
            dirent: abi::Dirent {
                ino: entry.attr.ino,
                off: offset,
                namelen,
                typ: (entry.attr.mode >> 12) & 0o17,
            },
        };
        self.buf.extend_from_slice(&plus.to_bytes());
        self.buf.extend_from_slice(name);
        self.buf.resize(start + size, 0);
        true
    }

    /// Answers the entries added: none means the end of the directory. If the kernel takes
    /// the answer ([`Delivery::Delivered`]), it took a lookup reference to the node of each
    /// entry added with a node id other than 0, except `.` and `..`; if it doesn't
    /// ([`Delivery::Lost`]), it took none.
    pub fn ok(self) -> Delivery {
        Delivery::of(self.reply.send(0, &[&self.buf]))
    }
}
