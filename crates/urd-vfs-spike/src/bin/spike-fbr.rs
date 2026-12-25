//! The core mounted with `fuse-backend-rs`: its synchronous `FileSystem` trait behind a
//! `Server`, one `FuseChannel` per worker thread, `notify_inval_*` for invalidation. It
//! speaks FUSE 7.33, so it has neither kernel passthrough nor epoch increments.

use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use fuse_backend_rs::abi::fuse_abi::{Attr as FuseAttr, stat64};
use fuse_backend_rs::api::filesystem::{
    Context, DirEntry, Entry, FileSystem, FsOptions, OpenOptions, ZeroCopyWriter,
};
use fuse_backend_rs::api::server::Server;
use fuse_backend_rs::transport::{FuseChannel, FuseDevWriter, FuseSession};
use urd_vfs_spike::api::{Attr, KernelCache, Lookup, RequestFs};
use urd_vfs_spike::control::{self, Args};
use urd_vfs_spike::core::SpikeFs;

/// What fuser asks for by default on Linux, less `FUSE_SETXATTR_EXT`, which a read-only
/// mount never uses and fuse-backend-rs does not name, plus parallel lookups and listings
/// in one directory, which every layer of the comparison asks for.
const WANTED: FsOptions = FsOptions::ASYNC_READ
    .union(FsOptions::BIG_WRITES)
    .union(FsOptions::ASYNC_DIO)
    .union(FsOptions::MAX_PAGES)
    .union(FsOptions::PARALLEL_DIROPS);

/// Replies that failed to reach the kernel, which drops a reply to a request it gave up on.
#[derive(Default)]
struct Failures {
    count: AtomicU64,
    first: Mutex<Option<String>>,
}

impl Failures {
    fn note(&self, e: &fuse_backend_rs::Error) {
        self.count.fetch_add(1, Ordering::Relaxed);
        let mut first = self
            .first
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if first.is_none() {
            *first = Some(e.to_string());
        }
    }
}

struct Layer {
    fs: Arc<SpikeFs>,
    keep_cache: bool,
    init_flags: Arc<AtomicU64>,
}

fn errno(e: i32) -> io::Error {
    io::Error::from_raw_os_error(e)
}

fn stat(a: &Attr) -> stat64 {
    let t = u64::try_from(a.time).unwrap_or(0);
    FuseAttr {
        ino: a.ino,
        size: a.size,
        blocks: a.blocks(),
        atime: t,
        mtime: t,
        ctime: t,
        atimensec: 0,
        mtimensec: 0,
        ctimensec: 0,
        mode: a.mode(),
        nlink: a.nlink(),
        uid: a.uid,
        gid: a.gid,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
    .into()
}

impl FileSystem for Layer {
    type Inode = u64;
    type Handle = u64;

    fn init(&self, capable: FsOptions) -> io::Result<FsOptions> {
        self.init_flags
            .store((capable & WANTED).bits(), Ordering::Relaxed);
        Ok(WANTED)
    }

    fn lookup(&self, _ctx: &Context, parent: u64, name: &CStr) -> io::Result<Entry> {
        match self.fs.lookup(parent, OsStr::from_bytes(name.to_bytes())) {
            Ok(Lookup::Found {
                attr,
                entry_ttl,
                attr_ttl,
            }) => Ok(Entry {
                inode: attr.ino,
                generation: 0,
                attr: stat(&attr),
                attr_flags: 0,
                attr_timeout: attr_ttl,
                entry_timeout: entry_ttl,
            }),
            // Inode 0 is a negative entry the kernel keeps for `entry_timeout`.
            Ok(Lookup::Missing { ttl }) => Ok(Entry {
                attr_timeout: ttl,
                entry_timeout: ttl,
                ..Entry::default()
            }),
            Err(e) => Err(errno(e)),
        }
    }

    fn forget(&self, _ctx: &Context, inode: u64, count: u64) {
        self.fs.forget(inode, count);
    }

    fn getattr(
        &self,
        _ctx: &Context,
        inode: u64,
        _handle: Option<u64>,
    ) -> io::Result<(stat64, Duration)> {
        let (attr, ttl) = self.fs.getattr(inode).map_err(errno)?;
        Ok((stat(&attr), ttl))
    }

    fn readlink(&self, _ctx: &Context, inode: u64) -> io::Result<Vec<u8>> {
        self.fs.readlink(inode).map_err(errno)
    }

    fn open(
        &self,
        _ctx: &Context,
        inode: u64,
        flags: u32,
        _fuse_flags: u32,
    ) -> io::Result<(Option<u64>, OpenOptions, Option<u32>)> {
        let opened = self.fs.open(inode, flags.cast_signed()).map_err(errno)?;
        let mut options = OpenOptions::empty();
        if opened.keep_cache {
            options |= OpenOptions::KEEP_CACHE;
        }
        Ok((Some(opened.fh), options, None))
    }

    fn read(
        &self,
        _ctx: &Context,
        inode: u64,
        handle: u64,
        w: &mut dyn ZeroCopyWriter,
        size: u32,
        offset: u64,
        _lock_owner: Option<u64>,
        _flags: u32,
    ) -> io::Result<usize> {
        let data = self.fs.read(inode, handle, offset, size).map_err(errno)?;
        w.write_all(&data)?;
        Ok(data.len())
    }

    fn release(
        &self,
        _ctx: &Context,
        inode: u64,
        _flags: u32,
        handle: u64,
        _flush: bool,
        _flock_release: bool,
        _lock_owner: Option<u64>,
    ) -> io::Result<()> {
        self.fs.release(inode, handle);
        Ok(())
    }

    fn opendir(
        &self,
        _ctx: &Context,
        inode: u64,
        _flags: u32,
    ) -> io::Result<(Option<u64>, OpenOptions)> {
        self.fs.opendir(inode).map_err(errno)?;
        let options = if self.keep_cache {
            OpenOptions::CACHE_DIR | OpenOptions::KEEP_CACHE
        } else {
            OpenOptions::empty()
        };
        Ok((None, options))
    }

    fn readdir(
        &self,
        _ctx: &Context,
        inode: u64,
        _handle: u64,
        _size: u32,
        offset: u64,
        add_entry: &mut dyn FnMut(DirEntry) -> io::Result<usize>,
    ) -> io::Result<()> {
        self.fs
            .readdir(inode, offset, &mut |e| {
                // `add_entry` gives 0 when the reply is full.
                let entry = DirEntry {
                    ino: e.ino,
                    offset: e.next,
                    type_: e.kind.dtype(),
                    name: e.name.as_bytes(),
                };
                matches!(add_entry(entry), Ok(n) if n > 0)
            })
            .map_err(errno)
    }

    fn releasedir(&self, _ctx: &Context, _inode: u64, _flags: u32, _handle: u64) -> io::Result<()> {
        Ok(())
    }
}

fn io_error(e: fuse_backend_rs::Error) -> io::Error {
    use fuse_backend_rs::Error as E;
    match e {
        E::InvalidMessage(e) | E::FailedToWrite(e) | E::EncodeMessage(e) | E::DecodeMessage(e) => e,
        e => io::Error::other(e.to_string()),
    }
}

fn session_error(e: fuse_backend_rs::transport::Error) -> io::Error {
    match e {
        fuse_backend_rs::transport::Error::IoError(e) => e,
        e => io::Error::other(e.to_string()),
    }
}

/// Notifications written on the session's `/dev/fuse` descriptor.
struct Cache<'a> {
    server: &'a Server<Layer>,
    device: BorrowedFd<'a>,
}

/// Room for a notification header, its body and a name of up to `NAME_MAX` bytes.
const NOTIFY_BUF: usize = 512;

impl KernelCache for Cache<'_> {
    fn invalidate_entry(&self, parent: u64, name: &OsStr) -> io::Result<()> {
        let name = CString::new(name.as_bytes()).map_err(|_| errno(libc::EINVAL))?;
        let mut buf = [0u8; NOTIFY_BUF];
        let w =
            FuseDevWriter::<()>::new(self.device.as_raw_fd(), &mut buf).map_err(session_error)?;
        self.server
            .notify_inval_entry(w, parent, &name)
            .map(drop)
            .map_err(io_error)
    }

    fn invalidate_inode(&self, ino: u64) -> io::Result<()> {
        let mut buf = [0u8; NOTIFY_BUF];
        let w =
            FuseDevWriter::<()>::new(self.device.as_raw_fd(), &mut buf).map_err(session_error)?;
        self.server
            .notify_inval_inode(w, ino, 0, 0)
            .map(drop)
            .map_err(io_error)
    }
}

/// Serves one channel until it is woken or the mount goes away.
fn work(server: &Server<Layer>, mut channel: FuseChannel, failures: &Failures) {
    loop {
        match channel.get_request() {
            Ok(Some((reader, writer))) => {
                if let Err(e) = server.handle_message(reader, writer.into(), None, None) {
                    failures.note(&e);
                }
            }
            Ok(None) => return,
            Err(e) => {
                failures.note(&fuse_backend_rs::Error::InvalidMessage(session_error(e)));
                return;
            }
        }
    }
}

/// The mount and its workers: dropping it unmounts, whatever failed before.
struct Mount {
    session: FuseSession,
    workers: Vec<JoinHandle<()>>,
}

impl Mount {
    /// Wakes the workers, unmounts, then waits for them; unmounting first leaves no mount
    /// behind even if a worker never returns.
    fn stop(&mut self) -> io::Result<()> {
        let woken = self.session.wake().map_err(session_error);
        let unmounted = self.session.umount().map_err(session_error);
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        woken.and(unmounted)
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn run(args: &Args) -> io::Result<()> {
    let fs = args.filesystem()?;
    let init_flags = Arc::new(AtomicU64::new(0));
    let server = Arc::new(Server::new(Layer {
        fs: fs.clone(),
        keep_cache: args.keep_cache,
        init_flags: init_flags.clone(),
    }));
    let failures = Arc::new(Failures::default());
    let mut session =
        FuseSession::new(&args.mount, "urd-spike", "fbr", true).map_err(session_error)?;
    // fuse-backend-rs asks for allow_other unless told not to, which fusermount3 refuses
    // to an unprivileged user without user_allow_other in /etc/fuse.conf.
    session.set_allow_other(false);
    session.mount().map_err(session_error)?;
    let mut mount = Mount {
        session,
        workers: Vec::new(),
    };
    for i in 0..args.threads {
        let channel = mount.session.new_channel().map_err(session_error)?;
        let (server, failures) = (server.clone(), failures.clone());
        let worker = thread::Builder::new()
            .name(format!("fbr-{i}"))
            .spawn(move || work(&server, channel, &failures))?;
        mount.workers.push(worker);
    }
    let device = mount
        .session
        .get_fuse_file()
        .ok_or_else(|| io::Error::other("no fuse device"))?
        .as_fd();
    let cache = Cache {
        server: &server,
        device,
    };
    let ready = format!(
        "layer=fbr threads={} passthrough_wanted={} pt_supported=0",
        args.threads, args.passthrough
    );
    let answered = control::serve(&fs, &cache, &ready, &|| {
        let first = failures
            .first
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| "-".into());
        format!(
            "pt_supported=0 init_flags={:#x} reply_errors={} reply_error={}",
            init_flags.load(Ordering::Relaxed),
            failures.count.load(Ordering::Relaxed),
            first.replace(' ', "_")
        )
    });
    let stopped = mount.stop();
    answered?;
    stopped
}

fn main() -> ExitCode {
    let args = match Args::parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("spike-fbr: {e}");
            return ExitCode::from(2);
        }
    };
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("spike-fbr: {e}");
            ExitCode::FAILURE
        }
    }
}
