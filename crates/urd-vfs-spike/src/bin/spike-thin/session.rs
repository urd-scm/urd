//! The session: the INIT handshake, worker threads that each read requests from their own
//! clone of the device and answer them from the core, and the notifications by which the
//! core drops what the kernel caches.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use urd_vfs_spike::api::{self, KernelCache, Lookup, RequestFs};
use urd_vfs_spike::core::SpikeFs;

use crate::abi::{self, Pod};

/// The largest write the kernel may send, which sizes the read buffer.
const MAX_WRITE: u32 = 1 << 20;
/// A request buffer: the largest write and its headers, rounded up to a page.
const BUF_SIZE: usize = MAX_WRITE as usize + 4096;
const IN_HEADER: usize = size_of::<abi::InHeader>();

/// What INIT settled.
#[derive(Clone, Copy, Debug)]
pub struct Negotiated {
    /// The protocol minor both sides speak.
    pub minor: u32,
    /// Whether the kernel took `FUSE_PASSTHROUGH`.
    pub passthrough: bool,
}

/// Writes one message, a reply or (with `unique` 0) a notification, in one `writev`: the
/// device takes a message only whole.
fn write_message(fd: &OwnedFd, unique: u64, error: i32, parts: &[&[u8]]) -> io::Result<()> {
    assert!(parts.len() <= 3, "at most three parts after the header");
    let len = size_of::<abi::OutHeader>() + parts.iter().map(|p| p.len()).sum::<usize>();
    let header = abi::OutHeader {
        len: u32::try_from(len).map_err(|_| io::Error::from_raw_os_error(libc::E2BIG))?,
        error,
        unique,
    };
    let iovec = |b: &[u8]| libc::iovec {
        iov_base: b.as_ptr().cast_mut().cast(),
        iov_len: b.len(),
    };
    let mut iov = [iovec(&[]); 4];
    iov[0] = iovec(abi::bytes(&header));
    for (slot, part) in iov[1..].iter_mut().zip(parts) {
        *slot = iovec(part);
    }
    // SAFETY: the iovecs point into `header` and `parts`, which outlive the call, and the
    // kernel only reads them.
    let n = unsafe { libc::writev(fd.as_raw_fd(), iov.as_ptr(), 1 + parts.len() as libc::c_int) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Where the answer to one request goes. It is small and `Send`, so a request could be
/// answered later from another thread or a task, not only by the worker that read it.
pub struct Reply {
    fd: Arc<OwnedFd>,
    unique: u64,
}

impl Reply {
    fn send(self, error: i32, parts: &[&[u8]]) {
        match write_message(&self.fd, self.unique, error, parts) {
            Ok(()) => {}
            // The request was interrupted and the kernel no longer waits for it.
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {}
            Err(e) => eprintln!("spike-thin: reply to request {}: {e}", self.unique),
        }
    }

    fn ok(self) {
        self.send(0, &[]);
    }

    fn error(self, errno: i32) {
        self.send(-errno, &[]);
    }

    fn data(self, data: &[u8]) {
        self.send(0, &[data]);
    }

    fn value<T: Pod>(self, value: &T) {
        self.send(0, &[abi::bytes(value)]);
    }
}

/// Reads one request into `buf`; a read the kernel withdraws or a signal cuts is read again.
fn read_request(fd: &OwnedFd, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        // SAFETY: the kernel writes at most buf.len() bytes into buf.
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n >= 0 {
            let n = n as usize;
            if n < IN_HEADER {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "short request"));
            }
            return Ok(n);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR | libc::EAGAIN | libc::ENOENT) => {}
            _ => return Err(e),
        }
    }
}

/// Reads the kernel's INIT from the session's descriptor and answers it, before any worker
/// runs: every later request sees the settled protocol.
///
/// # Errors
///
/// Those of the device, or a protocol older than 7.23 (whose replies are shorter).
pub fn init(session: &OwnedFd, want_passthrough: bool) -> io::Result<Negotiated> {
    let mut buf = vec![0u8; BUF_SIZE];
    let n = read_request(session, &mut buf)?;
    let header: abi::InHeader = abi::read(&buf);
    if header.opcode != abi::INIT {
        return Err(io::Error::other(format!("opcode {} before INIT", header.opcode)));
    }
    let arg: abi::InitIn = abi::read(&buf[IN_HEADER..n]);
    if arg.major != abi::MAJOR || arg.minor < 23 {
        write_message(session, header.unique, -libc::EPROTO, &[])?;
        return Err(io::Error::other(format!("protocol {}.{}", arg.major, arg.minor)));
    }
    let mut offered = u64::from(arg.flags);
    if offered & abi::INIT_EXT != 0 {
        offered |= u64::from(arg.flags2) << 32;
    }
    let mut wanted = abi::ASYNC_READ
        | abi::PARALLEL_DIROPS
        | abi::BIG_WRITES
        | abi::MAX_PAGES
        | abi::INIT_EXT
        | abi::CACHE_SYMLINKS;
    if want_passthrough {
        wanted |= abi::PASSTHROUGH;
    }
    let flags = wanted & offered;
    let minor = arg.minor.min(abi::MINOR);
    let passthrough = flags & abi::PASSTHROUGH != 0;
    // SAFETY: sysconf has no preconditions.
    let page = u32::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
    let out = abi::InitOut {
        major: abi::MAJOR,
        minor,
        max_readahead: arg.max_readahead,
        flags: flags as u32,
        // fuser's defaults.
        max_background: 16,
        congestion_threshold: 12,
        max_write: MAX_WRITE,
        time_gran: 1,
        max_pages: u16::try_from(MAX_WRITE.div_ceil(page)).unwrap_or(u16::MAX),
        flags2: (flags >> 32) as u32,
        max_stack_depth: u32::from(passthrough),
        ..abi::InitOut::default()
    };
    eprintln!(
        "spike-thin: kernel offers FUSE {}.{} flags={offered:#x} max_readahead={}; \
         answering 7.{minor} flags={flags:#x}",
        arg.major, arg.minor, arg.max_readahead
    );
    write_message(session, header.unique, 0, &[abi::bytes(&out)])?;
    Ok(Negotiated { minor, passthrough })
}

/// How passthrough went.
#[derive(Default)]
pub struct Passthrough {
    opened: AtomicU64,
    refused: AtomicU64,
    first_error: Mutex<Option<String>>,
    /// The backing id of each open file handle that has one.
    backing: Mutex<HashMap<u64, u32>>,
}

/// What every worker shares.
pub struct Shared {
    pub fs: Arc<SpikeFs>,
    /// The descriptor fusermount3 handed over: notifications and backing files go through it.
    pub session: Arc<OwnedFd>,
    pub keep_cache: bool,
    pub negotiated: Negotiated,
    pub pt: Passthrough,
}

impl Shared {
    /// The layer's counters for `stats`, with the keys of the other layers.
    pub fn stats(&self) -> String {
        let first = self.pt.first_error.lock().unwrap_or_else(PoisonError::into_inner).clone();
        format!(
            "pt_negotiated={} pt_opened={} pt_refused={} pt_error={}",
            u8::from(self.negotiated.passthrough),
            self.pt.opened.load(Ordering::Relaxed),
            self.pt.refused.load(Ordering::Relaxed),
            first.unwrap_or_else(|| "-".into()).replace(' ', "_")
        )
    }

    fn open(&self, ino: u64, arg: abi::OpenIn, reply: Reply) {
        let opened = match self.fs.open(ino, arg.flags as i32) {
            Ok(o) => o,
            Err(e) => return reply.error(e),
        };
        let mut out = abi::OpenOut {
            fh: opened.fh,
            open_flags: if opened.keep_cache { abi::FOPEN_KEEP_CACHE } else { 0 },
            backing_id: 0,
        };
        if self.negotiated.passthrough {
            match backing_open(&self.session, &opened.backing) {
                Ok(id) => {
                    self.pt.opened.fetch_add(1, Ordering::Relaxed);
                    // Kept before the reply: the release may come at once, on another thread.
                    self.pt.backing.lock().unwrap_or_else(PoisonError::into_inner).insert(opened.fh, id);
                    out.open_flags |= abi::FOPEN_PASSTHROUGH;
                    out.backing_id = id as i32;
                }
                Err(e) => {
                    self.pt.refused.fetch_add(1, Ordering::Relaxed);
                    let mut first = self.pt.first_error.lock().unwrap_or_else(PoisonError::into_inner);
                    first.get_or_insert_with(|| e.to_string());
                }
            }
        }
        reply.value(&out);
    }

    fn release(&self, ino: u64, fh: u64, reply: Reply) {
        let id = self.pt.backing.lock().unwrap_or_else(PoisonError::into_inner).remove(&fh);
        if let Some(id) = id {
            // SAFETY: FUSE_DEV_IOC_BACKING_CLOSE reads one u32 from the pointer.
            unsafe { libc::ioctl(self.session.as_raw_fd(), abi::DEV_IOC_BACKING_CLOSE as _, &id) };
        }
        self.fs.release(ino, fh);
        reply.ok();
    }

    /// Answers one request.
    fn dispatch(&self, fd: &Arc<OwnedFd>, request: &[u8]) {
        let h: abi::InHeader = abi::read(request);
        let end = (h.len as usize).clamp(IN_HEADER, request.len());
        let body = &request[IN_HEADER..end];
        let reply = Reply {
            fd: fd.clone(),
            unique: h.unique,
        };
        let (fs, ino) = (&*self.fs, h.nodeid);
        match h.opcode {
            abi::LOOKUP => match fs.lookup(ino, name(body)) {
                Ok(Lookup::Found { attr, entry_ttl, attr_ttl }) => {
                    reply.value(&entry(attr.ino, fuse_attr(&attr), entry_ttl, attr_ttl));
                }
                // A negative entry: no inode, and how long the kernel may remember that.
                Ok(Lookup::Missing { ttl }) => reply.value(&entry(0, abi::Attr::default(), ttl, ttl)),
                Err(e) => reply.error(e),
            },
            abi::FORGET => fs.forget(ino, abi::read::<abi::ForgetIn>(body).nlookup),
            abi::BATCH_FORGET => {
                let count = abi::read::<abi::BatchForgetIn>(body).count as usize;
                let list = body.get(size_of::<abi::BatchForgetIn>()..).unwrap_or_default();
                let (list, _) = list.as_chunks::<{ size_of::<abi::ForgetOne>() }>();
                for one in list.iter().take(count) {
                    let one: abi::ForgetOne = abi::read(one);
                    fs.forget(one.nodeid, one.nlookup);
                }
            }
            abi::GETATTR => match fs.getattr(ino) {
                Ok((attr, ttl)) => reply.value(&abi::AttrOut {
                    attr_valid: ttl.as_secs(),
                    attr_valid_nsec: ttl.subsec_nanos(),
                    dummy: 0,
                    attr: fuse_attr(&attr),
                }),
                Err(e) => reply.error(e),
            },
            abi::READLINK => match fs.readlink(ino) {
                Ok(target) => reply.data(&target),
                Err(e) => reply.error(e),
            },
            abi::OPEN => self.open(ino, abi::read(body), reply),
            abi::READ => {
                let arg: abi::ReadIn = abi::read(body);
                match fs.read(ino, arg.fh, arg.offset, arg.size) {
                    Ok(data) => reply.data(&data),
                    Err(e) => reply.error(e),
                }
            }
            abi::RELEASE => self.release(ino, abi::read::<abi::ReleaseIn>(body).fh, reply),
            abi::OPENDIR => match fs.opendir(ino) {
                Ok(()) => reply.value(&abi::OpenOut {
                    fh: 0,
                    open_flags: if self.keep_cache {
                        abi::FOPEN_CACHE_DIR | abi::FOPEN_KEEP_CACHE
                    } else {
                        0
                    },
                    backing_id: 0,
                }),
                Err(e) => reply.error(e),
            },
            abi::READDIR => readdir(fs, ino, abi::read(body), reply),
            abi::RELEASEDIR | abi::DESTROY => reply.ok(),
            // fuser's default answer.
            abi::STATFS => reply.value(&abi::StatfsOut {
                bsize: 512,
                namelen: 255,
                ..abi::StatfsOut::default()
            }),
            // As fuser and fuse-backend-rs answer them by default: the kernel then stops
            // sending them, rather than paying a round trip on every close and access().
            abi::FLUSH | abi::ACCESS => reply.error(libc::ENOSYS),
            // Every request is answered before the next is read: nothing to interrupt, and
            // an interrupt takes no reply.
            abi::INTERRUPT => {}
            _ => reply.error(libc::ENOSYS),
        }
    }
}

/// Starts `threads` workers, each on its own clone of the session's descriptor.
///
/// # Errors
///
/// Those of cloning the device or starting a thread.
pub fn spawn(shared: &Arc<Shared>, threads: usize) -> io::Result<Vec<JoinHandle<()>>> {
    (0..threads.max(1))
        .map(|i| {
            let fd = Arc::new(clone_device(&shared.session)?);
            let shared = shared.clone();
            std::thread::Builder::new()
                .name(format!("thin-{i}"))
                .spawn(move || worker(&shared, &fd))
        })
        .collect()
}

/// Opens `/dev/fuse` again and attaches it to the session's connection, so that each
/// worker reads its own descriptor (and the kernel answers on the queue it read from).
fn clone_device(session: &OwnedFd) -> io::Result<OwnedFd> {
    let fd: OwnedFd = OpenOptions::new().read(true).write(true).open("/dev/fuse")?.into();
    let session_fd = session.as_raw_fd() as u32;
    // SAFETY: FUSE_DEV_IOC_CLONE reads one u32, the descriptor to clone, from the pointer.
    if unsafe { libc::ioctl(fd.as_raw_fd(), abi::DEV_IOC_CLONE as _, &session_fd) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

fn worker(shared: &Shared, fd: &Arc<OwnedFd>) {
    let mut buf = vec![0u8; BUF_SIZE];
    loop {
        match read_request(fd, &mut buf) {
            Ok(n) => shared.dispatch(fd, &buf[..n]),
            // The mount is gone and the connection with it.
            Err(e) if e.raw_os_error() == Some(libc::ENODEV) => return,
            Err(e) => {
                eprintln!("spike-thin: reading a request: {e}");
                return;
            }
        }
    }
}

fn backing_open(session: &OwnedFd, file: &File) -> io::Result<u32> {
    let map = abi::BackingMap {
        fd: file.as_raw_fd(),
        flags: 0,
        padding: 0,
    };
    // SAFETY: FUSE_DEV_IOC_BACKING_OPEN reads one fuse_backing_map from the pointer.
    let id = unsafe { libc::ioctl(session.as_raw_fd(), abi::DEV_IOC_BACKING_OPEN as _, &map) };
    if id < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(id as u32)
}

/// A request's name: its bytes up to the NUL.
fn name(body: &[u8]) -> &OsStr {
    let end = body.iter().position(|&b| b == 0).unwrap_or(body.len());
    OsStr::from_bytes(&body[..end])
}

fn fuse_attr(a: &api::Attr) -> abi::Attr {
    let t = u64::try_from(a.time).unwrap_or(0);
    abi::Attr {
        ino: a.ino,
        size: a.size,
        blocks: a.blocks(),
        atime: t,
        mtime: t,
        ctime: t,
        mode: a.mode(),
        nlink: a.nlink(),
        uid: a.uid,
        gid: a.gid,
        blksize: 4096,
        ..abi::Attr::default()
    }
}

fn entry(nodeid: u64, attr: abi::Attr, entry_ttl: Duration, attr_ttl: Duration) -> abi::EntryOut {
    abi::EntryOut {
        nodeid,
        generation: 0,
        entry_valid: entry_ttl.as_secs(),
        attr_valid: attr_ttl.as_secs(),
        entry_valid_nsec: entry_ttl.subsec_nanos(),
        attr_valid_nsec: attr_ttl.subsec_nanos(),
        attr,
    }
}

/// Packs directory entries from `arg.offset` on, each aligned to 8 bytes, while they fit in
/// the `arg.size` bytes the kernel asked for.
fn readdir(fs: &SpikeFs, ino: u64, arg: abi::ReadIn, reply: Reply) {
    let size = arg.size as usize;
    let mut out = Vec::with_capacity(size);
    let r = fs.readdir(ino, arg.offset, &mut |e| {
        let name = e.name.as_bytes();
        let start = out.len();
        let record = (size_of::<abi::Dirent>() + name.len()).next_multiple_of(8);
        if start + record > size {
            return false;
        }
        let dirent = abi::Dirent {
            ino: e.ino,
            off: e.next,
            namelen: name.len() as u32,
            kind: e.kind.dtype(),
        };
        out.extend_from_slice(abi::bytes(&dirent));
        out.extend_from_slice(name);
        out.resize(start + record, 0);
        true
    });
    match r {
        Ok(()) => reply.data(&out),
        Err(e) => reply.error(e),
    }
}

/// The core's way to drop kernel caches: notifications written on the session's
/// descriptor, from the control thread.
pub struct Notifier {
    pub fd: Arc<OwnedFd>,
    pub minor: u32,
}

impl KernelCache for Notifier {
    fn invalidate_entry(&self, parent: u64, name: &OsStr) -> io::Result<()> {
        let name = name.as_bytes();
        let out = abi::NotifyInvalEntry {
            parent,
            namelen: u32::try_from(name.len()).map_err(|_| io::Error::from_raw_os_error(libc::ENAMETOOLONG))?,
            flags: 0,
        };
        write_message(&self.fd, 0, abi::NOTIFY_INVAL_ENTRY, &[abi::bytes(&out), name, &[0]])
    }

    fn invalidate_inode(&self, ino: u64) -> io::Result<()> {
        // Offset 0 and length 0: the attributes and every cached page.
        let out = abi::NotifyInvalInode { ino, off: 0, len: 0 };
        write_message(&self.fd, 0, abi::NOTIFY_INVAL_INODE, &[abi::bytes(&out)])
    }

    fn increment_epoch(&self) -> io::Result<bool> {
        if self.minor < abi::INC_EPOCH_MINOR {
            return Ok(false);
        }
        write_message(&self.fd, 0, abi::NOTIFY_INC_EPOCH, &[])?;
        Ok(true)
    }
}
