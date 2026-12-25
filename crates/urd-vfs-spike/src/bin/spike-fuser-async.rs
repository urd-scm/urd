//! The core mounted with `fuser`'s async API: every request runs as a task of a
//! multi-thread tokio runtime (`AsyncAdapter::with_runtime`), as a daemon whose core awaits
//! fetches would serve them. The session threads only read requests and spawn tasks.

use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::asynchronous::{
    AsyncAdapter, AsyncFilesystem, AttrResponse, DirEntList, DirEntListBuilder, EntryResponse,
    OpenResponse, ReadResponse, RequestContext, Result,
};
use fuser::{
    BackingId, Config, Errno, FileAttr, FileHandle, FileType, FopenFlags, Forget, Generation,
    INodeNo, InitFlags, KernelConfig, LockOwner, MountOption, Notifier, OpenFlags, Session,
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
    backing: Mutex<std::collections::HashMap<u64, BackingId>>,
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
    let t = SystemTime::UNIX_EPOCH;
    FileAttr {
        ino: INodeNo(0),
        size: 0,
        blocks: 0,
        atime: t,
        mtime: t,
        ctime: t,
        crtime: t,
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

impl AsyncFilesystem for Layer {
    async fn init(&self, config: &mut KernelConfig) -> io::Result<()> {
        // Parallel lookups and listings in one directory, as every layer here asks.
        let _ = config.add_capabilities(InitFlags::FUSE_PARALLEL_DIROPS);
        if self.pt.wanted
            && config.add_capabilities(InitFlags::FUSE_PASSTHROUGH).is_ok()
            && config.set_max_stack_depth(1).is_ok()
        {
            self.pt.negotiated.store(1, Ordering::Relaxed);
        }
        Ok(())
    }

    async fn lookup(
        &self,
        _context: &RequestContext,
        parent: INodeNo,
        name: &OsStr,
    ) -> Result<EntryResponse> {
        match self.fs.lookup(parent.0, name) {
            Ok(Lookup::Found {
                attr,
                entry_ttl,
                attr_ttl,
            }) => Ok(EntryResponse::new(attr_ttl, entry_ttl, fattr(&attr), Generation(0))),
            Ok(Lookup::Missing { ttl }) => {
                Ok(EntryResponse::new(ttl, ttl, negative(), Generation(0)))
            }
            Err(e) => Err(Errno::from_i32(e)),
        }
    }

    async fn forget(&self, forgets: &[Forget]) {
        for f in forgets {
            self.fs.forget(f.ino().0, f.nlookup());
        }
    }

    async fn getattr(
        &self,
        _context: &RequestContext,
        ino: INodeNo,
        _fh: Option<FileHandle>,
    ) -> Result<AttrResponse> {
        let (attr, ttl) = self.fs.getattr(ino.0).map_err(Errno::from_i32)?;
        Ok(AttrResponse::new(ttl, fattr(&attr)))
    }

    async fn readlink(&self, _context: &RequestContext, ino: INodeNo) -> Result<PathBuf> {
        let target = self.fs.readlink(ino.0).map_err(Errno::from_i32)?;
        Ok(PathBuf::from(OsStr::from_bytes(&target)))
    }

    async fn open(
        &self,
        context: &RequestContext,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
    ) -> Result<OpenResponse> {
        let opened = self.fs.open(ino.0, flags.0).map_err(Errno::from_i32)?;
        let mut fopen = FopenFlags::empty();
        if opened.keep_cache {
            fopen |= FopenFlags::FOPEN_KEEP_CACHE;
        }
        if self.pt.negotiated.load(Ordering::Relaxed) == 1 {
            match context.open_backing(&*opened.backing) {
                Ok(id) => {
                    self.pt.opened.fetch_add(1, Ordering::Relaxed);
                    let response = OpenResponse::passthrough(FileHandle(opened.fh), fopen, &id);
                    self.backing
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(opened.fh, id);
                    return Ok(response);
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
        Ok(OpenResponse::new(FileHandle(opened.fh), fopen))
    }

    async fn release(
        &self,
        ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
    ) -> Result<()> {
        self.backing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&fh.0);
        self.fs.release(ino.0, fh.0);
        Ok(())
    }

    async fn read(
        &self,
        _context: &RequestContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
    ) -> Result<ReadResponse> {
        let data = self.fs.read(ino.0, fh.0, offset, size).map_err(Errno::from_i32)?;
        Ok(ReadResponse::new(data))
    }

    async fn opendir(
        &self,
        _context: &RequestContext,
        ino: INodeNo,
        _flags: OpenFlags,
    ) -> Result<OpenResponse> {
        self.fs.opendir(ino.0).map_err(Errno::from_i32)?;
        let flags = if self.keep_cache {
            FopenFlags::FOPEN_CACHE_DIR | FopenFlags::FOPEN_KEEP_CACHE
        } else {
            FopenFlags::empty()
        };
        Ok(OpenResponse::new(FileHandle(0), flags))
    }

    async fn readdir(
        &self,
        _context: &RequestContext,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut builder: DirEntListBuilder,
    ) -> Result<DirEntList> {
        self.fs
            .readdir(ino.0, offset, &mut |e| {
                builder
                    .add(e.next, &*e.name, INodeNo(e.ino), file_type(e.kind))
                    .is_ok()
            })
            .map_err(Errno::from_i32)?;
        Ok(builder.build())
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
        backing: Mutex::new(std::collections::HashMap::new()),
        keep_cache: args.keep_cache,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(args.threads)
        .enable_all()
        .build()?;
    let adapter = AsyncAdapter::with_runtime(layer, runtime.handle().clone());
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName("urd-spike".into()),
        MountOption::Subtype("fuser-async".into()),
        MountOption::RO,
        // The kernel checks permissions from the attributes, as fuse-backend-rs always has
        // it do.
        MountOption::DefaultPermissions,
    ];
    // Session threads only read and spawn; the runtime's workers serve.
    config.n_threads = Some(args.threads.min(2));
    config.clone_fd = true;
    let session = Session::new(adapter, &args.mount, &config)?;
    let background = session.spawn()?;
    let cache = Cache(background.notifier());
    let ready = format!(
        "layer=fuser-async workers={} passthrough_wanted={}",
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
    drop(runtime);
    served?;
    unmounted
}

fn main() -> ExitCode {
    let args = match Args::parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("spike-fuser-async: {e}");
            return ExitCode::from(2);
        }
    };
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("spike-fuser-async: {e}");
            ExitCode::FAILURE
        }
    }
}
