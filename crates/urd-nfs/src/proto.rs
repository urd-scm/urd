//! The numbers of NFS version 3 (RFC 1813) and of its MOUNT protocol: programs,
//! procedures, status codes, and the values of the fields this server reads and writes.

use urd_vfs::Errno;

/// The program number of NFS.
pub const NFS_PROGRAM: u32 = 100_003;
/// The version of NFS served.
pub const NFS_VERSION: u32 = 3;
/// The program number of MOUNT.
pub const MOUNT_PROGRAM: u32 = 100_005;
/// The version of MOUNT served.
pub const MOUNT_VERSION: u32 = 3;

/// The most bytes a READ gives or a WRITE takes, as FSINFO says: 1 MiB.
pub const MAX_IO: u32 = 1 << 20;
/// The longest name taken: longer is refused by the core with `NAMETOOLONG`, as long as it
/// reads.
pub const MAX_NAME: usize = 1024;
/// The longest target of a link, or path of MOUNT, taken.
pub const MAX_PATH: usize = 4096;
/// The longest file handle taken: NFS version 3's bound.
pub const MAX_HANDLE: usize = 64;
/// The bytes of this server's file handles.
pub const HANDLE_LEN: usize = 16;

/// The procedures of NFS version 3.
pub mod procs {
    /// Does nothing: a ping.
    pub const NULL: u32 = 0;
    /// The attributes of a file.
    pub const GETATTR: u32 = 1;
    /// Changes the attributes of a file.
    pub const SETATTR: u32 = 2;
    /// A name in a directory.
    pub const LOOKUP: u32 = 3;
    /// The rights of the caller on a file.
    pub const ACCESS: u32 = 4;
    /// The target of a link.
    pub const READLINK: u32 = 5;
    /// Bytes of a file.
    pub const READ: u32 = 6;
    /// Writes bytes to a file.
    pub const WRITE: u32 = 7;
    /// Makes a file.
    pub const CREATE: u32 = 8;
    /// Makes a directory.
    pub const MKDIR: u32 = 9;
    /// Makes a link.
    pub const SYMLINK: u32 = 10;
    /// Makes a device, a socket or a pipe.
    pub const MKNOD: u32 = 11;
    /// Removes a file.
    pub const REMOVE: u32 = 12;
    /// Removes a directory.
    pub const RMDIR: u32 = 13;
    /// Moves an entry.
    pub const RENAME: u32 = 14;
    /// Makes a hard link.
    pub const LINK: u32 = 15;
    /// A page of a directory's names.
    pub const READDIR: u32 = 16;
    /// A page of a directory's names, with attributes and handles.
    pub const READDIRPLUS: u32 = 17;
    /// The totals of the file system.
    pub const FSSTAT: u32 = 18;
    /// What the server takes and gives.
    pub const FSINFO: u32 = 19;
    /// What names may be.
    pub const PATHCONF: u32 = 20;
    /// Makes what was written durable.
    pub const COMMIT: u32 = 21;
    /// The number of procedures.
    pub const COUNT: usize = 22;
}

/// The procedures of MOUNT version 3.
pub mod mount_procs {
    /// Does nothing: a ping.
    pub const NULL: u32 = 0;
    /// The handle of the top of an export.
    pub const MNT: u32 = 1;
    /// The mounts the server knows of.
    pub const DUMP: u32 = 2;
    /// Forgets a mount.
    pub const UMNT: u32 = 3;
    /// Forgets every mount of the caller.
    pub const UMNTALL: u32 = 4;
    /// The exports.
    pub const EXPORT: u32 = 5;
}

/// A status of NFS version 3 (`nfsstat3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Status {
    /// Done.
    Ok = 0,
    /// Not the owner.
    Perm = 1,
    /// No such entry.
    NoEnt = 2,
    /// The disk, or the source, failed.
    Io = 5,
    /// Refused to the caller.
    Access = 13,
    /// The name is taken.
    Exist = 17,
    /// Not a directory.
    NotDir = 20,
    /// A directory, where one may not be.
    IsDir = 21,
    /// An argument that makes no sense.
    Inval = 22,
    /// The file would be too large.
    FBig = 27,
    /// The disk is full.
    NoSpc = 28,
    /// A file that may not be changed.
    Rofs = 30,
    /// The name is too long.
    NameTooLong = 63,
    /// The directory is not empty.
    NotEmpty = 66,
    /// The file is gone.
    Stale = 70,
    /// The handle is none of this server's.
    BadHandle = 10_001,
    /// SETATTR's guard does not hold.
    NotSync = 10_002,
    /// A cookie of a listing that holds no more.
    BadCookie = 10_003,
    /// Not supported.
    NotSupp = 10_004,
    /// The page asked for can't hold one entry.
    TooSmall = 10_005,
}

impl Status {
    /// The status of the core's error.
    pub fn of(errno: Errno) -> Self {
        match errno {
            Errno::Perm => Self::Perm,
            Errno::NoEnt => Self::NoEnt,
            Errno::Exist => Self::Exist,
            Errno::NotDir => Self::NotDir,
            Errno::IsDir => Self::IsDir,
            // NFS has no word for a link where none is followed, nor for a name that is no
            // text.
            Errno::Inval | Errno::Loop | Errno::IlSeq => Self::Inval,
            Errno::FBig => Self::FBig,
            Errno::NoSpc => Self::NoSpc,
            Errno::NameTooLong => Self::NameTooLong,
            Errno::NotEmpty => Self::NotEmpty,
            Errno::Stale => Self::Stale,
            Errno::NotSup => Self::NotSupp,
            _ => Self::Io,
        }
    }

    /// Its number.
    pub fn code(self) -> u32 {
        self as u32
    }
}

/// How durable a WRITE is when it is answered (`stable_how`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Stable {
    /// In the server's memory, or wherever it likes: a COMMIT of the same server makes it
    /// durable.
    Unstable = 0,
    /// The data on the disk.
    DataSync = 1,
    /// The data and the attributes on the disk.
    FileSync = 2,
}

impl Stable {
    /// The value of `code`, if it is one.
    pub fn of(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::Unstable),
            1 => Some(Self::DataSync),
            2 => Some(Self::FileSync),
            _ => None,
        }
    }
}

/// The type of a file (`ftype3`).
pub mod ftype {
    /// A regular file.
    pub const REG: u32 = 1;
    /// A directory.
    pub const DIR: u32 = 2;
    /// A symbolic link.
    pub const LNK: u32 = 5;
}

/// The properties FSINFO gives.
pub mod fsf {
    /// Hard links are made.
    pub const LINK: u32 = 0x0001;
    /// Symbolic links are made.
    pub const SYMLINK: u32 = 0x0002;
    /// PATHCONF answers the same for every file.
    pub const HOMOGENEOUS: u32 = 0x0008;
    /// SETATTR sets times.
    pub const CANSETTIME: u32 = 0x0010;
}

/// A status of MOUNT (`mountstat3`).
pub mod mountstat {
    /// Done.
    pub const OK: u32 = 0;
    /// Refused to the caller.
    pub const ACCESS: u32 = 13;
}
