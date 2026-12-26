//! The kernel's side of the protocol: the structures of `<linux/fuse.h>` up to protocol
//! 7.46, written out by hand, and the constants that go with them.
//!
//! Every structure is `#[repr(C)]`, with the header's padding spelled out as named fields,
//! and a check at compile time holds its size to the header's and proves that the compiler
//! added no padding of its own: every byte is a field. Structures are read from and written
//! to bytes field by field ([`Wire`]), in the host's byte order as the kernel uses it, so
//! no code reinterprets memory and no buffer needs any alignment.
//!
//! Fields keep the header's names, without the `fuse_` prefix of the structures; the header
//! documents them.

use std::mem::{offset_of, size_of};

/// The major version of the protocol this crate speaks.
pub const KERNEL_VERSION: u32 = 7;
/// The newest minor version this crate speaks.
pub const KERNEL_MINOR_VERSION: u32 = 46;
/// The oldest minor version this crate speaks: Linux 5.10's.
pub const MIN_MINOR_VERSION: u32 = 31;
/// The node id of the root of every mount.
pub const ROOT_ID: u64 = 1;
/// The smallest read buffer the kernel accepts.
pub const MIN_READ_BUFFER: usize = 8192;
/// The size of an INIT reply to a kernel older than 7.5.
pub const COMPAT_INIT_OUT_SIZE: usize = 8;
/// The size of an INIT reply to a kernel older than 7.23.
pub const COMPAT_22_INIT_OUT_SIZE: usize = 24;
/// The size of an INIT request from a kernel older than 7.36, which has no `flags2`.
pub const COMPAT_INIT_IN_SIZE: usize = 16;
/// The size of a SETXATTR argument unless `FUSE_SETXATTR_EXT` was agreed.
pub const COMPAT_SETXATTR_IN_SIZE: usize = 8;
/// The bit of a request's `unique` that marks a request the kernel sends again
/// (`FUSE_UNIQUE_RESEND`).
pub const UNIQUE_RESEND: u64 = 1 << 63;
/// The uid or gid of a request whose caller has no id in an idmapped mount.
pub const INVALID_UIDGID: u32 = u32::MAX;

/// The operations: `enum fuse_opcode`.
#[allow(missing_docs, reason = "named as in the header, which documents each")]
pub mod opcode {
    pub const LOOKUP: u32 = 1;
    pub const FORGET: u32 = 2;
    pub const GETATTR: u32 = 3;
    pub const SETATTR: u32 = 4;
    pub const READLINK: u32 = 5;
    pub const SYMLINK: u32 = 6;
    pub const MKNOD: u32 = 8;
    pub const MKDIR: u32 = 9;
    pub const UNLINK: u32 = 10;
    pub const RMDIR: u32 = 11;
    pub const RENAME: u32 = 12;
    pub const LINK: u32 = 13;
    pub const OPEN: u32 = 14;
    pub const READ: u32 = 15;
    pub const WRITE: u32 = 16;
    pub const STATFS: u32 = 17;
    pub const RELEASE: u32 = 18;
    pub const FSYNC: u32 = 20;
    pub const SETXATTR: u32 = 21;
    pub const GETXATTR: u32 = 22;
    pub const LISTXATTR: u32 = 23;
    pub const REMOVEXATTR: u32 = 24;
    pub const FLUSH: u32 = 25;
    pub const INIT: u32 = 26;
    pub const OPENDIR: u32 = 27;
    pub const READDIR: u32 = 28;
    pub const RELEASEDIR: u32 = 29;
    pub const FSYNCDIR: u32 = 30;
    pub const GETLK: u32 = 31;
    pub const SETLK: u32 = 32;
    pub const SETLKW: u32 = 33;
    pub const ACCESS: u32 = 34;
    pub const CREATE: u32 = 35;
    pub const INTERRUPT: u32 = 36;
    pub const BMAP: u32 = 37;
    pub const DESTROY: u32 = 38;
    pub const IOCTL: u32 = 39;
    pub const POLL: u32 = 40;
    pub const NOTIFY_REPLY: u32 = 41;
    pub const BATCH_FORGET: u32 = 42;
    pub const FALLOCATE: u32 = 43;
    pub const READDIRPLUS: u32 = 44;
    pub const RENAME2: u32 = 45;
    pub const LSEEK: u32 = 46;
    pub const COPY_FILE_RANGE: u32 = 47;
    pub const SETUPMAPPING: u32 = 48;
    pub const REMOVEMAPPING: u32 = 49;
    pub const SYNCFS: u32 = 50;
    pub const TMPFILE: u32 = 51;
    pub const STATX: u32 = 52;
    pub const COPY_FILE_RANGE_64: u32 = 53;
    pub const CUSE_INIT: u32 = 4096;
}

/// The notifications: `enum fuse_notify_code`, sent in the reply header's `error` with a
/// `unique` of 0.
#[allow(missing_docs, reason = "named as in the header, which documents each")]
pub mod notify_code {
    pub const POLL: i32 = 1;
    pub const INVAL_INODE: i32 = 2;
    pub const INVAL_ENTRY: i32 = 3;
    pub const STORE: i32 = 4;
    pub const RETRIEVE: i32 = 5;
    pub const DELETE: i32 = 6;
    pub const RESEND: i32 = 7;
    pub const INC_EPOCH: i32 = 8;
    pub const PRUNE: i32 = 9;
}

/// The flags of INIT, as one word: `flags | flags2 << 32`. The high half travels in
/// `flags2` only once both sides agree on [`INIT_EXT`](init_flags::INIT_EXT).
pub mod init_flags {
    /// Reads may be sent asynchronously.
    pub const ASYNC_READ: u64 = 1 << 0;
    /// POSIX file locks are handled by the filesystem.
    pub const POSIX_LOCKS: u64 = 1 << 1;
    /// Reserved by the header ("not yet supported").
    pub const FILE_OPS: u64 = 1 << 2;
    /// The filesystem handles `O_TRUNC` in OPEN.
    pub const ATOMIC_O_TRUNC: u64 = 1 << 3;
    /// The filesystem answers lookups of `.` and `..`.
    pub const EXPORT_SUPPORT: u64 = 1 << 4;
    /// Writes may be larger than 4 KiB.
    pub const BIG_WRITES: u64 = 1 << 5;
    /// The umask is not applied to the mode of created files.
    pub const DONT_MASK: u64 = 1 << 6;
    /// The kernel can splice writes to the device.
    pub const SPLICE_WRITE: u64 = 1 << 7;
    /// The kernel can move pages spliced to the device.
    pub const SPLICE_MOVE: u64 = 1 << 8;
    /// The kernel can splice reads from the device.
    pub const SPLICE_READ: u64 = 1 << 9;
    /// BSD `flock` locks are handled by the filesystem.
    pub const FLOCK_LOCKS: u64 = 1 << 10;
    /// The kernel sends ioctls on directories.
    pub const HAS_IOCTL_DIR: u64 = 1 << 11;
    /// The kernel drops cached pages when it sees the modification time change.
    pub const AUTO_INVAL_DATA: u64 = 1 << 12;
    /// The kernel lists directories with READDIRPLUS.
    pub const DO_READDIRPLUS: u64 = 1 << 13;
    /// The kernel chooses between READDIR and READDIRPLUS.
    pub const READDIRPLUS_AUTO: u64 = 1 << 14;
    /// Direct I/O is submitted asynchronously.
    pub const ASYNC_DIO: u64 = 1 << 15;
    /// Buffered writes go through the kernel's writeback cache.
    pub const WRITEBACK_CACHE: u64 = 1 << 16;
    /// The kernel supports opens that send no message.
    pub const NO_OPEN_SUPPORT: u64 = 1 << 17;
    /// Lookups and listings of one directory may run in parallel.
    pub const PARALLEL_DIROPS: u64 = 1 << 18;
    /// The filesystem drops suid, sgid and capabilities on write, chown and truncate.
    pub const HANDLE_KILLPRIV: u64 = 1 << 19;
    /// The filesystem supports POSIX ACLs.
    pub const POSIX_ACL: u64 = 1 << 20;
    /// Reading the device after an abort fails with `ECONNABORTED`.
    pub const ABORT_ERROR: u64 = 1 << 21;
    /// The INIT reply's `max_pages` holds the largest request in pages.
    pub const MAX_PAGES: u64 = 1 << 22;
    /// The kernel caches READLINK replies.
    pub const CACHE_SYMLINKS: u64 = 1 << 23;
    /// The kernel supports opens of directories that send no message.
    pub const NO_OPENDIR_SUPPORT: u64 = 1 << 24;
    /// Cached pages are dropped only on an explicit request.
    pub const EXPLICIT_INVAL_DATA: u64 = 1 << 25;
    /// The INIT reply's `map_alignment` holds the alignment of DAX mappings.
    pub const MAP_ALIGNMENT: u64 = 1 << 26;
    /// The kernel mounts directories marked as submounts.
    pub const SUBMOUNTS: u64 = 1 << 27;
    /// The filesystem drops suid and sgid as the Linux VFS does.
    pub const HANDLE_KILLPRIV_V2: u64 = 1 << 28;
    /// SETXATTR carries the extended argument (16 bytes rather than 8).
    pub const SETXATTR_EXT: u64 = 1 << 29;
    /// INIT carries `flags2`, the high half of the flags.
    pub const INIT_EXT: u64 = 1 << 30;
    /// Reserved by the header.
    pub const INIT_RESERVED: u64 = 1 << 31;
    /// Creations carry the caller's security context.
    pub const SECURITY_CTX: u64 = 1 << 32;
    /// DAX is chosen per inode.
    pub const HAS_INODE_DAX: u64 = 1 << 33;
    /// Creations carry the caller's supplementary group that owns the parent.
    pub const CREATE_SUPP_GROUP: u64 = 1 << 34;
    /// The kernel supports invalidations of entries that only expire them.
    pub const HAS_EXPIRE_ONLY: u64 = 1 << 35;
    /// Shared `mmap` is allowed on files opened for direct I/O.
    pub const DIRECT_IO_ALLOW_MMAP: u64 = 1 << 36;
    /// Opens may pass reads and writes through to a backing file.
    pub const PASSTHROUGH: u64 = 1 << 37;
    /// Export support is explicitly off.
    pub const NO_EXPORT_SUPPORT: u64 = 1 << 38;
    /// The kernel can send pending requests again, marked by
    /// [`UNIQUE_RESEND`](super::UNIQUE_RESEND).
    pub const HAS_RESEND: u64 = 1 << 39;
    /// Idmapped mounts may be made.
    pub const ALLOW_IDMAP: u64 = 1 << 40;
    /// The filesystem may serve requests over `io_uring`.
    pub const OVER_IO_URING: u64 = 1 << 41;
    /// The INIT reply's `request_timeout` bounds the time a request may wait.
    pub const REQUEST_TIMEOUT: u64 = 1 << 42;
    /// The kernel supports `io_uring` buffer pools.
    pub const HAS_IO_URING_BUFPOOL: u64 = 1 << 43;
}

/// The flags of an OPEN, OPENDIR or CREATE reply (`FOPEN_*`).
pub mod fopen {
    /// Bypass the page cache for this open file.
    pub const DIRECT_IO: u32 = 1 << 0;
    /// Keep the data cached by earlier opens.
    pub const KEEP_CACHE: u32 = 1 << 1;
    /// The file is not seekable.
    pub const NONSEEKABLE: u32 = 1 << 2;
    /// The directory's listing may be cached.
    pub const CACHE_DIR: u32 = 1 << 3;
    /// The file is a stream, with no position.
    pub const STREAM: u32 = 1 << 4;
    /// Don't flush the data cache on close.
    pub const NOFLUSH: u32 = 1 << 5;
    /// Direct writes to one inode may run in parallel.
    pub const PARALLEL_DIRECT_WRITES: u32 = 1 << 6;
    /// Reads and writes go straight to the backing file named in the reply.
    pub const PASSTHROUGH: u32 = 1 << 7;
    /// Reads and writes use `io_uring`'s zero copy where the queue allows it.
    pub const IO_URING_ZERO_COPY: u32 = 1 << 8;
}

/// The bits of SETATTR's `valid` (`FATTR_*`): which fields are set.
#[allow(missing_docs, reason = "named as in the header, which documents each")]
pub mod fattr {
    pub const MODE: u32 = 1 << 0;
    pub const UID: u32 = 1 << 1;
    pub const GID: u32 = 1 << 2;
    pub const SIZE: u32 = 1 << 3;
    pub const ATIME: u32 = 1 << 4;
    pub const MTIME: u32 = 1 << 5;
    pub const FH: u32 = 1 << 6;
    pub const ATIME_NOW: u32 = 1 << 7;
    pub const MTIME_NOW: u32 = 1 << 8;
    pub const LOCKOWNER: u32 = 1 << 9;
    pub const CTIME: u32 = 1 << 10;
    pub const KILL_SUIDGID: u32 = 1 << 11;
}

/// The flags of requests and of a few replies, named as in the header.
#[allow(missing_docs, reason = "named as in the header, which documents each")]
pub mod flags {
    pub const RELEASE_FLUSH: u32 = 1 << 0;
    pub const RELEASE_FLOCK_UNLOCK: u32 = 1 << 1;
    pub const GETATTR_FH: u32 = 1 << 0;
    pub const LK_FLOCK: u32 = 1 << 0;
    pub const WRITE_CACHE: u32 = 1 << 0;
    pub const WRITE_LOCKOWNER: u32 = 1 << 1;
    pub const WRITE_KILL_SUIDGID: u32 = 1 << 2;
    pub const READ_LOCKOWNER: u32 = 1 << 1;
    pub const FSYNC_FDATASYNC: u32 = 1 << 0;
    pub const ATTR_SUBMOUNT: u32 = 1 << 0;
    pub const ATTR_DAX: u32 = 1 << 1;
    pub const OPEN_KILL_SUIDGID: u32 = 1 << 0;
    pub const SETXATTR_ACL_KILL_SGID: u32 = 1 << 0;
    pub const EXPIRE_ONLY: u32 = 1 << 0;
    /// The largest type of a security context extension (`FUSE_MAX_NR_SECCTX`).
    pub const MAX_NR_SECCTX: u32 = 31;
    /// The type of the supplementary groups extension (`FUSE_EXT_GROUPS`).
    pub const EXT_GROUPS: u32 = 32;
}

/// A value with the kernel's layout, read from and written to bytes.
pub trait Wire: Copy + Default {
    /// Its size in bytes, which is also its size in memory.
    const SIZE: usize;

    /// Writes the value at the start of `out`, and nothing past the end of a short `out`.
    fn put(&self, out: &mut [u8]);

    /// Reads a value from the start of `bytes`; bytes past the end of a short `bytes`
    /// read as zeros, as the kernel's shorter structures of older versions do.
    fn get(bytes: &[u8]) -> Self;

    /// Reads a value from the start of `bytes` if they hold one whole.
    fn read(bytes: &[u8]) -> Option<Self> {
        (bytes.len() >= Self::SIZE).then(|| Self::get(bytes))
    }
}

macro_rules! wire_int {
    ($($t:ty),*) => {$(
        impl Wire for $t {
            const SIZE: usize = size_of::<$t>();

            fn put(&self, out: &mut [u8]) {
                let bytes = self.to_ne_bytes();
                let n = out.len().min(bytes.len());
                out[..n].copy_from_slice(&bytes[..n]);
            }

            fn get(bytes: &[u8]) -> Self {
                let mut b = [0; size_of::<$t>()];
                let n = bytes.len().min(b.len());
                b[..n].copy_from_slice(&bytes[..n]);
                <$t>::from_ne_bytes(b)
            }
        }
    )*};
}

wire_int!(u8, u16, u32, u64, i32, i64);

impl<T: Wire, const N: usize> Wire for [T; N]
where
    [T; N]: Default,
{
    const SIZE: usize = T::SIZE * N;

    fn put(&self, out: &mut [u8]) {
        for (i, value) in self.iter().enumerate() {
            value.put(out.get_mut(i * T::SIZE..).unwrap_or_default());
        }
    }

    fn get(bytes: &[u8]) -> Self {
        std::array::from_fn(|i| T::get(bytes.get(i * T::SIZE..).unwrap_or_default()))
    }
}

/// Defines structures of the header: each `#[repr(C)]` with the given size in bytes,
/// checked, and read and written field by field.
macro_rules! wire {
    ($(
        $(#[$meta:meta])*
        $name:ident = $size:literal { $($field:ident: $ty:ty),* $(,)? }
    )*) => {$(
        $(#[$meta])*
        #[repr(C)]
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct $name {
            $(
                #[allow(missing_docs, reason = "named as in the header, which documents it")]
                pub $field: $ty,
            )*
        }

        // The header's size, and no padding of the compiler's: the fields fill it.
        const _: () = assert!(size_of::<$name>() == $size);
        const _: () = assert!(0 $(+ <$ty as Wire>::SIZE)* == $size);

        impl Wire for $name {
            const SIZE: usize = $size;

            fn put(&self, out: &mut [u8]) {
                $(self.$field.put(out.get_mut(offset_of!($name, $field)..).unwrap_or_default());)*
            }

            fn get(bytes: &[u8]) -> Self {
                Self {
                    $($field: Wire::get(bytes.get(offset_of!($name, $field)..).unwrap_or_default()),)*
                }
            }
        }

        impl $name {
            /// The value's bytes, laid out as the kernel's structure.
            pub fn to_bytes(&self) -> [u8; $size] {
                let mut out = [0; $size];
                self.put(&mut out);
                out
            }
        }
    )*};
}

wire! {
    /// `struct fuse_attr`.
    Attr = 88 {
        ino: u64, size: u64, blocks: u64, atime: u64, mtime: u64, ctime: u64,
        atimensec: u32, mtimensec: u32, ctimensec: u32, mode: u32, nlink: u32, uid: u32,
        gid: u32, rdev: u32, blksize: u32, flags: u32,
    }

    /// `struct fuse_sx_time`.
    SxTime = 16 { tv_sec: i64, tv_nsec: u32, reserved: i32 }

    /// `struct fuse_statx`.
    Statx = 256 {
        mask: u32, blksize: u32, attributes: u64, nlink: u32, uid: u32, gid: u32, mode: u16,
        spare0: [u16; 1], ino: u64, size: u64, blocks: u64, attributes_mask: u64,
        atime: SxTime, btime: SxTime, ctime: SxTime, mtime: SxTime, rdev_major: u32,
        rdev_minor: u32, dev_major: u32, dev_minor: u32, spare2: [u64; 14],
    }

    /// `struct fuse_kstatfs`.
    Kstatfs = 80 {
        blocks: u64, bfree: u64, bavail: u64, files: u64, ffree: u64, bsize: u32,
        namelen: u32, frsize: u32, padding: u32, spare: [u32; 6],
    }

    /// `struct fuse_file_lock`.
    FileLock = 24 { start: u64, end: u64, typ: u32, pid: u32 }

    /// `struct fuse_entry_out`.
    EntryOut = 128 {
        nodeid: u64, generation: u64, entry_valid: u64, attr_valid: u64,
        entry_valid_nsec: u32, attr_valid_nsec: u32, attr: Attr,
    }

    /// `struct fuse_forget_in`.
    ForgetIn = 8 { nlookup: u64 }

    /// `struct fuse_forget_one`.
    ForgetOne = 16 { nodeid: u64, nlookup: u64 }

    /// `struct fuse_batch_forget_in`.
    BatchForgetIn = 8 { count: u32, dummy: u32 }

    /// `struct fuse_getattr_in`.
    GetattrIn = 16 { getattr_flags: u32, dummy: u32, fh: u64 }

    /// `struct fuse_attr_out`.
    AttrOut = 104 { attr_valid: u64, attr_valid_nsec: u32, dummy: u32, attr: Attr }

    /// `struct fuse_statx_in`.
    StatxIn = 24 { getattr_flags: u32, reserved: u32, fh: u64, sx_flags: u32, sx_mask: u32 }

    /// `struct fuse_statx_out`.
    StatxOut = 288 {
        attr_valid: u64, attr_valid_nsec: u32, flags: u32, spare: [u64; 2], stat: Statx,
    }

    /// `struct fuse_mknod_in`.
    MknodIn = 16 { mode: u32, rdev: u32, umask: u32, padding: u32 }

    /// `struct fuse_mkdir_in`.
    MkdirIn = 8 { mode: u32, umask: u32 }

    /// `struct fuse_rename_in`.
    RenameIn = 8 { newdir: u64 }

    /// `struct fuse_rename2_in`.
    Rename2In = 16 { newdir: u64, flags: u32, padding: u32 }

    /// `struct fuse_link_in`.
    LinkIn = 8 { oldnodeid: u64 }

    /// `struct fuse_setattr_in`.
    SetattrIn = 88 {
        valid: u32, padding: u32, fh: u64, size: u64, lock_owner: u64, atime: u64, mtime: u64,
        ctime: u64, atimensec: u32, mtimensec: u32, ctimensec: u32, mode: u32, unused4: u32,
        uid: u32, gid: u32, unused5: u32,
    }

    /// `struct fuse_open_in`.
    OpenIn = 8 { flags: u32, open_flags: u32 }

    /// `struct fuse_create_in`.
    CreateIn = 16 { flags: u32, mode: u32, umask: u32, open_flags: u32 }

    /// `struct fuse_open_out`.
    OpenOut = 16 { fh: u64, open_flags: u32, backing_id: i32 }

    /// `struct fuse_release_in`.
    ReleaseIn = 24 { fh: u64, flags: u32, release_flags: u32, lock_owner: u64 }

    /// `struct fuse_flush_in`.
    FlushIn = 24 { fh: u64, unused: u32, padding: u32, lock_owner: u64 }

    /// `struct fuse_read_in`.
    ReadIn = 40 {
        fh: u64, offset: u64, size: u32, read_flags: u32, lock_owner: u64, flags: u32,
        padding: u32,
    }

    /// `struct fuse_write_in`.
    WriteIn = 40 {
        fh: u64, offset: u64, size: u32, write_flags: u32, lock_owner: u64, flags: u32,
        padding: u32,
    }

    /// `struct fuse_write_out`.
    WriteOut = 8 { size: u32, padding: u32 }

    /// `struct fuse_statfs_out`.
    StatfsOut = 80 { st: Kstatfs }

    /// `struct fuse_fsync_in`.
    FsyncIn = 16 { fh: u64, fsync_flags: u32, padding: u32 }

    /// `struct fuse_setxattr_in`, whose last two fields come only with
    /// [`SETXATTR_EXT`](init_flags::SETXATTR_EXT).
    SetxattrIn = 16 { size: u32, flags: u32, setxattr_flags: u32, padding: u32 }

    /// `struct fuse_getxattr_in`.
    GetxattrIn = 8 { size: u32, padding: u32 }

    /// `struct fuse_getxattr_out`.
    GetxattrOut = 8 { size: u32, padding: u32 }

    /// `struct fuse_lk_in`.
    LkIn = 48 { fh: u64, owner: u64, lk: FileLock, lk_flags: u32, padding: u32 }

    /// `struct fuse_lk_out`.
    LkOut = 24 { lk: FileLock }

    /// `struct fuse_access_in`.
    AccessIn = 8 { mask: u32, padding: u32 }

    /// `struct fuse_init_in`, of which a kernel older than 7.36 sends the first 16 bytes.
    InitIn = 64 {
        major: u32, minor: u32, max_readahead: u32, flags: u32, flags2: u32, unused: [u32; 11],
    }

    /// `struct fuse_init_out`.
    InitOut = 64 {
        major: u32, minor: u32, max_readahead: u32, flags: u32, max_background: u16,
        congestion_threshold: u16, max_write: u32, time_gran: u32, max_pages: u16,
        map_alignment: u16, flags2: u32, max_stack_depth: u32, request_timeout: u16,
        unused: [u16; 11],
    }

    /// `struct fuse_interrupt_in`.
    InterruptIn = 8 { unique: u64 }

    /// `struct fuse_bmap_in`.
    BmapIn = 16 { block: u64, blocksize: u32, padding: u32 }

    /// `struct fuse_bmap_out`.
    BmapOut = 8 { block: u64 }

    /// `struct fuse_ioctl_in`.
    IoctlIn = 32 { fh: u64, flags: u32, cmd: u32, arg: u64, in_size: u32, out_size: u32 }

    /// `struct fuse_ioctl_iovec`.
    IoctlIovec = 16 { base: u64, len: u64 }

    /// `struct fuse_ioctl_out`.
    IoctlOut = 16 { result: i32, flags: u32, in_iovs: u32, out_iovs: u32 }

    /// `struct fuse_poll_in`.
    PollIn = 24 { fh: u64, kh: u64, flags: u32, events: u32 }

    /// `struct fuse_poll_out`.
    PollOut = 8 { revents: u32, padding: u32 }

    /// `struct fuse_notify_poll_wakeup_out`.
    NotifyPollWakeupOut = 8 { kh: u64 }

    /// `struct fuse_fallocate_in`.
    FallocateIn = 32 { fh: u64, offset: u64, length: u64, mode: u32, padding: u32 }

    /// `struct fuse_in_header`: the start of every request.
    InHeader = 40 {
        len: u32, opcode: u32, unique: u64, nodeid: u64, uid: u32, gid: u32, pid: u32,
        total_extlen: u16, padding: u16,
    }

    /// `struct fuse_out_header`: the start of every reply and notification.
    OutHeader = 16 { len: u32, error: i32, unique: u64 }

    /// `struct fuse_dirent`, without its name, which follows it.
    Dirent = 24 { ino: u64, off: u64, namelen: u32, typ: u32 }

    /// `struct fuse_direntplus`, without its name, which follows it.
    Direntplus = 152 { entry_out: EntryOut, dirent: Dirent }

    /// `struct fuse_notify_inval_inode_out`.
    NotifyInvalInodeOut = 24 { ino: u64, off: i64, len: i64 }

    /// `struct fuse_notify_inval_entry_out`, followed by the name and a NUL.
    NotifyInvalEntryOut = 16 { parent: u64, namelen: u32, flags: u32 }

    /// `struct fuse_notify_delete_out`, followed by the name and a NUL.
    NotifyDeleteOut = 24 { parent: u64, child: u64, namelen: u32, padding: u32 }

    /// `struct fuse_notify_store_out`.
    NotifyStoreOut = 24 { nodeid: u64, offset: u64, size: u32, padding: u32 }

    /// `struct fuse_notify_retrieve_out`.
    NotifyRetrieveOut = 32 {
        notify_unique: u64, nodeid: u64, offset: u64, size: u32, padding: u32,
    }

    /// `struct fuse_notify_retrieve_in`.
    NotifyRetrieveIn = 40 {
        dummy1: u64, offset: u64, size: u32, dummy2: u32, dummy3: u64, dummy4: u64,
    }

    /// `struct fuse_notify_prune_out`, followed by `count` node ids.
    NotifyPruneOut = 16 { count: u32, padding: u32, spare: u64 }

    /// `struct fuse_backing_map`: the argument of `FUSE_DEV_IOC_BACKING_OPEN`.
    BackingMap = 16 { fd: i32, flags: u32, padding: u64 }

    /// `struct fuse_lseek_in`.
    LseekIn = 24 { fh: u64, offset: u64, whence: u32, padding: u32 }

    /// `struct fuse_lseek_out`.
    LseekOut = 8 { offset: u64 }

    /// `struct fuse_copy_file_range_in`.
    CopyFileRangeIn = 56 {
        fh_in: u64, off_in: u64, nodeid_out: u64, fh_out: u64, off_out: u64, len: u64,
        flags: u64,
    }

    /// `struct fuse_copy_file_range_out`: the reply to `COPY_FILE_RANGE_64`.
    CopyFileRangeOut = 8 { bytes_copied: u64 }

    /// `struct fuse_setupmapping_in`.
    SetupmappingIn = 40 { fh: u64, foffset: u64, len: u64, flags: u64, moffset: u64 }

    /// `struct fuse_removemapping_in`.
    RemovemappingIn = 4 { count: u32 }

    /// `struct fuse_removemapping_one`.
    RemovemappingOne = 16 { moffset: u64, len: u64 }

    /// `struct fuse_syncfs_in`.
    SyncfsIn = 8 { padding: u64 }

    /// `struct fuse_secctx`, followed by the context's name and its value.
    Secctx = 8 { size: u32, padding: u32 }

    /// `struct fuse_secctx_header`, the first extension of a creation.
    SecctxHeader = 8 { size: u32, nr_secctx: u32 }

    /// `struct fuse_ext_header`: the start of every other extension.
    ExtHeader = 8 { size: u32, typ: u32 }

    /// `struct fuse_supp_groups`, without its groups, which follow it.
    SuppGroups = 4 { nr_groups: u32 }
}

/// The size of a directory entry of READDIR with a name of `namelen` bytes, padded to 8.
pub const fn dirent_size(namelen: usize) -> usize {
    (Dirent::SIZE + namelen).next_multiple_of(8)
}

/// The size of a directory entry of READDIRPLUS with a name of `namelen` bytes, padded
/// to 8.
pub const fn direntplus_size(namelen: usize) -> usize {
    (Direntplus::SIZE + namelen).next_multiple_of(8)
}
