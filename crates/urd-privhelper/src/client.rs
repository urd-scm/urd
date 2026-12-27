//! The client: one connection to the helper, one request at a time.
//!
//! [`Client::connect`] gives `None` when no helper answers (no socket, nothing listening,
//! not allowed to connect): Urd then does without. A FUSE mount's handle is good on the
//! connection that made it only, and the backing files registered through it are
//! unregistered when that connection ends: a daemon keeps its client for as long as it
//! serves the mount.

use std::fmt;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;

use rustix::fs::{Mode, OFlags};

use crate::protocol::{CheckedPath, DecodeError, PathError, Refusal, Request, Response, frame};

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
        let path = std::env::var_os(SOCKET_VAR).unwrap_or_else(|| SOCKET.into());
        Client::connect_to(Path::new(&path)).ok()
    }

    /// Connects to the helper at `path`.
    ///
    /// # Errors
    ///
    /// Those of the connection.
    pub fn connect_to(path: &Path) -> io::Result<Client> {
        Ok(Client {
            stream: UnixStream::connect(path)?,
        })
    }

    /// A client on a connected stream.
    pub fn from_stream(stream: UnixStream) -> Client {
        Client { stream }
    }

    /// Bounds the time to send each request and to take its answer (none by default): a
    /// request that takes longer fails with [`Error::Io`], after which the connection
    /// can't be used any more (a late answer would be taken for the next one's).
    ///
    /// # Errors
    ///
    /// Those of the socket.
    pub fn set_timeout(&self, timeout: Option<std::time::Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(timeout)?;
        self.stream.set_write_timeout(timeout)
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
        if let Err(e) = wire::send(&self.stream, &frame(&request.encode()), fd) {
            // A helper that refused the connection answered before closing it: its answer
            // is still there to read.
            return wire::receive(&self.stream).map_err(|_| Error::Io(e));
        }
        wire::receive(&self.stream)
    }

    /// Sends `request` and turns an answer other than a success into an [`Error`].
    fn ask(
        &mut self,
        request: &Request,
        fd: Option<BorrowedFd<'_>>,
    ) -> Result<(Response, Option<OwnedFd>), Error> {
        let (response, fd) = self.request(request, fd)?;
        match response {
            Response::Refused { reason, detail } => Err(Error::Refused { reason, detail }),
            Response::Unsupported { detail } => Err(Error::Unsupported(detail)),
            Response::Failed { errno, detail } => Err(Error::Failed { errno, detail }),
            Response::Malformed { detail } => Err(Error::Malformed(detail)),
            response => Ok((response, fd)),
        }
    }

    /// Mounts FUSE at the folder `mountpoint`, which only this user may enter.
    ///
    /// # Errors
    ///
    /// See [`Error`].
    pub fn mount_fuse(&mut self, mountpoint: &Path) -> Result<FuseMount, Error> {
        self.mount_fuse_with(mountpoint, false)
    }

    /// Mounts FUSE at the folder `mountpoint`, which root may enter too (`allow_other`: the
    /// daemon refuses every other user's request itself).
    ///
    /// # Errors
    ///
    /// See [`Error`]; [`Refusal::AllowRoot`] unless the administrator allows it.
    pub fn mount_fuse_allow_root(&mut self, mountpoint: &Path) -> Result<FuseMount, Error> {
        self.mount_fuse_with(mountpoint, true)
    }

    fn mount_fuse_with(&mut self, mountpoint: &Path, allow_root: bool) -> Result<FuseMount, Error> {
        let mountpoint = Client::checked(mountpoint)?;
        let request = Request::MountFuse {
            mountpoint,
            allow_root,
        };
        match self.ask(&request, None)? {
            (Response::Mounted { handle }, Some(device)) => Ok(FuseMount { handle, device }),
            _ => Err(unexpected()),
        }
    }

    /// Registers the open regular file `file` as a backing file of the mount `handle`; gives
    /// its id.
    ///
    /// # Errors
    ///
    /// See [`Error`]; [`Error::Unsupported`] on a kernel without passthrough.
    pub fn backing_open(&mut self, handle: u32, file: BorrowedFd<'_>) -> Result<u32, Error> {
        match self.ask(&Request::BackingOpen { handle }, Some(file))? {
            (Response::BackingOpened { id }, None) => Ok(id),
            _ => Err(unexpected()),
        }
    }

    /// Unregisters the backing file `id` of the mount `handle`.
    ///
    /// # Errors
    ///
    /// See [`Error`].
    pub fn backing_close(&mut self, handle: u32, id: u32) -> Result<(), Error> {
        self.done(&Request::BackingClose { handle, id }, None)
    }

    /// Binds the folder `source` onto the folder `target`, inside a mount the helper made
    /// for this user. The client opens `target` itself, with this user's rights.
    ///
    /// # Errors
    ///
    /// See [`Error`].
    pub fn bind(&mut self, source: &Path, target: &Path) -> Result<(), Error> {
        let source = Client::checked(source)?;
        let target = open_folder(target)?;
        self.done(&Request::Bind { source }, Some(target.as_fd()))
    }

    /// Mounts this user's NFS server on `port` of 127.0.0.1 at the folder `mountpoint`.
    ///
    /// # Errors
    ///
    /// See [`Error`].
    pub fn mount_nfs(&mut self, port: u16, mountpoint: &Path) -> Result<(), Error> {
        let mountpoint = Client::checked(mountpoint)?;
        self.done(&Request::MountNfs { port, mountpoint }, None)
    }

    /// Unmounts (lazily) the mount at `mountpoint`, which the helper made for this user.
    /// The client opens `mountpoint` itself.
    ///
    /// # Errors
    ///
    /// See [`Error`].
    pub fn unmount(&mut self, mountpoint: &Path) -> Result<(), Error> {
        let root = open_folder(mountpoint)?;
        self.done(&Request::Unmount, Some(root.as_fd()))
    }

    /// Sends `request`, whose success is [`Response::Done`].
    fn done(&mut self, request: &Request, fd: Option<BorrowedFd<'_>>) -> Result<(), Error> {
        match self.ask(request, fd)? {
            (Response::Done, None) => Ok(()),
            _ => Err(unexpected()),
        }
    }

    /// The path as the helper takes it.
    fn checked(path: &Path) -> Result<CheckedPath, Error> {
        use std::os::unix::ffi::OsStrExt;
        CheckedPath::new(path.as_os_str().as_bytes()).map_err(Error::Path)
    }
}

/// An answer that is a response, but not one to the request.
fn unexpected() -> Error {
    Error::Io(io::Error::new(
        io::ErrorKind::InvalidData,
        "the helper's answer doesn't match the request",
    ))
}

/// Opens the folder at `path` with this user's rights, to name it to the helper: a
/// descriptor that only names it on Linux (`O_PATH`), one open for reading elsewhere.
fn open_folder(path: &Path) -> Result<OwnedFd, Error> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    Ok(rustix::fs::open(path, flags, Mode::empty()).map_err(io::Error::from)?)
}

/// One message each way, with its descriptor.
mod wire {
    use std::io::{self, IoSlice, IoSliceMut};
    use std::mem::MaybeUninit;
    use std::os::fd::{BorrowedFd, OwnedFd};
    use std::os::unix::net::UnixStream;

    use rustix::io::Errno as Raw;
    use rustix::net::{
        RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
        SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
    };

    use super::Error;
    use crate::protocol::{Response, body_len};

    #[cfg(not(any(target_vendor = "apple", target_os = "android")))]
    const SEND: SendFlags = SendFlags::NOSIGNAL;
    // Rust's programs ignore `SIGPIPE`, which Apple's systems raise without a flag to say
    // otherwise.
    #[cfg(any(target_vendor = "apple", target_os = "android"))]
    const SEND: SendFlags = SendFlags::empty();

    #[cfg(not(target_vendor = "apple"))]
    const RECV: RecvFlags = RecvFlags::CMSG_CLOEXEC;
    #[cfg(target_vendor = "apple")]
    const RECV: RecvFlags = RecvFlags::empty();

    /// Sends `bytes`, with `fd` on the first of them.
    pub(super) fn send(
        stream: &UnixStream,
        bytes: &[u8],
        fd: Option<BorrowedFd<'_>>,
    ) -> io::Result<()> {
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        let fds: Vec<BorrowedFd<'_>> = fd.into_iter().collect();
        if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(&fds)) {
            return Err(io::Error::other("no room for the descriptor"));
        }
        let mut sent = 0;
        while sent < bytes.len() {
            let rest = bytes.get(sent..).unwrap_or_default();
            match sendmsg(stream, &[IoSlice::new(rest)], &mut control, SEND) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(n) => {
                    sent += n;
                    control = SendAncillaryBuffer::new(&mut []);
                }
                Err(Raw::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Receives one response, and the descriptor it carries.
    pub(super) fn receive(stream: &UnixStream) -> Result<(Response, Option<OwnedFd>), Error> {
        let mut fds = Vec::new();
        let mut header = [0u8; 4];
        fill(stream, &mut header, &mut fds)?;
        let mut body = vec![0u8; body_len(header)?];
        fill(stream, &mut body, &mut fds)?;
        let response = Response::decode(&body)?;
        if fds.len() != response.fds() {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "the helper's answer came with another number of descriptors than it takes",
            )));
        }
        Ok((response, fds.pop()))
    }

    fn fill(stream: &UnixStream, buf: &mut [u8], fds: &mut Vec<OwnedFd>) -> io::Result<()> {
        let mut done = 0;
        while done < buf.len() {
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let rest = buf.get_mut(done..).unwrap_or_default();
            let received = match recvmsg(stream, &mut [IoSliceMut::new(rest)], &mut control, RECV) {
                Ok(r) => r,
                Err(Raw::INTR) => continue,
                Err(e) => return Err(e.into()),
            };
            for message in control.drain() {
                if let RecvAncillaryMessage::ScmRights(received) = message {
                    for fd in received {
                        #[cfg(target_vendor = "apple")]
                        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
                        fds.push(fd);
                    }
                }
            }
            if received.flags.contains(ReturnFlags::CTRUNC) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the helper sent more descriptors than an answer takes",
                ));
            }
            if received.bytes == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
            }
            done += received.bytes;
        }
        Ok(())
    }
}
