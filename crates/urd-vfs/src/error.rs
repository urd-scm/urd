//! The errors of the calls: errno-like values of the core's own, which each backend maps to
//! the codes of its protocol.

use std::fmt;
use std::io;

/// Why a call failed, as the POSIX error it stands for.
///
/// The core knows no operating system: a backend maps each value to its own codes (FUSE to
/// the errno of Linux, NFS to its status codes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Errno {
    /// Not allowed (`EPERM`).
    Perm,
    /// No entry of that name (`ENOENT`).
    NoEnt,
    /// The disk, the store of the overlay or the source of the base failed (`EIO`).
    Io,
    /// Not an open handle, or not open for that (`EBADF`).
    BadF,
    /// The name is taken (`EEXIST`).
    Exist,
    /// Not a directory (`ENOTDIR`).
    NotDir,
    /// A directory, where one may not be (`EISDIR`).
    IsDir,
    /// An argument that makes no sense, such as a directory moved into itself (`EINVAL`).
    Inval,
    /// The file would be larger than a file may be (`EFBIG`).
    FBig,
    /// The disk is full (`ENOSPC`).
    NoSpc,
    /// The name is longer than a name may be (`ENAMETOOLONG`).
    NameTooLong,
    /// The directory is not empty (`ENOTEMPTY`).
    NotEmpty,
    /// A symbolic link where none is followed (`ELOOP`).
    Loop,
    /// The inode is gone (`ESTALE`).
    Stale,
    /// A name that is not valid UTF-8, which no path of a repository can hold (`EILSEQ`).
    IlSeq,
    /// Not supported (`EOPNOTSUPP`).
    NotSup,
}

impl Errno {
    /// The error an operation on the disk gives the caller: a full disk, or a failure.
    pub(crate) fn of_io(error: &io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Self::NoSpc,
            io::ErrorKind::FileTooLarge => Self::FBig,
            _ => Self::Io,
        }
    }

    /// The name of the POSIX error, as `ENOENT`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Perm => "EPERM",
            Self::NoEnt => "ENOENT",
            Self::Io => "EIO",
            Self::BadF => "EBADF",
            Self::Exist => "EEXIST",
            Self::NotDir => "ENOTDIR",
            Self::IsDir => "EISDIR",
            Self::Inval => "EINVAL",
            Self::FBig => "EFBIG",
            Self::NoSpc => "ENOSPC",
            Self::NameTooLong => "ENAMETOOLONG",
            Self::NotEmpty => "ENOTEMPTY",
            Self::Loop => "ELOOP",
            Self::Stale => "ESTALE",
            Self::IlSeq => "EILSEQ",
            Self::NotSup => "EOPNOTSUPP",
        }
    }
}

impl fmt::Display for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl std::error::Error for Errno {}

/// Why a workspace could not be opened, or a call outside the mount's failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum VfsError {
    /// The disk or the store of the overlay failed.
    Io(io::Error),
    /// The source of the base failed, or lacks an object the base needs.
    Source(String),
    /// The overlay's state is not one this code can read.
    Corrupt(String),
    /// The workspace's state names another base than the one asked for: the overlay's
    /// [`Snapshot::workspace`](crate::Snapshot::workspace) says which, and
    /// [`Vfs::move_base`](crate::Vfs::move_base) moves it.
    OtherBase,
}

impl fmt::Display for VfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "the overlay failed: {error}"),
            Self::Source(error) => write!(f, "the source of the base failed: {error}"),
            Self::Corrupt(what) => write!(f, "the overlay's state is corrupt: {what}"),
            Self::OtherBase => f.write_str("the workspace has another base"),
        }
    }
}

impl std::error::Error for VfsError {}

impl From<io::Error> for VfsError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_disk_is_enospc_a_file_too_large_efbig_and_any_other_failure_eio() {
        let of = |kind| Errno::of_io(&io::Error::from(kind));
        assert_eq!(of(io::ErrorKind::StorageFull), Errno::NoSpc);
        assert_eq!(of(io::ErrorKind::QuotaExceeded), Errno::NoSpc);
        assert_eq!(of(io::ErrorKind::FileTooLarge), Errno::FBig);
        assert_eq!(of(io::ErrorKind::NotFound), Errno::Io);
        assert_eq!(of(io::ErrorKind::Other), Errno::Io);
    }

    #[test]
    fn each_error_shows_the_name_of_its_posix_error() {
        let all = [
            (Errno::Perm, "EPERM"),
            (Errno::NoEnt, "ENOENT"),
            (Errno::Io, "EIO"),
            (Errno::BadF, "EBADF"),
            (Errno::Exist, "EEXIST"),
            (Errno::NotDir, "ENOTDIR"),
            (Errno::IsDir, "EISDIR"),
            (Errno::Inval, "EINVAL"),
            (Errno::FBig, "EFBIG"),
            (Errno::NoSpc, "ENOSPC"),
            (Errno::NameTooLong, "ENAMETOOLONG"),
            (Errno::NotEmpty, "ENOTEMPTY"),
            (Errno::Loop, "ELOOP"),
            (Errno::Stale, "ESTALE"),
            (Errno::IlSeq, "EILSEQ"),
            (Errno::NotSup, "EOPNOTSUPP"),
        ];
        for (errno, name) in all {
            assert_eq!(errno.name(), name);
            assert_eq!(errno.to_string(), name);
        }
    }
}
