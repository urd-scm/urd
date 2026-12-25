//! The core mounted with `fuser`: its synchronous `Filesystem` trait on its own session
//! threads, `BackingId` for passthrough, `Notifier` for invalidation.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    BackingId, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, InitFlags, KernelConfig, MountOption, Notifier, OpenFlags, ReplyAttr, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, Request, Session,
};
use urd_vfs_spike::api::{Attr, Kind, KernelCache, Lookup, RequestFs};
use urd_vfs_spike::control::{self, Args};
use urd_vfs_spike::core::SpikeFs;

#[derive(Default)]
struct Passthrough {
    wanted: bool,
    negotiated: AtomicU64,
    opened: AtomicU64,
    refused: AtomicU64,
    first_error: Mutex<Option<String>>,
}

struct Layer {
    fs: Arc<SpikeFs>,
    pt: Arc<Passthrough>,
    backing: Mutex<HashMap<u64, BackingId>>,
    keep_cache: bool,
}

fn file_type(kind: Kind) -> FileType {
    match kind {
        Kind::Dir => FileType::Directory,
        Kind::File | Kind::Exec => FileType::RegularFile,
        Kind::Symlink => FileType::Symlink,
    }
}

fn fattr(a: &Attr) -> FileAttr {
    let t = UNIX_EPOCH + Duration::from_secs(u64::try_from(a.time).unwrap_or(0));
    FileAttr {
        ino: INodeNo(a.ino),
        size: a.size,
        blocks: a.blocks(),
        atime: t,
        mtime: t,
        ctime: t,
        crtime: t,
        kind: file_type(a.kind),
        perm: a.kind.perm(),
        nlink: a.nlink(),
        uid: a.uid,
        gid: a.gid,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

fn negative() -> FileAttr {
    FileAttr {
        ino: INodeNo(0),
        size: 0,
        blocks: 0,
        atime: SystemTime::UNIX_EPOCH,
        mtime: SystemTime::UNIX_EPOCH,
        ctime: SystemTime::UNIX_EPOCH,
        crtime: SystemTime::UNIX_EPOCH,
        kind: FileType::RegularFile,
        perm: 0,
        nlink: 0,
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

impl Filesystem for Layer {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        // Parallel lookups and listings in one directory, as every layer here asks.
        let _ = config.add_capabilities(InitFlags::FUSE_PARALLEL_DIROPS);
        if self.pt.wanted {
            let added = config.add_capabilities(InitFlags::FUSE_PASSTHROUGH).is_ok();
            let depth = config.set_max_stack_depth(1).is_ok();
            if added && depth {
                self.pt.negotiated.store(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        match self.fs.lookup(parent.0, name) {
            Ok(Lookup::Found {
                attr,
                entry_ttl,
                attr_ttl,
            }) => reply.entry_with_ttls(&attr_ttl, &entry_ttl, &fattr(&attr), Generation(0)),
            Ok(Lookup::Missing { ttl }) => reply.entry(&ttl, &negative(), Generation(0)),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        self.fs.forget(ino.0, nlookup);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.fs.getattr(ino.0) {
            Ok((attr, ttl)) => reply.attr(&ttl, &fattr(&attr)),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.fs.readlink(ino.0) {
            Ok(target) => reply.data(&target),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        let opened = match self.fs.open(ino.0, flags.0) {
            Ok(o) => o,
            Err(e) => return reply.error(Errno::from_i32(e)),
        };
        let mut fopen = FopenFlags::empty();
        if opened.keep_cache {
            fopen |= FopenFlags::FOPEN_KEEP_CACHE;
        }
        if self.pt.negotiated.load(Ordering::Relaxed) == 1 {
            match reply.open_backing(&*opened.backing) {
                Ok(id) => {
                    self.pt.opened.fetch_add(1, Ordering::Relaxed);
                    reply.opened_passthrough(FileHandle(opened.fh), fopen, &id);
                    self.backing
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(opened.fh, id);
                    return;
                }
                Err(e) => {
                    self.pt.refused.fetch_add(1, Ordering::Relaxed);
                    let mut first = self
                        .pt
                        .first_error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if first.is_none() {
                        *first = Some(e.to_string());
                    }
                }
            }
        }
        reply.opened(FileHandle(opened.fh), fopen);
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        reply: ReplyData,
    ) {
        match self.fs.read(ino.0, fh.0, offset, size) {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn release(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.backing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&fh.0);
        self.fs.release(ino.0, fh.0);
        reply.ok();
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        match self.fs.opendir(ino.0) {
            Ok(()) => {
                let flags = if self.keep_cache {
                    FopenFlags::FOPEN_CACHE_DIR | FopenFlags::FOPEN_KEEP_CACHE
                } else {
                    FopenFlags::empty()
                };
                reply.opened(FileHandle(0), flags);
            }
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let r = self.fs.readdir(ino.0, offset, &mut |e| {
            // `add` says whether the buffer is full.
            !reply.add(INodeNo(e.ino), e.next, file_type(e.kind), &*e.name)
        });
        match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }
}

struct Cache(Notifier);

impl KernelCache for Cache {
    fn invalidate_entry(&self, parent: u64, name: &OsStr) -> io::Result<()> {
        self.0.inval_entry(INodeNo(parent), name)
    }

    fn invalidate_inode(&self, ino: u64) -> io::Result<()> {
        self.0.inval_inode(INodeNo(ino), 0, 0)
    }

    fn increment_epoch(&self) -> io::Result<bool> {
        match self.0.inc_epoch() {
            Ok(()) => Ok(true),
            Err(e) if e.raw_os_error() == Some(libc::ENOTSUP) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

fn run(args: &Args) -> io::Result<()> {
    let fs = args.filesystem()?;
    let pt = Arc::new(Passthrough {
        wanted: args.passthrough,
        ..Passthrough::default()
    });
    let layer = Layer {
        fs: fs.clone(),
        pt: pt.clone(),
        backing: Mutex::new(HashMap::new()),
        keep_cache: args.keep_cache,
    };
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName("urd-spike".into()),
        MountOption::Subtype("fuser".into()),
        MountOption::RO,
        // The kernel checks permissions from the attributes, as fuse-backend-rs always has
        // it do.
        MountOption::DefaultPermissions,
    ];
    config.n_threads = Some(args.threads);
    config.clone_fd = true;
    let session = Session::new(layer, &args.mount, &config)?;
    let background = session.spawn()?;
    let cache = Cache(background.notifier());
    let ready = format!(
        "layer=fuser threads={} passthrough_wanted={}",
        args.threads, args.passthrough
    );
    let served = control::serve(&fs, &cache, &ready, &|| {
        let first = pt
            .first_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| "-".into());
        format!(
            "pt_negotiated={} pt_opened={} pt_refused={} pt_error={}",
            pt.negotiated.load(Ordering::Relaxed),
            pt.opened.load(Ordering::Relaxed),
            pt.refused.load(Ordering::Relaxed),
            first.replace(' ', "_")
        )
    });
    let unmounted = background.umount_and_join();
    served?;
    unmounted
}

fn main() -> ExitCode {
    let args = match Args::parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("spike-fuser: {e}");
            return ExitCode::from(2);
        }
    };
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("spike-fuser: {e}");
            ExitCode::FAILURE
        }
    }
}

