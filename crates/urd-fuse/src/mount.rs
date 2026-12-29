//! Mounting without privileges, through `fusermount3`, and unmounting.
//!
//! `fusermount3` (setuid root, from the `fuse3` package) opens `/dev/fuse`, mounts it at a
//! folder the user owns, and hands the descriptor back over a socket (`_FUSE_COMMFD`,
//! `SCM_RIGHTS`). [`Mount::new`] does that and gives the descriptor, on which
//! [`Session::new`](crate::Session::new) answers INIT; [`mount`] does both and starts the
//! session.
//!
//! A mount made otherwise (by a privileged helper with `mount(2)`, which passes the
//! descriptor over) needs none of this: its descriptor goes to
//! [`Session::new`](crate::Session::new) as is, and to
//! [`Session::resume`](crate::Session::resume) in a process that takes it over.
//!
//! # Unmounting a busy mount
//!
//! [`Mount::unmount`] unmounts at once, or fails with the mount left as it was if a process
//! uses it (an open file, a working directory). Dropping a [`Mount`] unmounts lazily: the
//! mount leaves the tree of folders at once, but its connection lasts until its last user
//! lets go, and the session serves those users until then; once the session's descriptors
//! are closed too, their calls fail with `ENOTCONN`.
//!
//! The serving process can make its own mount busy: a child it starts gets a copy of every
//! file it holds open, in the mount too, until the child execs (descriptors opened by std
//! close on exec). A process that opens files in its own mount and starts processes may
//! see an unmount refused for that moment.

#![allow(
    unsafe_code,
    reason = "fusermount3 inherits its end of the socket: one fcntl between fork and exec"
)]

use std::io::{self, IoSliceMut, Read};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustix::io::{Errno as Raw, FdFlags};
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags};

use crate::Connection;
use crate::handler::Filesystem;
use crate::init::Config;
use crate::session::{Running, Session};

/// The program that mounts and unmounts for users.
const FUSERMOUNT: &str = "fusermount3";

/// The options of a mount, as `fusermount3 -o` takes them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MountOptions {
    options: Vec<String>,
}

impl MountOptions {
    /// No option: a read-write mount that only its user may enter, whose permissions the
    /// filesystem checks (with ACCESS) or not at all.
    pub fn new() -> MountOptions {
        MountOptions::default()
    }

    /// The name of the mount's source, which `mount(8)` shows.
    #[must_use]
    pub fn fsname(self, name: &str) -> MountOptions {
        self.option(&format!("fsname={name}"))
    }

    /// The mount's type after `fuse.`, which `mount(8)` shows.
    #[must_use]
    pub fn subtype(self, name: &str) -> MountOptions {
        self.option(&format!("subtype={name}"))
    }

    /// A read-only mount.
    #[must_use]
    pub fn read_only(self) -> MountOptions {
        self.option("ro")
    }

    /// The kernel checks permissions against the modes and owners the filesystem answers,
    /// and sends no ACCESS.
    #[must_use]
    pub fn default_permissions(self) -> MountOptions {
        self.option("default_permissions")
    }

    /// Other users may enter the mount (`user_allow_other` in `/etc/fuse.conf` lets
    /// `fusermount3` grant it).
    #[must_use]
    pub fn allow_other(self) -> MountOptions {
        self.option("allow_other")
    }

    /// Any other option `fusermount3` takes (`noatime`, `max_read=N`, ...).
    #[must_use]
    pub fn option(mut self, option: &str) -> MountOptions {
        self.options.push(option.to_owned());
        self
    }

    /// The options joined for `-o`; `None` if there are none.
    fn joined(&self) -> io::Result<Option<String>> {
        if let Some(bad) = self
            .options
            .iter()
            .find(|o| o.is_empty() || o.contains([',', '\\', '\0']))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("the mount option {bad:?} is empty or holds a comma, a backslash or a NUL"),
            ));
        }
        Ok((!self.options.is_empty()).then(|| self.options.join(",")))
    }
}

/// A mount made through `fusermount3`, unmounted lazily when dropped.
#[derive(Debug)]
pub struct Mount {
    path: PathBuf,
    mounted: bool,
}

impl Mount {
    /// Mounts FUSE at the folder `path` with `options`, and gives the mount and the
    /// descriptor of its connection, on which the kernel waits for INIT.
    ///
    /// # Errors
    ///
    /// `NotFound` if `fusermount3` is not installed; what it printed if it refuses (a
    /// folder the user doesn't own, an option it doesn't take, no `/dev/fuse`).
    pub fn new(path: &Path, options: &MountOptions) -> io::Result<(Mount, OwnedFd)> {
        let (ours, theirs) = UnixStream::pair()?;
        let child_fd = theirs.as_raw_fd();
        #[allow(
            clippy::disallowed_methods,
            reason = "fusermount3 is the program that mounts for users: this crate runs it"
        )]
        let mut command = Command::new(FUSERMOUNT);
        if let Some(joined) = options.joined()? {
            command.arg("-o").arg(joined);
        }
        command
            .arg("--")
            .arg(path)
            .env("_FUSE_COMMFD", child_fd.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // SAFETY: between fork and exec the closure makes one fcntl system call, which is
        // async-signal-safe, on the descriptor `theirs` (open until after the spawn): it
        // clears its close-on-exec flag, so that fusermount3 inherits it. std opens both
        // ends close-on-exec, so no other child inherits them.
        unsafe {
            command.pre_exec(move || {
                let fd = BorrowedFd::borrow_raw(child_fd);
                rustix::io::fcntl_setfd(fd, FdFlags::empty()).map_err(io::Error::from)
            });
        }
        let mut child = command.spawn()?;
        drop(theirs);
        let received = receive_fd(&ours);
        drop(ours);
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            // What fusermount3 printed explains a refusal; failing to read it changes
            // nothing else.
            let _ = pipe.read_to_string(&mut stderr);
        }
        let status = child.wait()?;
        match received {
            Ok(fd) if status.success() => Ok((
                Mount {
                    path: path.to_path_buf(),
                    mounted: true,
                },
                fd,
            )),
            Ok(_) => Err(io::Error::other(format!(
                "{FUSERMOUNT} sent a descriptor, then failed ({status}): {}",
                stderr.trim()
            ))),
            Err(e) => Err(io::Error::new(
                e.kind(),
                format!("{FUSERMOUNT} ({status}): {e}: {}", stderr.trim()),
            )),
        }
    }

    /// The folder of the mount.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Unmounts at once. A mount found busy is tried again for a moment
    /// ([`BUSY_TRIES`] times, [`BUSY_PAUSE`] apart): the kernel may hold it for the instant
    /// it waits for the answer to the release of the last file a program closed, which it
    /// sends after the close returned.
    ///
    /// # Errors
    ///
    /// What `fusermount3` printed if it can't, as when a process uses the mount (the
    /// mount then stays, and dropping this unmounts it lazily).
    pub fn unmount(&mut self) -> io::Result<()> {
        if self.mounted {
            let mut tries = 1;
            loop {
                match fusermount_unmount(&self.path, false) {
                    Err(error)
                        if error.kind() == io::ErrorKind::ResourceBusy && tries < BUSY_TRIES =>
                    {
                        tries += 1;
                        #[allow(
                            clippy::disallowed_methods,
                            reason = "an unmount is a blocking call outside any simulation, \
                                      made on a thread that may block"
                        )]
                        std::thread::sleep(BUSY_PAUSE);
                    }
                    answer => break answer?,
                }
            }
            self.mounted = false;
        }
        Ok(())
    }

    /// Leaves the folder mounted when this is dropped: for a process that hands the
    /// connection over to another, which unmounts it in its turn.
    pub fn keep(mut self) {
        self.mounted = false;
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        if self.mounted
            && let Err(e) = fusermount_unmount(&self.path, true)
        {
            tracing::warn!(path = %self.path.display(), "unmounting: {e}");
        }
    }
}

/// Unmounts the filesystem of this user mounted at `path`, which no [`Mount`] of this
/// process holds: one a process that died left, whose folder answers `ENOTCONN`. Lazily if
/// `lazy`: the folder is detached at once, and the mount ends once the last process that
/// uses it lets go.
///
/// # Errors
///
/// What `fusermount3` printed if it can't, as when nothing is mounted there, or a process
/// uses the mount and `lazy` is false ([`io::ErrorKind::ResourceBusy`]).
pub fn unmount(path: &Path, lazy: bool) -> io::Result<()> {
    fusermount_unmount(path, lazy)
}

/// How many times [`Mount::unmount`] tries a mount that is busy.
pub const BUSY_TRIES: u32 = 25;

/// How long [`Mount::unmount`] waits between two tries of a busy mount: 25 tries span half
/// a second, far more than a release takes, and a mount a program really uses is still
/// reported soon.
pub const BUSY_PAUSE: std::time::Duration = std::time::Duration::from_millis(20);

/// Runs `fusermount3 -u`, lazily (`-z`) if asked.
fn fusermount_unmount(path: &Path, lazy: bool) -> io::Result<()> {
    #[allow(
        clippy::disallowed_methods,
        reason = "fusermount3 is the program that unmounts for users: this crate runs it"
    )]
    let mut command = Command::new(FUSERMOUNT);
    command.arg("-u");
    if lazy {
        command.arg("-z");
    }
    let output = command
        .arg("--")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let busy = stderr.contains("busy");
    Err(io::Error::new(
        if busy {
            io::ErrorKind::ResourceBusy
        } else {
            io::ErrorKind::Other
        },
        format!(
            "{FUSERMOUNT} -u {} ({}): {}",
            path.display(),
            output.status,
            stderr.trim()
        ),
    ))
}

/// Receives the descriptor `fusermount3` sends with `SCM_RIGHTS`.
fn receive_fd(socket: &UnixStream) -> io::Result<OwnedFd> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut byte = [0u8; 1];
    let received = loop {
        match rustix::net::recvmsg(
            socket.as_fd(),
            &mut [IoSliceMut::new(&mut byte)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC,
        ) {
            Ok(r) => break r,
            Err(Raw::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    };
    for message in control.drain() {
        if let RecvAncillaryMessage::ScmRights(mut fds) = message
            && let Some(fd) = fds.next()
        {
            return Ok(fd);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        if received.bytes == 0 {
            "it sent no descriptor"
        } else {
            "its message held no descriptor"
        },
    ))
}

/// A mounted filesystem: the mount and the session that serves it.
#[derive(Debug)]
pub struct Mounted {
    mount: Mount,
    running: Running,
}

/// Mounts `fs` at the folder `path` through `fusermount3`, answers INIT as `config` asks,
/// and starts the session's workers.
///
/// # Errors
///
/// Those of [`Mount::new`], [`Session::new`] and [`Session::spawn`]; the folder is
/// unmounted again on an error after the mount.
pub fn mount<F: Filesystem>(
    path: &Path,
    options: &MountOptions,
    config: &Config,
    fs: F,
) -> io::Result<Mounted> {
    let (mount, fd) = Mount::new(path, options)?;
    let running = Session::new(fd, config)?.spawn(fs)?;
    Ok(Mounted { mount, running })
}

impl Mounted {
    /// The folder of the mount.
    pub fn path(&self) -> &Path {
        self.mount.path()
    }

    /// The connection, for notifications and backing files.
    pub fn connection(&self) -> &Connection {
        self.running.connection()
    }

    /// Unmounts at once, and waits for the session's workers, which end with the
    /// connection.
    ///
    /// # Errors
    ///
    /// If the mount is busy: it is then unmounted lazily, and the workers serve its users
    /// until the last lets go, unwaited. Or the first error of a worker.
    pub fn unmount(mut self) -> io::Result<()> {
        if let Err(e) = self.mount.unmount() {
            drop(self.mount);
            return Err(e);
        }
        self.running.join()
    }
}
