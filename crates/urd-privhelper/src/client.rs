//! The client: one connection to the helper, one request at a time.
//!
//! [`Client::connect`] gives `None` when no helper answers (no socket, nothing listening,
//! not allowed to connect): Urd then does without. A FUSE mount's handle is good on the
//! connection that made it only, and the backing files registered through it are
//! unregistered when that connection ends: a daemon keeps its client for as long as it
//! serves the mount.

use std::fmt;
use std::io;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;

use crate::protocol::{CheckedPath, DecodeError, PathError, Refusal, Request, Response};

/// Where the helper listens.
pub const SOCKET: &str = "/run/urd-privhelper.sock";

/// The variable that names another socket, for tests.
pub const SOCKET_VAR: &str = "URD_PRIVHELPER_SOCKET";

/// Why a request didn't do what it asked.
#[derive(Debug)]
pub enum Error {
    /// The helper refused it: a check failed, and nothing was done.
    Refused {
        /// Which check.
        reason: Refusal,
        /// What it found.
        detail: String,
    },
    /// The helper's system can't do it.
    Unsupported(String),
    /// The checks passed and the system call failed.
    Failed {
        /// The system's error number.
        errno: i32,
        /// Which call.
        detail: String,
    },
    /// The helper took the request as malformed (and ended the connection).
    Malformed(String),
    /// A path the helper wouldn't take, refused before asking.
    Path(PathError),
    /// The connection failed, or the helper's answer was not one.
    Io(io::Error),
}

impl Error {
    /// The refusal, if it is one.
    pub fn refusal(&self) -> Option<Refusal> {
        match self {
            Error::Refused { reason, .. } => Some(*reason),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Refused { reason, detail } => {
                write!(f, "the helper refused ({}): {detail}", reason.name())
            }
            Error::Unsupported(detail) => write!(f, "unsupported: {detail}"),
            Error::Failed { errno, detail } => {
                write!(f, "{detail}: {}", io::Error::from_raw_os_error(*errno))
            }
            Error::Malformed(detail) => {
                write!(f, "the helper took the request as malformed: {detail}")
            }
            Error::Path(e) => write!(f, "{e}"),
            Error::Io(e) => write!(f, "talking to the helper: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Io(e)
    }
}

impl From<DecodeError> for Error {
    fn from(e: DecodeError) -> Error {
        Error::Io(io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

/// A FUSE mount the helper made: the device to serve it on, and the handle that names it
/// on this connection.
#[derive(Debug)]
pub struct FuseMount {
    /// The mount's handle, for `backing-open` and `backing-close`.
    pub handle: u32,
    /// The FUSE device, on which the kernel waits for INIT.
    pub device: OwnedFd,
}

/// A connection to the helper.
#[derive(Debug)]
pub struct Client {
    stream: UnixStream,
}

impl Client {
    /// Connects to the helper at [`SOCKET`] (or where [`SOCKET_VAR`] says): `None` if no
    /// helper answers there (no socket, nothing listening, or this user may not connect).
    pub fn connect() -> Option<Client> {
        todo!()
    }

    /// Connects to the helper at `path`.
    ///
    /// # Errors
    ///
    /// Those of the connection.
    pub fn connect_to(path: &Path) -> io::Result<Client> {
        let _ = path;
        todo!()
    }

    /// A client on a connected stream.
    pub fn from_stream(stream: UnixStream) -> Client {
        Client { stream }
    }

    /// Sends `request` with `fd` (if its verb takes one) and reads the response, with the
    /// descriptor it carries.
    ///
    /// # Errors
    ///
    /// Those of the connection, or an answer that is not a response.
    pub fn request(
        &mut self,
        request: &Request,
        fd: Option<BorrowedFd<'_>>,
    ) -> Result<(Response, Option<OwnedFd>), Error> {
        let _ = (request, fd);
        todo!()
    }

    /// Mounts FUSE at the empty folder `mountpoint`.
    ///
    /// # Errors
    ///
    /// See [`Error`].
    pub fn mount_fuse(&mut self, mountpoint: &Path) -> Result<FuseMount, Error> {
        let _ = mountpoint;
        todo!()
    }

    /// Registers the open regular file `file` as a backing file of the mount `handle`; gives
    /// its id.
    ///
    /// # Errors
    ///
    /// See [`Error`]; [`Error::Unsupported`] on a kernel without passthrough.
    pub fn backing_open(&mut self, handle: u32, file: BorrowedFd<'_>) -> Result<u32, Error> {
        let _ = (handle, file);
        todo!()
    }

    /// Unregisters the backing file `id` of the mount `handle`.
    ///
    /// # Errors
    ///
    /// See [`Error`].
    pub fn backing_close(&mut self, handle: u32, id: u32) -> Result<(), Error> {
        let _ = (handle, id);
        todo!()
    }

    /// Binds the folder `source` onto the folder `target`, inside a mount the helper made
    /// for this user. The client opens `target` itself, with this user's rights.
    ///
    /// # Errors
    ///
    /// See [`Error`].
    pub fn bind(&mut self, source: &Path, target: &Path) -> Result<(), Error> {
        let _ = (source, target);
        todo!()
    }

    /// Mounts this user's NFS server on `port` of 127.0.0.1 at the empty folder
    /// `mountpoint`.
    ///
    /// # Errors
    ///
    /// See [`Error`].
    pub fn mount_nfs(&mut self, port: u16, mountpoint: &Path) -> Result<(), Error> {
        let _ = (port, mountpoint);
        todo!()
    }

    /// Unmounts (lazily) the mount at `mountpoint`, which the helper made for this user.
    /// The client opens `mountpoint` itself.
    ///
    /// # Errors
    ///
    /// See [`Error`].
    pub fn unmount(&mut self, mountpoint: &Path) -> Result<(), Error> {
        let _ = mountpoint;
        todo!()
    }

    /// The path as the helper takes it.
    fn checked(path: &Path) -> Result<CheckedPath, Error> {
        use std::os::unix::ffi::OsStrExt;
        CheckedPath::new(path.as_os_str().as_bytes()).map_err(Error::Path)
    }
}
