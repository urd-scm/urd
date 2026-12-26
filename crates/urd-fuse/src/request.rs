//! Requests as the kernel writes them, parsed from the read buffer: borrowed, and checked.
//!
//! [`parse`] takes the bytes of one read of the device and gives a [`Request`]: the header,
//! the operation with its arguments, and the extensions. Every length and offset is checked
//! against the bytes read, and nothing panics, whatever the bytes. Names and data borrow
//! from the buffer, so a handler that keeps them past its call copies them.
//!
//! What is checked: the header is whole and its `len` is the number of bytes read; the
//! extensions (`total_extlen`) fit; each fixed argument is whole; each name ends with a NUL
//! and is not empty; data sized by a field (a write, an extended attribute's value) is
//! there whole. Bytes after the arguments are ignored, as a newer kernel may send longer
//! structures. An opcode this crate doesn't know parses as [`Operation::Unknown`], which
//! the session answers `ENOSYS`.

use std::ffi::OsStr;
use std::fmt;
use std::os::unix::ffi::OsStrExt;

use crate::abi::{self, InHeader, Wire, fattr, flags, init_flags, opcode};
use crate::init::Negotiated;

/// One request: its header, its operation and its extensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request<'a> {
    /// The header, as read.
    pub header: InHeader,
    /// The operation and its arguments.
    pub op: Operation<'a>,
    /// The extensions after the arguments (`total_extlen` units of 8 bytes): a creation's
    /// security context and supplementary groups, when those were agreed at INIT. See
    /// [`Extensions`].
    pub extensions: Extensions<'a>,
}

/// The operation of a request, with its arguments. The node it applies to (the parent, for
/// the operations on names) is the header's `nodeid`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation<'a> {
    /// The start of the connection.
    Init(abi::InitIn),
    /// The end of the connection (sent only for block-device mounts and virtio-fs).
    Destroy,
    /// Look up a name in the node, a directory.
    Lookup {
        /// The name.
        name: &'a OsStr,
    },
    /// The kernel drops `nlookup` references to the node. Takes no reply.
    Forget {
        /// The references dropped.
        nlookup: u64,
    },
    /// [`Forget`](Operation::Forget) for several nodes. Takes no reply.
    BatchForget(Forgets<'a>),
    /// The node's attributes.
    Getattr {
        /// The open file the call came through, if any.
        fh: Option<u64>,
    },
    /// Change the node's attributes.
    Setattr(SetAttr),
    /// The target of the node, a symbolic link.
    Readlink,
    /// Make a symbolic link in the node.
    Symlink {
        /// The link's name.
        name: &'a OsStr,
        /// What it points to.
        target: &'a OsStr,
    },
    /// Make a node of any type in the node.
    Mknod(Mknod<'a>),
    /// Make a directory in the node.
    Mkdir(Mkdir<'a>),
    /// Remove a name, not a directory, from the node.
    Unlink {
        /// The name.
        name: &'a OsStr,
    },
    /// Remove a directory from the node.
    Rmdir {
        /// The name.
        name: &'a OsStr,
    },
    /// Rename a name of the node (`RENAME` and `RENAME2`).
    Rename(Rename<'a>),
    /// Make a new name in the node for another node.
    Link {
        /// The node that gets the new name.
        ino: u64,
        /// The new name.
        newname: &'a OsStr,
    },
    /// Open the node, a file.
    Open(Open),
    /// Read an open file.
    Read(Read),
    /// Write to an open file.
    Write(Write<'a>),
    /// The filesystem's statistics.
    Statfs,
    /// The last close of an open file.
    Release(Release),
    /// Sync an open file.
    Fsync(Fsync),
    /// Set an extended attribute.
    Setxattr(Setxattr<'a>),
    /// Get an extended attribute.
    Getxattr {
        /// The attribute's name.
        name: &'a OsStr,
        /// The room the caller has: 0 asks for the size of the value.
        size: u32,
    },
    /// List the extended attributes.
    Listxattr {
        /// The room the caller has: 0 asks for the size of the list.
        size: u32,
    },
    /// Remove an extended attribute.
    Removexattr {
        /// The attribute's name.
        name: &'a OsStr,
    },
    /// A close of an open file (each one, not only the last).
    Flush(Flush),
    /// Open the node, a directory.
    Opendir(Open),
    /// List an open directory.
    Readdir(Read),
    /// List an open directory with each entry's attributes.
    Readdirplus(Read),
    /// The last close of an open directory.
    Releasedir(Release),
    /// Sync an open directory.
    Fsyncdir(Fsync),
    /// Check the caller's access to the node.
    Access {
        /// The `access(2)` mask.
        mask: u32,
    },
    /// Make and open a file in the node.
    Create(Create<'a>),
    /// The caller gave up waiting for an earlier request. Takes no reply.
    Interrupt {
        /// The `unique` of the request interrupted.
        unique: u64,
    },
    /// Allocate or free space in an open file.
    Fallocate(Fallocate),
    /// Find data or a hole in an open file.
    Lseek(Lseek),
    /// Copy a range of one open file into another (`COPY_FILE_RANGE`, whose reply counts
    /// in 32 bits, and `COPY_FILE_RANGE_64`).
    CopyFileRange(CopyFileRange),
    /// The answer to a retrieve notification, which this crate never sends. Takes no reply.
    NotifyReply,
    /// An operation this crate knows but doesn't serve: locks, ioctls, polls, block maps,
    /// statx, temporary files, syncfs and DAX mappings. Answered `ENOSYS`, after which the
    /// kernel falls back where it can.
    Unsupported,
    /// An opcode this crate doesn't know. Answered `ENOSYS`.
    Unknown,
}

/// The nodes of a batch forget, read one by one from the buffer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Forgets<'a> {
    bytes: &'a [u8],
}

impl fmt::Debug for Forgets<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(*self).finish()
    }
}

#[allow(
    clippy::copy_iterator,
    reason = "a view of the request's buffer: a copy reads it again from where it was"
)]
impl Iterator for Forgets<'_> {
    /// A node, and the references the kernel drops to it.
    type Item = (u64, u64);

    fn next(&mut self) -> Option<(u64, u64)> {
        let one = abi::ForgetOne::read(self.bytes)?;
        self.bytes = self.bytes.get(abi::ForgetOne::SIZE..).unwrap_or_default();
        Some((one.nodeid, one.nlookup))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.bytes.len() / abi::ForgetOne::SIZE;
        (n, Some(n))
    }
}

impl ExactSizeIterator for Forgets<'_> {}

/// A time to set: a given one, or the time of the call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeOrNow {
    /// This time.
    Time(Timestamp),
    /// The time of the call, as the filesystem's clock says.
    Now,
}

/// A time as the kernel gives it: seconds since the epoch (negative before it) and
/// nanoseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp {
    /// Seconds since 1970-01-01 UTC.
    pub secs: i64,
    /// Nanoseconds, below 1,000,000,000.
    pub nanos: u32,
}

/// The attributes a SETATTR changes: each one given is to be set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SetAttr {
    /// The new permission bits (and the type bits, unchanged).
    pub mode: Option<u32>,
    /// The new owner.
    pub uid: Option<u32>,
    /// The new group.
    pub gid: Option<u32>,
    /// The new size: a truncation or an extension.
    pub size: Option<u64>,
    /// The new access time.
    pub atime: Option<TimeOrNow>,
    /// The new modification time.
    pub mtime: Option<TimeOrNow>,
    /// The new change time.
    pub ctime: Option<Timestamp>,
    /// The open file the call came through, if any.
    pub fh: Option<u64>,
    /// The lock owner of the call, if any.
    pub lock_owner: Option<u64>,
    /// Whether to drop the suid and sgid bits (with `HANDLE_KILLPRIV_V2`).
    pub kill_suidgid: bool,
}

/// The arguments of MKNOD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mknod<'a> {
    /// The new node's name.
    pub name: &'a OsStr,
    /// Its type and permission bits.
    pub mode: u32,
    /// Its device number, for a device.
    pub rdev: u32,
    /// The caller's umask (already applied to `mode` unless `DONT_MASK` was agreed).
    pub umask: u32,
}

/// The arguments of MKDIR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mkdir<'a> {
    /// The new directory's name.
    pub name: &'a OsStr,
    /// Its permission bits.
    pub mode: u32,
    /// The caller's umask.
    pub umask: u32,
}

/// The arguments of RENAME and RENAME2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rename<'a> {
    /// The name to rename, in the request's node.
    pub name: &'a OsStr,
    /// The directory it goes to.
    pub newparent: u64,
    /// Its new name there.
    pub newname: &'a OsStr,
    /// `renameat2(2)`'s flags (`RENAME_NOREPLACE`, `RENAME_EXCHANGE`, `RENAME_WHITEOUT`); 0
    /// for a plain RENAME.
    pub flags: u32,
}

/// The arguments of OPEN and OPENDIR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Open {
    /// The `open(2)` flags, without `O_CREAT`, `O_EXCL` and `O_NOCTTY`.
    pub flags: u32,
    /// `FUSE_OPEN_KILL_SUIDGID` when the open truncates a file whose suid or sgid bits are
    /// to be dropped.
    pub open_flags: u32,
}

/// The arguments of READ, READDIR and READDIRPLUS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Read {
    /// The open file or directory.
    pub fh: u64,
    /// Where to read: a byte offset, or for a directory the `offset` of the last entry the
    /// kernel received (0 at the start).
    pub offset: u64,
    /// The most bytes to answer.
    pub size: u32,
    /// The lock owner, if the kernel gave one.
    pub lock_owner: Option<u64>,
    /// The `open(2)` flags of the open file.
    pub flags: u32,
}

/// The arguments of WRITE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Write<'a> {
    /// The open file.
    pub fh: u64,
    /// Where to write.
    pub offset: u64,
    /// The bytes.
    pub data: &'a [u8],
    /// `FUSE_WRITE_*`: `WRITE_CACHE` for a write from the page cache (the handle is then
    /// a guess), `WRITE_KILL_SUIDGID`.
    pub write_flags: u32,
    /// The lock owner, if the kernel gave one.
    pub lock_owner: Option<u64>,
    /// The `open(2)` flags of the open file.
    pub flags: u32,
}

/// The arguments of RELEASE and RELEASEDIR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Release {
    /// The open file or directory.
    pub fh: u64,
    /// The `open(2)` flags it was opened with.
    pub flags: u32,
    /// `FUSE_RELEASE_FLUSH`, `FUSE_RELEASE_FLOCK_UNLOCK`.
    pub release_flags: u32,
    /// The lock owner, meaningful with `FUSE_RELEASE_FLOCK_UNLOCK`.
    pub lock_owner: u64,
}

/// The arguments of FLUSH.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flush {
    /// The open file.
    pub fh: u64,
    /// The lock owner of the closing caller.
    pub lock_owner: u64,
}

/// The arguments of FSYNC and FSYNCDIR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fsync {
    /// The open file or directory.
    pub fh: u64,
    /// Whether only the data needs to reach the disk (`fdatasync(2)`).
    pub datasync: bool,
}

/// The arguments of SETXATTR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setxattr<'a> {
    /// The attribute's name.
    pub name: &'a OsStr,
    /// Its value.
    pub value: &'a [u8],
    /// `setxattr(2)`'s flags (`XATTR_CREATE`, `XATTR_REPLACE`).
    pub flags: u32,
    /// `FUSE_SETXATTR_ACL_KILL_SGID`, with `SETXATTR_EXT`; 0 without.
    pub setxattr_flags: u32,
}

/// The arguments of CREATE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Create<'a> {
    /// The new file's name.
    pub name: &'a OsStr,
    /// The `open(2)` flags.
    pub flags: u32,
    /// The new file's type and permission bits.
    pub mode: u32,
    /// The caller's umask.
    pub umask: u32,
    /// `FUSE_OPEN_KILL_SUIDGID`.
    pub open_flags: u32,
}

/// The arguments of FALLOCATE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fallocate {
    /// The open file.
    pub fh: u64,
    /// The start of the range.
    pub offset: u64,
    /// Its length.
    pub length: u64,
    /// `fallocate(2)`'s mode.
    pub mode: u32,
}

/// The arguments of LSEEK.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lseek {
    /// The open file.
    pub fh: u64,
    /// Where to start.
    pub offset: u64,
    /// `SEEK_DATA` or `SEEK_HOLE` (the kernel answers the others itself).
    pub whence: u32,
}

/// The arguments of `COPY_FILE_RANGE` and `COPY_FILE_RANGE_64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyFileRange {
    /// The open file to copy from (its node is the request's).
    pub fh_in: u64,
    /// Where to start reading.
    pub off_in: u64,
    /// The node to copy to.
    pub ino_out: u64,
    /// The open file to copy to.
    pub fh_out: u64,
    /// Where to start writing.
    pub off_out: u64,
    /// The bytes to copy.
    pub len: u64,
    /// `copy_file_range(2)`'s flags.
    pub flags: u64,
    /// Whether the reply counts in 64 bits (`COPY_FILE_RANGE_64`).
    pub wide: bool,
}

/// The extensions of a request: a creation's security context and supplementary groups,
/// when agreed at INIT. Empty for every other request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Extensions<'a> {
    bytes: &'a [u8],
}

impl<'a> Extensions<'a> {
    /// The raw bytes, a whole number of 8-byte units.
    pub fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// The caller's supplementary groups that the kernel sent (`FUSE_EXT_GROUPS`, with
    /// `CREATE_SUPP_GROUP`): an empty list if none, or if the extension is malformed.
    pub fn supplementary_groups(&self) -> impl Iterator<Item = u32> + 'a {
        let groups = self.find(flags::EXT_GROUPS).and_then(|body| {
            let n = usize::try_from(abi::SuppGroups::read(body)?.nr_groups).ok()?;
            body.get(abi::SuppGroups::SIZE..)?.get(..n.checked_mul(4)?)
        });
        groups
            .unwrap_or_default()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|group| u32::from_ne_bytes(*group))
    }

    /// The body of the first extension of type `typ`: the bytes after its header.
    fn find(&self, typ: u32) -> Option<&'a [u8]> {
        let mut rest = self.bytes;
        while let Some(header) = abi::ExtHeader::read(rest) {
            let size = usize::try_from(header.size).ok()?;
            if size < abi::ExtHeader::SIZE {
                return None;
            }
            let (this, next) = rest.split_at_checked(size)?;
            // The security context comes first, with a type below 32: its header has the
            // same shape.
            if header.typ == typ {
                return this.get(abi::ExtHeader::SIZE..);
            }
            rest = next;
        }
        None
    }
}

/// A request that can't be parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseError {
    /// The header, if the bytes held one whole: the session then answers `EINVAL` to its
    /// `unique` (unless the operation takes no reply), and drops the request otherwise.
    pub header: Option<InHeader>,
    /// What is wrong.
    pub reason: &'static str,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.header {
            Some(h) => write!(
                f,
                "request {} (opcode {}) is malformed: {}",
                h.unique, h.opcode, self.reason
            ),
            None => write!(f, "a request is malformed: {}", self.reason),
        }
    }
}

impl std::error::Error for ParseError {}

/// Parses the request in `bytes`, one whole read of the device, for a connection that
/// agreed on `negotiated` (which only SETXATTR's argument depends on).
///
/// # Errors
///
/// If the bytes are not a well-formed request: see the module's documentation.
pub fn parse<'a>(bytes: &'a [u8], negotiated: &Negotiated) -> Result<Request<'a>, ParseError> {
    let Some(header) = InHeader::read(bytes) else {
        return Err(ParseError {
            header: None,
            reason: "shorter than a header",
        });
    };
    let refuse = |reason| ParseError {
        header: Some(header),
        reason,
    };
    if usize::try_from(header.len) != Ok(bytes.len()) {
        return Err(refuse("its length is not that of the bytes read"));
    }
    let body = bytes.get(InHeader::SIZE..).unwrap_or_default();
    let extensions = usize::from(header.total_extlen) * 8;
    let Some(split) = body.len().checked_sub(extensions) else {
        return Err(refuse("its extensions are longer than the request"));
    };
    let (args, extensions) = body.split_at(split);
    let op = Args { rest: args }
        .operation(header.opcode, negotiated)
        .ok_or_else(|| refuse("an argument is short or a name has no NUL"))?;
    Ok(Request {
        header,
        op,
        extensions: Extensions { bytes: extensions },
    })
}

/// The arguments of a request, read from the front.
struct Args<'a> {
    rest: &'a [u8],
}

impl<'a> Args<'a> {
    /// A fixed argument, whole.
    fn fixed<T: Wire>(&mut self) -> Option<T> {
        let value = T::read(self.rest)?;
        self.rest = self.rest.get(T::SIZE..)?;
        Some(value)
    }

    /// The next `n` bytes, whole.
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.rest.split_at_checked(n)?;
        self.rest = tail;
        Some(head)
    }

    /// A name: bytes up to a NUL, which ends it and is skipped; never empty.
    fn name(&mut self) -> Option<&'a OsStr> {
        let end = self.rest.iter().position(|&b| b == 0)?;
        let name = self.take(end)?;
        self.rest = self.rest.get(1..)?;
        (!name.is_empty()).then(|| OsStr::from_bytes(name))
    }

    #[allow(clippy::too_many_lines, reason = "one arm per opcode")]
    fn operation(mut self, op: u32, negotiated: &Negotiated) -> Option<Operation<'a>> {
        Some(match op {
            opcode::INIT => {
                // An INIT from a kernel older than 7.36 has 16 bytes: the rest reads as 0.
                if self.rest.len() < abi::COMPAT_INIT_IN_SIZE {
                    return None;
                }
                let mut init = abi::InitIn::get(self.rest);
                if u64::from(init.flags) & init_flags::INIT_EXT == 0 {
                    init.flags2 = 0;
                }
                Operation::Init(init)
            }
            opcode::DESTROY => Operation::Destroy,
            opcode::LOOKUP => Operation::Lookup { name: self.name()? },
            opcode::FORGET => Operation::Forget {
                nlookup: self.fixed::<abi::ForgetIn>()?.nlookup,
            },
            opcode::BATCH_FORGET => {
                let count = usize::try_from(self.fixed::<abi::BatchForgetIn>()?.count).ok()?;
                let bytes = self.take(count.checked_mul(abi::ForgetOne::SIZE)?)?;
                Operation::BatchForget(Forgets { bytes })
            }
            opcode::GETATTR => {
                let arg = self.fixed::<abi::GetattrIn>()?;
                Operation::Getattr {
                    fh: (arg.getattr_flags & flags::GETATTR_FH != 0).then_some(arg.fh),
                }
            }
            opcode::SETATTR => Operation::Setattr(set_attr(&self.fixed()?)),
            opcode::READLINK => Operation::Readlink,
            opcode::SYMLINK => Operation::Symlink {
                name: self.name()?,
                target: self.name()?,
            },
            opcode::MKNOD => {
                let arg = self.fixed::<abi::MknodIn>()?;
                Operation::Mknod(Mknod {
                    name: self.name()?,
                    mode: arg.mode,
                    rdev: arg.rdev,
                    umask: arg.umask,
                })
            }
            opcode::MKDIR => {
                let arg = self.fixed::<abi::MkdirIn>()?;
                Operation::Mkdir(Mkdir {
                    name: self.name()?,
                    mode: arg.mode,
                    umask: arg.umask,
                })
            }
            opcode::UNLINK => Operation::Unlink { name: self.name()? },
            opcode::RMDIR => Operation::Rmdir { name: self.name()? },
            opcode::RENAME | opcode::RENAME2 => {
                let (newparent, flags) = if op == opcode::RENAME {
                    (self.fixed::<abi::RenameIn>()?.newdir, 0)
                } else {
                    let arg = self.fixed::<abi::Rename2In>()?;
                    (arg.newdir, arg.flags)
                };
                Operation::Rename(Rename {
                    name: self.name()?,
                    newparent,
                    newname: self.name()?,
                    flags,
                })
            }
            opcode::LINK => Operation::Link {
                ino: self.fixed::<abi::LinkIn>()?.oldnodeid,
                newname: self.name()?,
            },
            opcode::OPEN => Operation::Open(self.open()?),
            opcode::OPENDIR => Operation::Opendir(self.open()?),
            opcode::READ => Operation::Read(self.read()?),
            opcode::READDIR => Operation::Readdir(self.read()?),
            opcode::READDIRPLUS => Operation::Readdirplus(self.read()?),
            opcode::WRITE => {
                let arg = self.fixed::<abi::WriteIn>()?;
                Operation::Write(Write {
                    fh: arg.fh,
                    offset: arg.offset,
                    data: self.take(usize::try_from(arg.size).ok()?)?,
                    write_flags: arg.write_flags,
                    lock_owner: (arg.write_flags & flags::WRITE_LOCKOWNER != 0)
                        .then_some(arg.lock_owner),
                    flags: arg.flags,
                })
            }
            opcode::STATFS => Operation::Statfs,
            opcode::RELEASE => Operation::Release(self.release()?),
            opcode::RELEASEDIR => Operation::Releasedir(self.release()?),
            opcode::FSYNC => Operation::Fsync(self.fsync()?),
            opcode::FSYNCDIR => Operation::Fsyncdir(self.fsync()?),
            opcode::FLUSH => {
                let arg = self.fixed::<abi::FlushIn>()?;
                Operation::Flush(Flush {
                    fh: arg.fh,
                    lock_owner: arg.lock_owner,
                })
            }
            opcode::SETXATTR => {
                let (size, flags, setxattr_flags) = if negotiated.has(init_flags::SETXATTR_EXT) {
                    let arg = self.fixed::<abi::SetxattrIn>()?;
                    (arg.size, arg.flags, arg.setxattr_flags)
                } else {
                    let arg = abi::SetxattrIn::get(self.take(abi::COMPAT_SETXATTR_IN_SIZE)?);
                    (arg.size, arg.flags, 0)
                };
                Operation::Setxattr(Setxattr {
                    name: self.name()?,
                    value: self.take(usize::try_from(size).ok()?)?,
                    flags,
                    setxattr_flags,
                })
            }
            opcode::GETXATTR => {
                let size = self.fixed::<abi::GetxattrIn>()?.size;
                Operation::Getxattr {
                    name: self.name()?,
                    size,
                }
            }
            opcode::LISTXATTR => Operation::Listxattr {
                size: self.fixed::<abi::GetxattrIn>()?.size,
            },
            opcode::REMOVEXATTR => Operation::Removexattr { name: self.name()? },
            opcode::ACCESS => Operation::Access {
                mask: self.fixed::<abi::AccessIn>()?.mask,
            },
            opcode::CREATE => {
                let arg = self.fixed::<abi::CreateIn>()?;
                Operation::Create(Create {
                    name: self.name()?,
                    flags: arg.flags,
                    mode: arg.mode,
                    umask: arg.umask,
                    open_flags: arg.open_flags,
                })
            }
            opcode::INTERRUPT => Operation::Interrupt {
                unique: self.fixed::<abi::InterruptIn>()?.unique,
            },
            opcode::FALLOCATE => {
                let arg = self.fixed::<abi::FallocateIn>()?;
                Operation::Fallocate(Fallocate {
                    fh: arg.fh,
                    offset: arg.offset,
                    length: arg.length,
                    mode: arg.mode,
                })
            }
            opcode::LSEEK => {
                let arg = self.fixed::<abi::LseekIn>()?;
                Operation::Lseek(Lseek {
                    fh: arg.fh,
                    offset: arg.offset,
                    whence: arg.whence,
                })
            }
            opcode::COPY_FILE_RANGE | opcode::COPY_FILE_RANGE_64 => {
                let arg = self.fixed::<abi::CopyFileRangeIn>()?;
                Operation::CopyFileRange(CopyFileRange {
                    fh_in: arg.fh_in,
                    off_in: arg.off_in,
                    ino_out: arg.nodeid_out,
                    fh_out: arg.fh_out,
                    off_out: arg.off_out,
                    len: arg.len,
                    flags: arg.flags,
                    wide: op == opcode::COPY_FILE_RANGE_64,
                })
            }
            opcode::NOTIFY_REPLY => Operation::NotifyReply,
            opcode::GETLK
            | opcode::SETLK
            | opcode::SETLKW
            | opcode::BMAP
            | opcode::IOCTL
            | opcode::POLL
            | opcode::SETUPMAPPING
            | opcode::REMOVEMAPPING
            | opcode::SYNCFS
            | opcode::TMPFILE
            | opcode::STATX => Operation::Unsupported,
            _ => Operation::Unknown,
        })
    }

    fn open(&mut self) -> Option<Open> {
        let arg = self.fixed::<abi::OpenIn>()?;
        Some(Open {
            flags: arg.flags,
            open_flags: arg.open_flags,
        })
    }

    fn read(&mut self) -> Option<Read> {
        let arg = self.fixed::<abi::ReadIn>()?;
        Some(Read {
            fh: arg.fh,
            offset: arg.offset,
            size: arg.size,
            lock_owner: (arg.read_flags & flags::READ_LOCKOWNER != 0).then_some(arg.lock_owner),
            flags: arg.flags,
        })
    }

    fn release(&mut self) -> Option<Release> {
        let arg = self.fixed::<abi::ReleaseIn>()?;
        Some(Release {
            fh: arg.fh,
            flags: arg.flags,
            release_flags: arg.release_flags,
            lock_owner: arg.lock_owner,
        })
    }

    fn fsync(&mut self) -> Option<Fsync> {
        let arg = self.fixed::<abi::FsyncIn>()?;
        Some(Fsync {
            fh: arg.fh,
            datasync: arg.fsync_flags & flags::FSYNC_FDATASYNC != 0,
        })
    }
}

/// The attributes a SETATTR sets: those its `valid` names.
fn set_attr(arg: &abi::SetattrIn) -> SetAttr {
    let valid = |bit| arg.valid & bit != 0;
    let time = |secs: u64, nanos| Timestamp {
        secs: secs.cast_signed(),
        nanos,
    };
    let time_or_now = |set, now, secs, nanos| {
        if valid(now) {
            Some(TimeOrNow::Now)
        } else {
            valid(set).then(|| TimeOrNow::Time(time(secs, nanos)))
        }
    };
    SetAttr {
        mode: valid(fattr::MODE).then_some(arg.mode),
        uid: valid(fattr::UID).then_some(arg.uid),
        gid: valid(fattr::GID).then_some(arg.gid),
        size: valid(fattr::SIZE).then_some(arg.size),
        atime: time_or_now(fattr::ATIME, fattr::ATIME_NOW, arg.atime, arg.atimensec),
        mtime: time_or_now(fattr::MTIME, fattr::MTIME_NOW, arg.mtime, arg.mtimensec),
        ctime: valid(fattr::CTIME).then(|| time(arg.ctime, arg.ctimensec)),
        fh: valid(fattr::FH).then_some(arg.fh),
        lock_owner: valid(fattr::LOCKOWNER).then_some(arg.lock_owner),
        kill_suidgid: valid(fattr::KILL_SUIDGID),
    }
}
