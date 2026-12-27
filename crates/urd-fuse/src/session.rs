//! The session: INIT, then worker threads that read requests and hand them to the
//! filesystem.
//!
//! [`Session::new`] answers the kernel's INIT on the descriptor of a mount, whoever made
//! the mount ([`Mount`](crate::mount::Mount) through `fusermount3`, or a privileged helper
//! that passes the descriptor over). [`Session::resume`] goes on with a connection another
//! process agreed on, without INIT. [`Session::spawn`] starts the workers: each reads its
//! own clone of the descriptor (`FUSE_DEV_IOC_CLONE`), so that the kernel wakes one worker
//! per request, into a buffer of its own as large as the largest request.
//!
//! The session ends when the connection does: once the mount is unmounted (or the
//! connection aborted), every read fails with `ENODEV` and the workers return. A mount that
//! was busy when unmounted lazily is only detached: its connection, and the session, last
//! until the last file open on it is closed.

use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::thread::JoinHandle;

use rustix::io::Errno as Raw;

use crate::Errno;
use crate::abi::{self, opcode};
use crate::connection::Connection;
use crate::device;
use crate::handler::{Context, Filesystem};
use crate::init::{Config, InitAnswer, Negotiated, negotiate};
use crate::reply::Maker;
use crate::request::{self, Operation, ParseError};

/// A connection past INIT, before its workers start.
#[derive(Debug)]
pub struct Session {
    connection: Connection,
    threads: usize,
}

impl Session {
    /// Answers the kernel's INIT on `fd`, the descriptor of a new mount, as `config` asks.
    ///
    /// # Errors
    ///
    /// Those of the device, a first request other than INIT, or a kernel older than 7.31
    /// (answered `EPROTO`).
    pub fn new(fd: OwnedFd, config: &Config) -> io::Result<Session> {
        let negotiated = init(&fd, config)?;
        Ok(Session::resume(fd, negotiated, config))
    }

    /// Goes on with the connection of `fd`, whose INIT another process answered with
    /// `negotiated`: for a process that takes a mount over. Only `config`'s threads count.
    pub fn resume(fd: OwnedFd, negotiated: Negotiated, config: &Config) -> Session {
        Session {
            connection: Connection::new(Arc::new(fd), negotiated),
            threads: config.worker_threads(),
        }
    }

    /// What INIT agreed.
    pub fn negotiated(&self) -> &Negotiated {
        self.connection.negotiated()
    }

    /// The connection, for notifications and backing files.
    pub fn connection(&self) -> Connection {
        self.connection.clone()
    }

    /// The descriptor of the connection, to hand to a process that takes it over with
    /// [`Session::resume`] (with the bytes of [`Negotiated::to_bytes`]).
    ///
    /// # Errors
    ///
    /// Those of duplicating the descriptor, if a clone of the connection still holds it.
    pub fn into_fd(self) -> io::Result<OwnedFd> {
        let fd = self.connection.fd().clone();
        drop(self.connection);
        match Arc::try_unwrap(fd) {
            Ok(fd) => Ok(fd),
            Err(shared) => shared.try_clone(),
        }
    }

    /// Starts the workers on `fs`, after telling it of the connection.
    ///
    /// # Errors
    ///
    /// Those of cloning the descriptor or starting a thread.
    pub fn spawn<F: Filesystem>(self, fs: F) -> io::Result<Running> {
        let session = self.connection.fd().clone();
        // The first worker reads the session's own descriptor; the others read clones.
        let mut fds = vec![session.clone()];
        for _ in 1..self.threads {
            fds.push(Arc::new(device::clone_device(session.as_fd())?));
        }
        fs.init(&self.connection);
        let fs = Arc::new(fs);
        let negotiated = *self.connection.negotiated();
        let mut workers = Vec::with_capacity(fds.len());
        for (i, fd) in fds.into_iter().enumerate() {
            let fs = fs.clone();
            #[allow(
                clippy::disallowed_methods,
                reason = "the workers block in reads of the device: they are threads of the \
                          process, below any simulated environment"
            )]
            let worker = std::thread::Builder::new()
                .name(format!("fuse-{i}"))
                .spawn(move || serve(&fd, &*fs, &negotiated))?;
            workers.push(worker);
        }
        Ok(Running {
            connection: self.connection,
            workers,
        })
    }

    /// Serves `fs` until the connection ends: [`spawn`](Session::spawn) and
    /// [`join`](Running::join).
    ///
    /// # Errors
    ///
    /// Those of [`spawn`](Session::spawn) and [`join`](Running::join).
    pub fn run<F: Filesystem>(self, fs: F) -> io::Result<()> {
        self.spawn(fs)?.join()
    }
}

/// A session whose workers serve the filesystem.
#[derive(Debug)]
pub struct Running {
    connection: Connection,
    workers: Vec<JoinHandle<io::Result<()>>>,
}

impl Running {
    /// The connection, for notifications and backing files.
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Waits for the workers, which return once the connection ends.
    ///
    /// # Errors
    ///
    /// The first error a worker read from the device, or a worker that panicked.
    pub fn join(self) -> io::Result<()> {
        let mut result = Ok(());
        for worker in self.workers {
            let outcome = worker
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("a worker of the session panicked")));
            if result.is_ok() {
                result = outcome;
            }
        }
        result
    }
}

/// Reads requests on `fd` until INIT, and answers it.
fn init(fd: &OwnedFd, config: &Config) -> io::Result<Negotiated> {
    let size = Negotiated {
        max_write: config.max_write,
        ..Negotiated::default()
    }
    .buffer_size();
    let mut buf = vec![0; size];
    loop {
        let n = device::read_request(fd.as_fd(), &mut buf)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the device closed before INIT",
            ));
        }
        let request = request::parse(&buf[..n], &Negotiated::default())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let unique = request.header.unique;
        let Operation::Init(init) = request.op else {
            device::write_message(fd.as_fd(), unique, -Errno::EIO.raw(), &[])?;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("opcode {} before INIT", request.header.opcode),
            ));
        };
        match negotiate(&init, config) {
            InitAnswer::Agreed {
                reply,
                size,
                negotiated,
            } => {
                let bytes = reply.to_bytes();
                device::write_message(fd.as_fd(), unique, 0, &[&bytes[..size]])?;
                tracing::debug!(?negotiated, "INIT agreed");
                return Ok(negotiated);
            }
            InitAnswer::Downgrade { reply } => {
                device::write_message(fd.as_fd(), unique, 0, &[&reply.to_bytes()])?;
            }
            InitAnswer::Refused { major, minor } => {
                device::write_message(fd.as_fd(), unique, -Errno::EPROTO.raw(), &[])?;
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!(
                        "the kernel speaks FUSE {major}.{minor}; this crate speaks 7.{} to 7.{}",
                        abi::MIN_MINOR_VERSION,
                        abi::KERNEL_MINOR_VERSION
                    ),
                ));
            }
        }
    }
}

/// A worker: reads requests on `fd` and hands them to `fs` until the connection ends.
fn serve<F: Filesystem>(fd: &Arc<OwnedFd>, fs: &F, negotiated: &Negotiated) -> io::Result<()> {
    let mut buf = vec![0; negotiated.buffer_size()];
    loop {
        let n = match device::read_request(fd.as_fd(), &mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            // The mount is gone, and the connection with it (`ECONNABORTED` after an
            // abort, with `ABORT_ERROR`).
            Err(e)
                if e.raw_os_error() == Some(Raw::NODEV.raw_os_error())
                    || e.raw_os_error() == Some(Raw::CONNABORTED.raw_os_error()) =>
            {
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let request = &buf[..n];
        if catch_unwind(AssertUnwindSafe(|| dispatch(fd, fs, negotiated, request))).is_err() {
            tracing::error!("a handler panicked: its request was answered EIO");
        }
    }
}

/// Whether the operation `op` takes no reply.
const fn takes_no_reply(op: u32) -> bool {
    matches!(
        op,
        opcode::FORGET | opcode::BATCH_FORGET | opcode::INTERRUPT | opcode::NOTIFY_REPLY
    )
}

/// Whether the operation `op` is served whoever asks: it gives back what the kernel holds.
const fn always_served(op: u32) -> bool {
    takes_no_reply(op)
        || matches!(
            op,
            opcode::RELEASE | opcode::RELEASEDIR | opcode::DESTROY | opcode::INIT
        )
}

/// Parses one request and hands it to `fs` with its reply.
fn dispatch<F: Filesystem>(fd: &Arc<OwnedFd>, fs: &F, negotiated: &Negotiated, bytes: &[u8]) {
    let request = match request::parse(bytes, negotiated) {
        Ok(request) => request,
        Err(e) => return refuse(fd, &e),
    };
    let h = request.header;
    let ctx = Context {
        unique: h.unique,
        uid: h.uid,
        gid: h.gid,
        pid: h.pid,
        extensions: request.extensions,
    };
    let r = Maker {
        fd: fd.clone(),
        unique: h.unique,
        opcode: h.opcode,
    };
    let ino = h.nodeid;
    let passthrough = negotiated.passthrough();
    if !always_served(h.opcode) && !fs.admits(&ctx) {
        return r.answer(Errno::EACCES);
    }
    match request.op {
        Operation::Init(_) => r.answer(Errno::EPROTO),
        Operation::Destroy => {
            fs.destroy();
            r.answer_ok();
        }
        Operation::Lookup { name } => fs.lookup(&ctx, ino, name, r.entry()),
        Operation::Forget { nlookup } => fs.forget(&ctx, ino, nlookup),
        Operation::BatchForget(nodes) => fs.batch_forget(&ctx, nodes),
        Operation::Getattr { fh } => fs.getattr(&ctx, ino, fh, r.attr()),
        Operation::Setattr(set) => fs.setattr(&ctx, ino, &set, r.attr()),
        Operation::Readlink => fs.readlink(&ctx, ino, r.data(None)),
        Operation::Symlink { name, target } => fs.symlink(&ctx, ino, name, target, r.entry()),
        Operation::Mknod(args) => fs.mknod(&ctx, ino, &args, r.entry()),
        Operation::Mkdir(args) => fs.mkdir(&ctx, ino, &args, r.entry()),
        Operation::Unlink { name } => fs.unlink(&ctx, ino, name, r.empty()),
        Operation::Rmdir { name } => fs.rmdir(&ctx, ino, name, r.empty()),
        Operation::Rename(args) => fs.rename(&ctx, ino, &args, r.empty()),
        Operation::Link { ino: old, newname } => fs.link(&ctx, old, ino, newname, r.entry()),
        Operation::Open(args) => fs.open(&ctx, ino, &args, r.open(passthrough)),
        Operation::Read(args) => fs.read(&ctx, ino, &args, r.data(Some(args.size))),
        Operation::Write(args) => fs.write(&ctx, ino, &args, r.write()),
        Operation::Statfs => fs.statfs(&ctx, ino, r.statfs()),
        Operation::Release(args) => fs.release(&ctx, ino, &args, r.empty()),
        Operation::Fsync(args) => fs.fsync(&ctx, ino, &args, r.empty()),
        Operation::Setxattr(args) => fs.setxattr(&ctx, ino, &args, r.empty()),
        Operation::Getxattr { name, size } => fs.getxattr(&ctx, ino, name, size, r.xattr(size)),
        Operation::Listxattr { size } => fs.listxattr(&ctx, ino, size, r.xattr(size)),
        Operation::Removexattr { name } => fs.removexattr(&ctx, ino, name, r.empty()),
        Operation::Flush(args) => fs.flush(&ctx, ino, &args, r.empty()),
        Operation::Opendir(args) => fs.opendir(&ctx, ino, &args, r.open(false)),
        Operation::Readdir(args) => fs.readdir(&ctx, ino, &args, r.directory(args.size)),
        Operation::Readdirplus(args) => {
            fs.readdirplus(&ctx, ino, &args, r.directory_plus(args.size));
        }
        Operation::Releasedir(args) => fs.releasedir(&ctx, ino, &args, r.empty()),
        Operation::Fsyncdir(args) => fs.fsyncdir(&ctx, ino, &args, r.empty()),
        Operation::Access { mask } => fs.access(&ctx, ino, mask, r.empty()),
        Operation::Create(args) => fs.create(&ctx, ino, &args, r.create(passthrough)),
        Operation::Interrupt { unique } => fs.interrupt(&ctx, unique),
        Operation::Fallocate(args) => fs.fallocate(&ctx, ino, &args, r.empty()),
        Operation::Lseek(args) => fs.lseek(&ctx, ino, &args, r.lseek()),
        Operation::CopyFileRange(args) => fs.copy_file_range(&ctx, ino, &args, r.copy(args.wide)),
        Operation::NotifyReply => {}
        Operation::Unsupported | Operation::Unknown => r.answer(Errno::ENOSYS),
    }
}

/// Answers a malformed request `EINVAL`, if it can be answered at all.
fn refuse(fd: &Arc<OwnedFd>, e: &ParseError) {
    tracing::warn!("{e}");
    let Some(h) = e.header else {
        return;
    };
    if takes_no_reply(h.opcode) {
        return;
    }
    Maker {
        fd: fd.clone(),
        unique: h.unique,
        opcode: h.opcode,
    }
    .answer(Errno::EINVAL);
}
