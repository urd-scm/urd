//! The error a filesystem answers a request with: a positive `errno`.

use std::fmt;
use std::io;

use rustix::io::Errno as Raw;

/// An error number to answer a request with, such as [`Errno::ENOENT`].
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Errno(i32);

macro_rules! errnos {
    ($($name:ident = $raw:ident: $doc:literal,)*) => {
        impl Errno {
            $(
                #[doc = $doc]
                pub const $name: Errno = Errno(Raw::$raw.raw_os_error());
            )*
        }
    };
}

errnos! {
    EPERM = PERM: "Operation not permitted.",
    ENOENT = NOENT: "No such file or directory.",
    EIO = IO: "Input/output error.",
    ENXIO = NXIO: "No such device or address.",
    EBADF = BADF: "Bad file descriptor.",
    EAGAIN = AGAIN: "Resource temporarily unavailable.",
    ENOMEM = NOMEM: "Cannot allocate memory.",
    EACCES = ACCESS: "Permission denied.",
    EBUSY = BUSY: "Device or resource busy.",
    EEXIST = EXIST: "File exists.",
    EXDEV = XDEV: "Invalid cross-device link.",
    ENODEV = NODEV: "No such device.",
    ENOTDIR = NOTDIR: "Not a directory.",
    EISDIR = ISDIR: "Is a directory.",
    EINVAL = INVAL: "Invalid argument.",
    EFBIG = FBIG: "File too large.",
    ENOSPC = NOSPC: "No space left on device.",
    ESPIPE = SPIPE: "Illegal seek.",
    EROFS = ROFS: "Read-only file system.",
    EMLINK = MLINK: "Too many links.",
    ERANGE = RANGE: "Numerical result out of range.",
    ENAMETOOLONG = NAMETOOLONG: "File name too long.",
    ENOSYS = NOSYS: "Function not implemented.",
    ENOTEMPTY = NOTEMPTY: "Directory not empty.",
    ELOOP = LOOP: "Too many levels of symbolic links.",
    ENODATA = NODATA: "No data available (no such extended attribute).",
    EOVERFLOW = OVERFLOW: "Value too large for defined data type.",
    EOPNOTSUPP = OPNOTSUPP: "Operation not supported.",
    EINTR = INTR: "Interrupted system call.",
    ESTALE = STALE: "Stale file handle.",
    EDQUOT = DQUOT: "Disk quota exceeded.",
    E2BIG = TOOBIG: "Argument list too long.",
    ETIMEDOUT = TIMEDOUT: "Connection timed out.",
    EPROTO = PROTO: "Protocol error.",
}

impl Errno {
    /// The error numbered `errno`; anything not positive is taken as [`Errno::EIO`].
    pub const fn from_raw(errno: i32) -> Errno {
        if errno > 0 { Errno(errno) } else { Errno::EIO }
    }

    /// Its number.
    pub const fn raw(self) -> i32 {
        self.0
    }
}

impl From<io::Error> for Errno {
    /// The error's number, or [`Errno::EIO`] for an error that has none.
    fn from(e: io::Error) -> Errno {
        e.raw_os_error().map_or(Errno::EIO, Errno::from_raw)
    }
}

impl From<Errno> for io::Error {
    fn from(e: Errno) -> io::Error {
        io::Error::from_raw_os_error(e.0)
    }
}

impl fmt::Debug for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Errno({}: {})",
            self.0,
            io::Error::from_raw_os_error(self.0)
        )
    }
}

impl fmt::Display for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        io::Error::from_raw_os_error(self.0).fmt(f)
    }
}
