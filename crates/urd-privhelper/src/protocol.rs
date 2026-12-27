//! The protocol between a client and the helper: versioned, length-framed binary messages
//! over a Unix stream socket, descriptors passed beside them with `SCM_RIGHTS`.
//!
//! # Framing
//!
//! A message is a frame: its length, 4 bytes little-endian, then that many bytes of body,
//! at least 2 and at most [`MAX_FRAME`]. The body starts with the protocol's version
//! ([`VERSION`]) and a tag (the verb of a request, the status of a response), then the
//! fields the tag names, in order, with nothing after them:
//!
//! - an integer is little-endian, of the width its field says;
//! - a flag is one byte, 0 or 1;
//! - a path is its length (2 bytes) and its bytes ([`CheckedPath`]);
//! - a text is its length (2 bytes) and UTF-8, at most [`MAX_TEXT`] bytes.
//!
//! A request carries exactly the descriptors its verb takes ([`Request::fds`]), sent with
//! the frame's bytes; a response to `mount-fuse` carries the device's descriptor.
//!
//! The parsing here is the helper's whole surface to untrusted bytes: it never panics,
//! takes only a body that holds exactly one message, and gives back the same bytes when
//! encoded again (the fuzz target `privhelper_request` checks both).

use std::fmt;

/// The protocol's version, the first byte of every body.
pub const VERSION: u8 = 1;

/// The largest body of a frame, in bytes.
pub const MAX_FRAME: usize = 8192;

/// The longest path the helper takes, in bytes (the kernel's `PATH_MAX`, less its NUL).
pub const MAX_PATH: usize = 4095;

/// The longest text in a response, in bytes; a longer one is cut at a character boundary.
pub const MAX_TEXT: usize = 1024;

/// The most descriptors a message carries.
pub const MAX_FDS: usize = 1;

/// A path as the helper takes it: absolute, at most [`MAX_PATH`] bytes, without NUL, and
/// whose components are neither empty, nor `.`, nor `..` (so no doubled or trailing `/`),
/// and not `/` alone.
///
/// The helper walks such a path from `/` component by component as it is written, so that
/// what it checks (the places it refuses) is exactly where the walk goes.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CheckedPath(Vec<u8>);

/// Why a path is not a [`CheckedPath`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathError {
    /// It doesn't start with `/`.
    Relative,
    /// It is `/` alone.
    Root,
    /// It is longer than [`MAX_PATH`].
    TooLong,
    /// It holds a NUL byte.
    Nul,
    /// A component is empty (a doubled or trailing `/`).
    Empty,
    /// A component is `.` or `..`.
    Dot,
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PathError::Relative => "the path is not absolute",
            PathError::Root => "the path is / alone",
            PathError::TooLong => "the path is too long",
            PathError::Nul => "the path holds a NUL byte",
            PathError::Empty => "the path has an empty component (a doubled or trailing /)",
            PathError::Dot => "the path has a component . or ..",
        })
    }
}

impl std::error::Error for PathError {}

impl CheckedPath {
    /// Checks `bytes` as a path the helper takes.
    ///
    /// # Errors
    ///
    /// Why it isn't one.
    pub fn new(bytes: &[u8]) -> Result<CheckedPath, PathError> {
        let Some(rest) = bytes.strip_prefix(b"/") else {
            return Err(PathError::Relative);
        };
        if rest.is_empty() {
            return Err(PathError::Root);
        }
        if bytes.len() > MAX_PATH {
            return Err(PathError::TooLong);
        }
        if bytes.contains(&0) {
            return Err(PathError::Nul);
        }
        for component in rest.split(|&b| b == b'/') {
            if component.is_empty() {
                return Err(PathError::Empty);
            }
            if component == b"." || component == b".." {
                return Err(PathError::Dot);
            }
        }
        Ok(CheckedPath(bytes.to_vec()))
    }

    /// The path's bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The path without its leading `/`, as `openat2` takes it beneath `/`.
    pub fn relative(&self) -> &[u8] {
        self.0.get(1..).unwrap_or_default()
    }

    /// The path's components.
    pub fn components(&self) -> impl Iterator<Item = &[u8]> {
        self.relative().split(|&b| b == b'/')
    }

    /// Whether `prefix` (absolute, without trailing `/`) is this path or one of its
    /// folders, component by component: `/etc` is a prefix of `/etc/x`, not of `/etcx`.
    pub fn is_under(&self, prefix: &[u8]) -> bool {
        match self.0.strip_prefix(prefix) {
            Some(rest) => rest.is_empty() || rest.first() == Some(&b'/'),
            None => false,
        }
    }

    /// The path, as the system takes it.
    #[cfg(unix)]
    pub fn as_path(&self) -> &std::path::Path {
        use std::os::unix::ffi::OsStrExt;
        std::path::Path::new(std::ffi::OsStr::from_bytes(&self.0))
    }
}

impl fmt::Debug for CheckedPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", String::from_utf8_lossy(&self.0))
    }
}

impl fmt::Display for CheckedPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", String::from_utf8_lossy(&self.0))
    }
}

/// The verbs, fixed: no shell, no options.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Verb {
    /// Mount FUSE at a folder.
    MountFuse,
    /// Register a backing file with a FUSE mount the helper made.
    BackingOpen,
    /// Unregister a backing file.
    BackingClose,
    /// Bind a folder into a mount the helper made.
    Bind,
    /// Mount an NFS server of the loopback at a folder.
    MountNfs,
    /// Unmount a mount the helper made.
    Unmount,
}

impl Verb {
    /// The verb's tag in a body.
    pub const fn tag(self) -> u8 {
        match self {
            Verb::MountFuse => 1,
            Verb::BackingOpen => 2,
            Verb::BackingClose => 3,
            Verb::Bind => 4,
            Verb::MountNfs => 5,
            Verb::Unmount => 6,
        }
    }

    /// The verb's name, as the log writes it.
    pub const fn name(self) -> &'static str {
        match self {
            Verb::MountFuse => "mount-fuse",
            Verb::BackingOpen => "backing-open",
            Verb::BackingClose => "backing-close",
            Verb::Bind => "bind",
            Verb::MountNfs => "mount-nfs",
            Verb::Unmount => "unmount",
        }
    }
}

/// A request, and the descriptors it comes with ([`Request::fds`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// Mounts FUSE at the folder `mountpoint`, which the caller owns; the response carries
    /// the device's descriptor and a handle that names the mount on this connection. No
    /// descriptor.
    MountFuse {
        /// Where to mount.
        mountpoint: CheckedPath,
        /// Whether root may enter the mount too (`allow_other`, which the caller's daemon
        /// narrows to root): refused unless the administrator allows it.
        allow_root: bool,
    },
    /// Registers the regular file the descriptor holds open, which the caller owns, as a
    /// backing file of the FUSE mount `handle`; the response gives its id. One descriptor:
    /// the file.
    BackingOpen {
        /// The mount, as `mount-fuse` named it on this connection.
        handle: u32,
    },
    /// Unregisters the backing file `id` of the mount `handle`, which `backing-open`
    /// registered on this connection. No descriptor.
    BackingClose {
        /// The mount.
        handle: u32,
        /// The backing file's id.
        id: u32,
    },
    /// Binds the folder `source`, which the caller owns, onto the folder the descriptor
    /// names, inside a mount the helper made for the caller. One descriptor: the target.
    Bind {
        /// The folder bound.
        source: CheckedPath,
    },
    /// Mounts the NFS server that the caller runs on `port` of 127.0.0.1 at the empty
    /// folder `mountpoint`, which the caller owns. No descriptor.
    MountNfs {
        /// The server's port (for NFS and for MOUNT).
        port: u16,
        /// Where to mount.
        mountpoint: CheckedPath,
    },
    /// Unmounts (lazily) the mount whose root the descriptor names, which the helper made
    /// for the caller. One descriptor: the mount's root.
    Unmount,
}

impl Request {
    /// The request's verb.
    pub const fn verb(&self) -> Verb {
        match self {
            Request::MountFuse { .. } => Verb::MountFuse,
            Request::BackingOpen { .. } => Verb::BackingOpen,
            Request::BackingClose { .. } => Verb::BackingClose,
            Request::Bind { .. } => Verb::Bind,
            Request::MountNfs { .. } => Verb::MountNfs,
            Request::Unmount => Verb::Unmount,
        }
    }

    /// How many descriptors the request comes with.
    pub const fn fds(&self) -> usize {
        match self {
            Request::BackingOpen { .. } | Request::Bind { .. } | Request::Unmount => 1,
            Request::MountFuse { .. } | Request::BackingClose { .. } | Request::MountNfs { .. } => {
                0
            }
        }
    }

    /// The request's body.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new(self.verb().tag());
        match self {
            Request::MountFuse {
                mountpoint,
                allow_root,
            } => {
                w.path(mountpoint);
                w.flag(*allow_root);
            }
            Request::BackingOpen { handle } => w.u32(*handle),
            Request::BackingClose { handle, id } => {
                w.u32(*handle);
                w.u32(*id);
            }
            Request::Bind { source } => w.path(source),
            Request::MountNfs { port, mountpoint } => {
                w.u16(*port);
                w.path(mountpoint);
            }
            Request::Unmount => {}
        }
        w.0
    }

    /// Reads a request from a whole body.
    ///
    /// # Errors
    ///
    /// Why the body is not exactly one request of this version.
    pub fn decode(body: &[u8]) -> Result<Request, DecodeError> {
        let (tag, mut r) = Reader::new(body)?;
        let request = match tag {
            1 => Request::MountFuse {
                mountpoint: r.path()?,
                allow_root: r.flag()?,
            },
            2 => Request::BackingOpen { handle: r.u32()? },
            3 => Request::BackingClose {
                handle: r.u32()?,
                id: r.u32()?,
            },
            4 => Request::Bind { source: r.path()? },
            5 => Request::MountNfs {
                port: r.u16()?,
                mountpoint: r.path()?,
            },
            6 => Request::Unmount,
            other => return Err(DecodeError::Tag(other)),
        };
        r.end()?;
        Ok(request)
    }
}

/// Why the helper refused a request: each check that failed has its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Refusal {
    /// The caller is root, for whom the helper does nothing.
    RootCaller,
    /// A component of the path is a symbolic link.
    Link,
    /// The path or the descriptor doesn't name a folder.
    NotDirectory,
    /// The caller doesn't own the folder or the file.
    NotOwner,
    /// The mount point is not empty. (No longer given: a mount point may hold the caller's
    /// files, as with `fusermount3`; kept so that the codes after it keep theirs.)
    NotEmpty,
    /// The path lies under a place the helper never mounts on or binds from.
    Forbidden,
    /// The folder or the file is on a filesystem the helper doesn't act on.
    FileSystem,
    /// Something is already mounted on the folder, or the target is the root of a mount.
    MountRoot,
    /// The descriptor doesn't name the root of a mount.
    NotMountRoot,
    /// The mount is one the helper made for another user.
    NotYourMount,
    /// The mount is not one the helper made (or it is gone).
    NotHelperMount,
    /// A limit is reached: mounts or binds of the user, handles or backing files of the
    /// connection, connections.
    Limit,
    /// The descriptor doesn't hold a regular file.
    NotRegularFile,
    /// The file is set-user-id or set-group-id.
    SetId,
    /// The port is privileged, or nothing listens on it on the loopback.
    Port,
    /// Another user's socket listens on the port.
    PortOwner,
    /// The handle names no FUSE mount of this connection.
    UnknownHandle,
    /// The id names no backing file registered on this connection for that mount.
    UnknownBacking,
    /// The mount didn't land where it was asked (a folder renamed meanwhile): it was undone.
    Moved,
    /// A FUSE mount root may enter was asked, and the administrator doesn't allow them.
    AllowRoot,
}

impl Refusal {
    /// Every refusal, in the order of their codes.
    pub const ALL: [Refusal; 20] = [
        Refusal::RootCaller,
        Refusal::Link,
        Refusal::NotDirectory,
        Refusal::NotOwner,
        Refusal::NotEmpty,
        Refusal::Forbidden,
        Refusal::FileSystem,
        Refusal::MountRoot,
        Refusal::NotMountRoot,
        Refusal::NotYourMount,
        Refusal::NotHelperMount,
        Refusal::Limit,
        Refusal::NotRegularFile,
        Refusal::SetId,
        Refusal::Port,
        Refusal::PortOwner,
        Refusal::UnknownHandle,
        Refusal::UnknownBacking,
        Refusal::Moved,
        Refusal::AllowRoot,
    ];

    /// The refusal's code in a body, from 1.
    pub fn code(self) -> u16 {
        let index = Refusal::ALL.iter().position(|r| *r == self).unwrap_or(0);
        u16::try_from(index + 1).unwrap_or(u16::MAX)
    }

    /// The refusal with code `code`.
    pub fn from_code(code: u16) -> Option<Refusal> {
        let index = usize::from(code).checked_sub(1)?;
        Refusal::ALL.get(index).copied()
    }

    /// The refusal's name, as the log writes it.
    pub const fn name(self) -> &'static str {
        match self {
            Refusal::RootCaller => "root-caller",
            Refusal::Link => "link",
            Refusal::NotDirectory => "not-directory",
            Refusal::NotOwner => "not-owner",
            Refusal::NotEmpty => "not-empty",
            Refusal::Forbidden => "forbidden",
            Refusal::FileSystem => "filesystem",
            Refusal::MountRoot => "mount-root",
            Refusal::NotMountRoot => "not-mount-root",
            Refusal::NotYourMount => "not-your-mount",
            Refusal::NotHelperMount => "not-helper-mount",
            Refusal::Limit => "limit",
            Refusal::NotRegularFile => "not-regular-file",
            Refusal::SetId => "set-id",
            Refusal::Port => "port",
            Refusal::PortOwner => "port-owner",
            Refusal::UnknownHandle => "unknown-handle",
            Refusal::UnknownBacking => "unknown-backing",
            Refusal::Moved => "moved",
            Refusal::AllowRoot => "allow-root",
        }
    }
}

/// A response, and the descriptor it comes with ([`Response::fds`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Response {
    /// FUSE is mounted: the device's descriptor comes with this, and `handle` names the
    /// mount on this connection.
    Mounted {
        /// The mount's handle.
        handle: u32,
    },
    /// The backing file is registered as `id`.
    BackingOpened {
        /// The backing file's id, for an open's reply.
        id: u32,
    },
    /// Done: the answer to the other verbs.
    Done,
    /// A check failed: nothing was done.
    Refused {
        /// Which check.
        reason: Refusal,
        /// What it found, for a person.
        detail: String,
    },
    /// This system (its kernel) can't do it.
    Unsupported {
        /// Why, for a person.
        detail: String,
    },
    /// Every check passed, and the system call failed with `errno`.
    Failed {
        /// The system's error number.
        errno: i32,
        /// Which call, for a person.
        detail: String,
    },
    /// The request was not one: the connection ends after this.
    Malformed {
        /// Why, for a person.
        detail: String,
    },
}

impl Response {
    /// How many descriptors the response comes with.
    pub const fn fds(&self) -> usize {
        match self {
            Response::Mounted { .. } => 1,
            _ => 0,
        }
    }

    /// The response's body. A text longer than [`MAX_TEXT`] is cut.
    pub fn encode(&self) -> Vec<u8> {
        let tag = match self {
            Response::Mounted { .. } => 0,
            Response::BackingOpened { .. } => 1,
            Response::Done => 2,
            Response::Refused { .. } => 3,
            Response::Unsupported { .. } => 4,
            Response::Failed { .. } => 5,
            Response::Malformed { .. } => 6,
        };
        let mut w = Writer::new(tag);
        match self {
            Response::Mounted { handle } => w.u32(*handle),
            Response::BackingOpened { id } => w.u32(*id),
            Response::Done => {}
            Response::Refused { reason, detail } => {
                w.u16(reason.code());
                w.text(detail);
            }
            Response::Unsupported { detail } | Response::Malformed { detail } => w.text(detail),
            Response::Failed { errno, detail } => {
                w.0.extend_from_slice(&errno.to_le_bytes());
                w.text(detail);
            }
        }
        w.0
    }

    /// Reads a response from a whole body.
    ///
    /// # Errors
    ///
    /// Why the body is not exactly one response of this version.
    pub fn decode(body: &[u8]) -> Result<Response, DecodeError> {
        let (tag, mut r) = Reader::new(body)?;
        let response = match tag {
            0 => Response::Mounted { handle: r.u32()? },
            1 => Response::BackingOpened { id: r.u32()? },
            2 => Response::Done,
            3 => {
                let code = r.u16()?;
                let reason = Refusal::from_code(code).ok_or(DecodeError::Refusal(code))?;
                Response::Refused {
                    reason,
                    detail: r.text()?,
                }
            }
            4 => Response::Unsupported { detail: r.text()? },
            5 => Response::Failed {
                errno: i32::from_le_bytes(r.array()?),
                detail: r.text()?,
            },
            6 => Response::Malformed { detail: r.text()? },
            other => return Err(DecodeError::Tag(other)),
        };
        r.end()?;
        Ok(response)
    }
}

/// Why a body is not a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The body ends before its fields do.
    Short,
    /// Bytes follow the last field.
    Trailing,
    /// The body is of another version of the protocol.
    Version(u8),
    /// The tag names no verb or status.
    Tag(u8),
    /// A path is not one the helper takes.
    Path(PathError),
    /// A text is not UTF-8, or is too long.
    Text,
    /// A flag is neither 0 nor 1.
    Flag(u8),
    /// A refusal's code names no refusal.
    Refusal(u16),
    /// A frame's length is under 2 or over [`MAX_FRAME`].
    Length(u32),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Short => f.write_str("the message ends before its fields"),
            DecodeError::Trailing => f.write_str("bytes follow the message's last field"),
            DecodeError::Version(v) => write!(f, "version {v} of the protocol, not {VERSION}"),
            DecodeError::Tag(t) => write!(f, "the tag {t} names nothing"),
            DecodeError::Path(e) => write!(f, "{e}"),
            DecodeError::Text => f.write_str("a text is not UTF-8 or too long"),
            DecodeError::Flag(b) => write!(f, "a flag of {b}, not 0 or 1"),
            DecodeError::Refusal(c) => write!(f, "the refusal code {c} names nothing"),
            DecodeError::Length(n) => {
                write!(f, "a frame of {n} bytes (2 to {MAX_FRAME} are taken)")
            }
        }
    }
}

impl std::error::Error for DecodeError {}

/// The frame of `body`: its length, then itself. (A body this module encodes is at most
/// [`MAX_FRAME`] bytes.)
pub fn frame(body: &[u8]) -> Vec<u8> {
    let len = u32::try_from(body.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// The length of the body that follows the frame's first 4 bytes `header`.
///
/// # Errors
///
/// [`DecodeError::Length`] if it is under 2 or over [`MAX_FRAME`].
pub fn body_len(header: [u8; 4]) -> Result<usize, DecodeError> {
    let n = u32::from_le_bytes(header);
    match usize::try_from(n) {
        Ok(len) if (2..=MAX_FRAME).contains(&len) => Ok(len),
        _ => Err(DecodeError::Length(n)),
    }
}

/// A body being written: its version and tag, then its fields.
struct Writer(Vec<u8>);

impl Writer {
    fn new(tag: u8) -> Writer {
        Writer(vec![VERSION, tag])
    }

    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn flag(&mut self, v: bool) {
        self.0.push(u8::from(v));
    }

    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    /// A path, at most [`MAX_PATH`] bytes by construction.
    fn path(&mut self, path: &CheckedPath) {
        self.bytes(path.as_bytes());
    }

    /// A text, cut to [`MAX_TEXT`] bytes at a character boundary.
    fn text(&mut self, text: &str) {
        let mut end = text.len().min(MAX_TEXT);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.bytes(text.get(..end).unwrap_or_default().as_bytes());
    }

    fn bytes(&mut self, bytes: &[u8]) {
        let len = u16::try_from(bytes.len()).unwrap_or(u16::MAX);
        self.u16(len);
        self.0
            .extend_from_slice(bytes.get(..usize::from(len)).unwrap_or(bytes));
    }
}

/// A body being read: its fields, after its version and tag.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    /// The tag of `body`, and a reader of its fields; refuses another version.
    fn new(body: &'a [u8]) -> Result<(u8, Reader<'a>), DecodeError> {
        match body {
            [VERSION, tag, rest @ ..] => Ok((*tag, Reader(rest))),
            [version, _, ..] => Err(DecodeError::Version(*version)),
            _ => Err(DecodeError::Short),
        }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if self.0.len() < n {
            return Err(DecodeError::Short);
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        self.take(N)?.try_into().map_err(|_| DecodeError::Short)
    }

    fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn flag(&mut self) -> Result<bool, DecodeError> {
        match self.array::<1>()? {
            [0] => Ok(false),
            [1] => Ok(true),
            [other] => Err(DecodeError::Flag(other)),
        }
    }

    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn bytes(&mut self) -> Result<&'a [u8], DecodeError> {
        let len = self.u16()?;
        self.take(usize::from(len))
    }

    fn path(&mut self) -> Result<CheckedPath, DecodeError> {
        CheckedPath::new(self.bytes()?).map_err(DecodeError::Path)
    }

    fn text(&mut self) -> Result<String, DecodeError> {
        let bytes = self.bytes()?;
        if bytes.len() > MAX_TEXT {
            return Err(DecodeError::Text);
        }
        String::from_utf8(bytes.to_vec()).map_err(|_| DecodeError::Text)
    }

    /// Checks nothing is left.
    fn end(&self) -> Result<(), DecodeError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(DecodeError::Trailing)
        }
    }
}
