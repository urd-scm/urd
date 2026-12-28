//! The adapter: FUSE's requests ([`urd_fuse::Filesystem`]) answered by a workspace's core
//! ([`urd_vfs::RequestFs`]).
//!
//! # Inline first
//!
//! Each request becomes a call of the core, polled once, on the worker thread that read it,
//! with a waker that does nothing: a call that needs nothing fetched completes on that poll,
//! and is answered at once (the fast path: a lookup, a `getattr`, a read of a file whose
//! content is cached). A call that waits for a fetch, or for the disk, is handed to the
//! daemon's runtime as it is, and answered from there once it completes. The worker reads
//! the next request meanwhile.
//!
//! # References
//!
//! The core counts a lookup for each entry it gives by name. The kernel holds one only if it
//! took the answer ([`Delivery::Delivered`]): for an answer it didn't take, the adapter gives
//! the lookups back at once, and FORGET gives back the others.
//!
//! # What the kernel keeps
//!
//! An entry or attributes of an inode that holds no change are the base's, which never
//! change under a mount: the kernel keeps them [`LONG_TTL`]. Those of a changed inode it
//! keeps [`SHORT_TTL`]. What a change the kernel didn't make leaves stale, the core names
//! ([`Vfs::take_invalidations`]): [`Invalidator::send`] tells the kernel to drop each. The
//! targets of links it keeps until their inodes are dropped.
//!
//! The entry of the link of a redirected path it keeps not at all: each walk through the
//! link asks for it, and its folder, if it was removed behind the mount, is made again then,
//! before the kernel follows the link to it. The kernel keeps its target, which never
//! changes, as any link's: telling it to drop that after each read of the link instead
//! would race with the next follow.
//!
//! # What the mount adds
//!
//! - `.` and `..` in each listing.
//! - At the top, `.urd`, a read-only folder that holds one file, `mount`, which tells the
//!   command line which workspace of which daemon the mount is. It hides any entry of that
//!   name in the base, as a working copy's own folder does.
//! - The folders of the regions the user doesn't read are left out: not listed, not found,
//!   and no entry may be outcome in their place.
//! - The redirected paths are links to folders on the local disk, whatever the core holds
//!   there (see [`super::redirect`]): listed first after `.` and `..` (and `.urd`), in the
//!   order of their names, in place of any entry of the core of the same name. A path
//!   redirected as a bind is an empty folder instead, read-only, on which the helper binds
//!   the folder.
//!
//! # Passthrough
//!
//! On a mount the privileged helper made, the opens to read of large files are passed
//! through to the files that hold their content (see [`super::passthrough`]): the kernel
//! reads those itself, and the daemon sees no READ. Opens to write, and truncations, of a
//! file while opens of it are passed through are refused with `ETXTBSY`.
//!
//! # Root in the mount
//!
//! A mount root may enter (`allow_root`) is one every user's process may reach: the adapter
//! refuses each request of a user who is neither the daemon's nor root with `EACCES`, and
//! shows no permission to the group or to others, so that the kernel refuses them too
//! what it kept of the mount.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::future::Future;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context as TaskContext, Poll, Waker};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustix::fs::OFlags;
use tokio::runtime::Handle;
use urd_env::{Env, FileOf, Fs as _};
use urd_fuse::reply::{
    Attr as FuseAttr, Delivery, Entry as FuseEntry, FileType, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite,
    Statfs,
};
use urd_fuse::request::{
    Create, Flush, Forgets, Fsync, Mkdir, Mknod, Open, Read, Release, Rename, SetAttr as FuseSet,
    TimeOrNow, Timestamp, Write,
};
use urd_fuse::{BackingId, Connection, Context, Errno as FuseErrno, Filesystem};
use urd_vfs::{
    Attr, DirEntry, Entry, Errno, Invalidation, Kind, OpenFlags, Opened, Overlay, ROOT,
    RenameFlags, RequestFs, SetAttr, Source, TimeSet, Vfs,
};

use super::passthrough::{Decision, Passthrough};
use super::redirect::{self, Link, Redirections, is_link_ino};

/// How long the kernel keeps the entry and the attributes of an inode that holds no
/// change: the base's never change under a mount, and a move of the base names what it
/// makes stale.
pub const LONG_TTL: Duration = Duration::from_hours(1);

/// How long the kernel keeps the entry and the attributes of a changed inode, and the
/// absence of a name.
pub const SHORT_TTL: Duration = Duration::from_secs(1);

/// The node id of `.urd`, at the top: far above any number the core gives, which counts up
/// from 1.
pub const URD_DIR_INO: u64 = u64::MAX - 1;

/// The node id of `.urd/mount`.
pub const URD_FILE_INO: u64 = u64::MAX - 2;

/// The name of the mount's own folder, at its top.
pub const URD_DIR_NAME: &str = ".urd";

/// The name of the file in it that tells which workspace the mount is.
pub const URD_FILE_NAME: &str = "mount";

/// The `EILSEQ` of Linux, which `urd_fuse::Errno` doesn't name.
const EILSEQ: FuseErrno = FuseErrno::from_raw(84);

/// What the adapter counts, for a check or a diagnosis.
#[derive(Debug, Default)]
pub struct Stats {
    /// The calls answered on the first poll, on the worker that read them.
    pub inline: AtomicU64,
    /// The calls that waited, answered from a task.
    pub later: AtomicU64,
    /// The answers that handed the kernel references it didn't take.
    pub lost: AtomicU64,
    /// The notifications sent to drop what the kernel kept.
    pub invalidations: AtomicU64,
    /// The READs the daemon served: none for an open passed through.
    pub reads: AtomicU64,
    /// The requests refused for their user, on a mount root may enter.
    pub refused_users: AtomicU64,
}

/// The folders left out of a mount: for each directory, by inode number, the names of its
/// entries that are not shown.
pub type Hidden = BTreeMap<u64, BTreeSet<Vec<u8>>>;

/// A workspace's core, served to the kernel.
pub struct Adapter<E: Env, S: Source, O: Overlay<File = FileOf<E>>> {
    env: E,
    vfs: Arc<Vfs<E, S, O>>,
    runtime: Handle,
    /// The bytes of `.urd/mount`, if the mount shows `.urd`.
    urd: Option<Arc<[u8]>>,
    hidden: Arc<Hidden>,
    /// The owner of every inode: the daemon's user.
    uid: u32,
    gid: u32,
    stats: Arc<Stats>,
    /// The time shown for `.urd`.
    outcome: SystemTime,
    /// The files of the base its handles hold open.
    holds: Arc<Holds>,
    /// The paths shown as links to folders on the local disk.
    redirections: Arc<Redirections>,
    /// The opens passed through, on a mount the helper made.
    passthrough: Option<Arc<Passthrough>>,
    /// Whether root may enter the mount: every other user but the daemon's is refused.
    allow_root: bool,
}

/// The `ETXTBSY` of Linux: an open to write of a file whose opens are passed through.
const ETXTBSY: FuseErrno = FuseErrno::from_raw(26);

/// The files of the base that handles hold open, each as the path of its content in the
/// workspace's cache, told to whom keeps them: none told if no one does.
#[derive(Default)]
struct Holds {
    held: Option<Arc<crate::room::Held>>,
    handles: Mutex<BTreeMap<u64, PathBuf>>,
}

impl Holds {
    /// The handle of `opened` is open: told if it reads a content of the base from the
    /// cache.
    fn opened(&self, opened: &Opened) {
        let Some(held) = &self.held else {
            return;
        };
        if let (true, Some(path)) = (opened.keep_cache, &opened.backing) {
            held.open(path);
            self.handles().insert(opened.fh, path.clone());
        }
    }

    /// The handle `fh` is closed.
    fn released(&self, fh: u64) {
        let path = self.handles().remove(&fh);
        if let (Some(held), Some(path)) = (&self.held, path) {
            held.close(&path);
        }
    }

    fn handles(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, PathBuf>> {
        self.handles.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Holds {
    /// The handles still open when the mount ends close with it.
    fn drop(&mut self) {
        let handles = std::mem::take(&mut *self.handles());
        if let Some(held) = &self.held {
            for path in handles.values() {
                held.close(path);
            }
        }
    }
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Adapter<E, S, O> {
    /// The adapter of `vfs`, in `env`, whose calls that wait run on `runtime`; it shows
    /// `.urd` with `urd` in its file `mount` if given, and leaves out the folders of
    /// `hidden`.
    pub fn new(
        env: &E,
        vfs: Arc<Vfs<E, S, O>>,
        runtime: Handle,
        urd: Option<Vec<u8>>,
        hidden: Hidden,
    ) -> Self {
        let outcome = env.now();
        Self {
            env: env.clone(),
            vfs,
            runtime,
            urd: urd.map(Into::into),
            hidden: Arc::new(hidden),
            uid: rustix::process::getuid().as_raw(),
            gid: rustix::process::getgid().as_raw(),
            stats: Arc::new(Stats::default()),
            outcome,
            holds: Arc::default(),
            redirections: Arc::new(Redirections::new(Path::new(""), outcome)),
            passthrough: None,
            allow_root: false,
        }
    }

    /// The adapter, passing opens through as `passthrough` decides.
    #[must_use]
    pub fn with_passthrough(mut self, passthrough: Option<Arc<Passthrough>>) -> Self {
        self.passthrough = passthrough;
        self
    }

    /// The adapter of a mount root may enter if `allow_root`: it refuses every other user
    /// but the daemon's.
    #[must_use]
    pub fn allowing_root(mut self, allow_root: bool) -> Self {
        self.allow_root = allow_root;
        self
    }

    /// The adapter, showing the paths of `redirections` as links to their folders.
    #[must_use]
    pub fn with_redirections(mut self, redirections: Arc<Redirections>) -> Self {
        self.redirections = redirections;
        self
    }

    /// The adapter, telling `held` of each file of the base its handles open and close.
    #[must_use]
    pub fn with_held(mut self, held: Option<Arc<crate::room::Held>>) -> Self {
        self.holds = Arc::new(Holds {
            held,
            handles: Mutex::default(),
        });
        self
    }

    /// What the adapter counts.
    pub fn stats(&self) -> Arc<Stats> {
        Arc::clone(&self.stats)
    }

    /// Runs `call`: polled once here, answered by `answer` at once if it completed, else
    /// handed to the runtime and answered there.
    fn drive<T, F>(&self, call: F, answer: impl FnOnce(T) + Send + 'static)
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        // A call may start blocking work or timers on its first poll: it needs the runtime.
        let _entered = self.runtime.enter();
        let mut call = Box::pin(call);
        let mut context = TaskContext::from_waker(Waker::noop());
        match call.as_mut().poll(&mut context) {
            Poll::Ready(value) => {
                self.stats.inline.fetch_add(1, Ordering::Relaxed);
                answer(value);
            }
            Poll::Pending => {
                self.stats.later.fetch_add(1, Ordering::Relaxed);
                self.runtime.spawn(async move { answer(call.await) });
            }
        }
    }

    /// Whether the mount shows `.urd`, and `parent`'s entry `name` is it.
    fn is_urd(&self, parent: u64, name: &[u8]) -> bool {
        self.urd.is_some() && parent == ROOT && name == URD_DIR_NAME.as_bytes()
    }

    /// Whether `parent`'s entry `name` is left out of the mount.
    fn is_hidden(&self, parent: u64, name: &[u8]) -> bool {
        self.hidden
            .get(&parent)
            .is_some_and(|names| names.contains(name))
    }

    /// Whether `ino` is a node the mount adds: `.urd`, its file, or a link of a redirected
    /// path.
    fn is_synthetic(ino: u64) -> bool {
        ino == URD_DIR_INO || ino == URD_FILE_INO || is_link_ino(ino)
    }

    fn tools(&self) -> Tools {
        Tools {
            uid: self.uid,
            gid: self.gid,
            stats: Arc::clone(&self.stats),
            made: self.redirections.made(),
            mask: self.mask(),
        }
    }

    /// Whether the link of node id `ino` is shown as a folder the helper binds.
    fn bound(&self, ino: u64) -> bool {
        self.redirections.by_ino(ino).is_some_and(|link| link.bound)
    }

    /// The permissions shown: none to the group or to others on a mount root may enter.
    fn mask(&self) -> u32 {
        if self.allow_root { !0o077 } else { !0 }
    }

    /// Whether `parent`'s entry `name` is a redirected path: `Ok` with its link if it is
    /// one at the top; else the links below the top of that name, one of which it is if
    /// its folder is at their folder's path (see [`redirect::the_one_in`]).
    fn redirected(&self, parent: u64, name: &[u8]) -> Result<Link, Vec<Link>> {
        if parent == ROOT {
            self.redirections.at_top(name).ok_or_else(Vec::new)
        } else {
            Err(self.redirections.named_below(name))
        }
    }

    fn urd_attr(&self, ino: u64) -> FuseAttr {
        let (mode, size, nlink) = if ino == URD_DIR_INO {
            (libc_mode(Kind::Dir) | 0o555, 0, 2)
        } else {
            let len = self.urd.as_ref().map_or(0, |bytes| bytes.len() as u64);
            (libc_mode(Kind::File) | 0o444, len, 1)
        };
        let time = timestamp(self.outcome);
        FuseAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: time,
            mtime: time,
            ctime: time,
            mode: mode & self.mask(),
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: BLOCK_SIZE,
            flags: 0,
        }
    }

    fn urd_entry(&self, ino: u64) -> FuseEntry {
        FuseEntry {
            ino,
            generation: 0,
            attr: self.urd_attr(ino),
            entry_ttl: LONG_TTL,
            attr_ttl: LONG_TTL,
        }
    }

    /// The links of the redirected paths in the folder `ino`, if they are known without
    /// looking up the paths of their folders: those at the top, or none if no link is below
    /// the top.
    fn links_known(&self, ino: u64) -> Option<Vec<Link>> {
        if ino == ROOT {
            Some(self.redirections.top_links())
        } else if self.redirections.any_below() {
            None
        } else {
            Some(Vec::new())
        }
    }

    /// How many entries a listing of `ino` starts with that the core doesn't give, before
    /// the links of redirected paths: `.`, `..`, and `.urd` at the top.
    fn added(&self, ino: u64) -> u64 {
        if ino == ROOT && self.urd.is_some() {
            3
        } else {
            2
        }
    }
}

/// `RENAME_NOREPLACE`.
const NOREPLACE: u32 = 1;

/// `RENAME_EXCHANGE`.
const EXCHANGE: u32 = 2;

/// The size of a block, as `stat` shows it.
const BLOCK_SIZE: u32 = 4096;

/// What an answer from a task needs of the adapter.
#[derive(Clone)]
struct Tools {
    uid: u32,
    gid: u32,
    stats: Arc<Stats>,
    /// The time the links of redirected paths show.
    made: SystemTime,
    /// The permission bits shown (see [`Adapter::mask`]).
    mask: u32,
}

impl Tools {
    fn attr(&self, attr: &Attr) -> FuseAttr {
        FuseAttr {
            ino: attr.ino,
            size: attr.size,
            blocks: attr.size.div_ceil(512),
            atime: timestamp(attr.atime),
            mtime: timestamp(attr.mtime),
            ctime: timestamp(attr.ctime),
            mode: (libc_mode(attr.kind) | u32::from(attr.perm)) & self.mask,
            nlink: attr.nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: BLOCK_SIZE,
            flags: 0,
        }
    }

    fn entry(&self, entry: &Entry, changed: bool) -> FuseEntry {
        let ttl = ttl(changed);
        FuseEntry {
            ino: entry.attr.ino,
            generation: entry.generation,
            attr: self.attr(&entry.attr),
            entry_ttl: ttl,
            attr_ttl: ttl,
        }
    }

    /// The attributes of the link of a redirected path: the daemon's user's, as every
    /// node's.
    fn link_attr(&self, link: &Link) -> FuseAttr {
        // A bound one is an empty folder, on which the helper binds the folder.
        let size = if link.bound {
            0
        } else {
            link.target().len() as u64
        };
        let time = timestamp(self.made);
        FuseAttr {
            ino: link.ino,
            size,
            blocks: size.div_ceil(512),
            atime: time,
            mtime: time,
            ctime: time,
            mode: if link.bound {
                (libc_mode(Kind::Dir) | 0o755) & self.mask
            } else {
                libc_mode(Kind::Symlink) | 0o777
            },
            nlink: if link.bound { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: BLOCK_SIZE,
            flags: 0,
        }
    }

    /// The entry of the link of a redirected path: never kept, so that each walk through
    /// the link looks it up, which makes its folder again if it went (see [`made_again`]).
    /// Its attributes are kept long at the top, where it goes only when the daemon says;
    /// below, briefly, as a move of a folder above takes it away.
    fn link_entry(&self, link: &Link) -> FuseEntry {
        // A bound one is kept: the kernel would detach a bind from an entry it dropped.
        FuseEntry {
            ino: link.ino,
            generation: 0,
            attr: self.link_attr(link),
            entry_ttl: if link.bound { LONG_TTL } else { Duration::ZERO },
            attr_ttl: if link.at_top() || link.bound {
                LONG_TTL
            } else {
                SHORT_TTL
            },
        }
    }

    /// Notes an answer the kernel didn't take.
    fn lost(&self, delivery: Delivery) -> bool {
        let lost = delivery == Delivery::Lost;
        if lost {
            self.stats.lost.fetch_add(1, Ordering::Relaxed);
        }
        lost
    }
}

/// How long the kernel keeps what it was given of an inode, changed or not.
fn ttl(changed: bool) -> Duration {
    if changed { SHORT_TTL } else { LONG_TTL }
}

/// The type bits of `kind`.
fn libc_mode(kind: Kind) -> u32 {
    match kind {
        Kind::File => 0o100_000,
        Kind::Dir => 0o040_000,
        Kind::Symlink => 0o120_000,
    }
}

fn file_type(kind: Kind) -> FileType {
    match kind {
        Kind::File => FileType::RegularFile,
        Kind::Dir => FileType::Directory,
        Kind::Symlink => FileType::Symlink,
    }
}

/// `time` as the kernel takes it.
fn timestamp(time: SystemTime) -> Timestamp {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => Timestamp {
            secs: i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
            nanos: after.subsec_nanos(),
        },
        Err(before) => {
            let before = before.duration();
            let secs = i64::try_from(before.as_secs()).unwrap_or(i64::MAX);
            if before.subsec_nanos() == 0 {
                Timestamp {
                    secs: -secs,
                    nanos: 0,
                }
            } else {
                Timestamp {
                    secs: -secs - 1,
                    nanos: 1_000_000_000 - before.subsec_nanos(),
                }
            }
        }
    }
}

/// The time the kernel gives, as the core takes it.
fn system_time(time: Timestamp) -> SystemTime {
    let nanos = Duration::from_nanos(u64::from(time.nanos));
    match u64::try_from(time.secs) {
        Ok(secs) => UNIX_EPOCH + Duration::from_secs(secs) + nanos,
        Err(_) => UNIX_EPOCH - Duration::from_secs(time.secs.unsigned_abs()) + nanos,
    }
}

fn time_set(time: TimeOrNow) -> TimeSet {
    match time {
        TimeOrNow::Now => TimeSet::Now,
        TimeOrNow::Time(time) => TimeSet::At(system_time(time)),
    }
}

/// The error of the kernel for the core's.
pub fn errno(error: Errno) -> FuseErrno {
    match error {
        Errno::Perm => FuseErrno::EPERM,
        Errno::NoEnt => FuseErrno::ENOENT,
        Errno::BadF => FuseErrno::EBADF,
        Errno::Exist => FuseErrno::EEXIST,
        Errno::NotDir => FuseErrno::ENOTDIR,
        Errno::IsDir => FuseErrno::EISDIR,
        Errno::Inval => FuseErrno::EINVAL,
        Errno::FBig => FuseErrno::EFBIG,
        Errno::NoSpc => FuseErrno::ENOSPC,
        Errno::NameTooLong => FuseErrno::ENAMETOOLONG,
        Errno::NotEmpty => FuseErrno::ENOTEMPTY,
        Errno::Loop => FuseErrno::ELOOP,
        Errno::Stale => FuseErrno::ESTALE,
        Errno::IlSeq => EILSEQ,
        Errno::NotSup => FuseErrno::EOPNOTSUPP,
        _ => FuseErrno::EIO,
    }
}

/// The flags of an open, as the core takes them.
fn open_flags(flags: u32, exclusive: bool) -> OpenFlags {
    let flags = OFlags::from_bits_retain(flags);
    let access = flags & OFlags::RWMODE;
    OpenFlags {
        read: access == OFlags::RDONLY || access == OFlags::RDWR,
        write: access == OFlags::WRONLY || access == OFlags::RDWR,
        append: flags.contains(OFlags::APPEND),
        truncate: flags.contains(OFlags::TRUNC),
        exclusive,
    }
}

/// The flags of the answer to an open: the kernel keeps the pages it cached of a file
/// whose content is still the base's.
fn fopen(opened: &Opened) -> u32 {
    if opened.keep_cache {
        urd_fuse::abi::fopen::KEEP_CACHE
    } else {
        0
    }
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Filesystem for Adapter<E, S, O> {
    fn lookup(&self, _ctx: &Context<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let name = name.as_bytes();
        if self.is_urd(parent, name) {
            let _ = reply.entry(&self.urd_entry(URD_DIR_INO));
            return;
        }
        if parent == URD_DIR_INO {
            if name == URD_FILE_NAME.as_bytes() {
                let _ = reply.entry(&self.urd_entry(URD_FILE_INO));
            } else if name == b"." {
                let _ = reply.entry(&self.urd_entry(URD_DIR_INO));
            } else {
                reply.negative(LONG_TTL);
            }
            return;
        }
        if parent == URD_FILE_INO {
            return reply.error(FuseErrno::ENOTDIR);
        }
        if self.is_hidden(parent, name) {
            return reply.negative(SHORT_TTL);
        }
        let below = match self.redirected(parent, name) {
            Ok(link) => {
                made_again(self.env.fs(), &link);
                let _ = reply.entry(&self.tools().link_entry(&link));
                return;
            }
            Err(below) => below,
        };
        let vfs = Arc::clone(&self.vfs);
        let tools = self.tools();
        let name = name.to_vec();
        let fs = self.env.fs().clone();
        self.drive(
            async move {
                if !below.is_empty()
                    && let Some(link) = redirect::the_one_in(&vfs, parent, below).await
                {
                    return (vfs, Err(link));
                }
                let found = vfs.lookup(parent, &name).await;
                (vfs, Ok(found))
            },
            move |(vfs, found)| match found {
                Err(link) => {
                    made_again(&fs, &link);
                    // The link counts no lookup: the kernel's FORGET of it is not passed on.
                    let _ = reply.entry(&tools.link_entry(&link));
                }
                Ok(Ok(entry)) => {
                    let ino = entry.attr.ino;
                    let delivery = reply.entry(&tools.entry(&entry, vfs.is_changed(ino)));
                    if tools.lost(delivery) {
                        vfs.forget(ino, 1);
                    }
                }
                Ok(Err(Errno::NoEnt)) => reply.negative(SHORT_TTL),
                Ok(Err(error)) => reply.error(errno(error)),
            },
        );
    }

    fn forget(&self, _ctx: &Context<'_>, ino: u64, nlookup: u64) {
        if !Self::is_synthetic(ino) {
            self.vfs.forget(ino, nlookup);
            if let Some(passthrough) = &self.passthrough {
                passthrough.forgotten(ino);
            }
        }
    }

    fn batch_forget(&self, _ctx: &Context<'_>, nodes: Forgets<'_>) {
        for (ino, nlookup) in nodes {
            if !Self::is_synthetic(ino) {
                self.vfs.forget(ino, nlookup);
                if let Some(passthrough) = &self.passthrough {
                    passthrough.forgotten(ino);
                }
            }
        }
    }

    fn admits(&self, ctx: &Context<'_>) -> bool {
        if !self.allow_root || ctx.uid == self.uid || ctx.uid == 0 {
            return true;
        }
        self.stats.refused_users.fetch_add(1, Ordering::Relaxed);
        false
    }

    fn getattr(&self, _ctx: &Context<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        if is_link_ino(ino) {
            return match self.redirections.by_ino(ino) {
                Some(link) => {
                    let entry = self.tools().link_entry(&link);
                    reply.attr(&entry.attr, entry.attr_ttl);
                }
                None => reply.error(FuseErrno::ENOENT),
            };
        }
        if Self::is_synthetic(ino) {
            return reply.attr(&self.urd_attr(ino), LONG_TTL);
        }
        let vfs = Arc::clone(&self.vfs);
        let tools = self.tools();
        self.drive(
            async move {
                let attr = vfs.getattr(ino).await;
                (vfs, attr)
            },
            move |(vfs, attr)| match attr {
                Ok(attr) => reply.attr(&tools.attr(&attr), ttl(vfs.is_changed(ino))),
                Err(error) => reply.error(errno(error)),
            },
        );
    }

    fn setattr(&self, _ctx: &Context<'_>, ino: u64, set: &FuseSet, reply: ReplyAttr) {
        if Self::is_synthetic(ino) {
            return reply.error(FuseErrno::EPERM);
        }
        // The core keeps no owner: every inode is the daemon's user's, who may give it to
        // no one else.
        if set.uid.is_some_and(|uid| uid != self.uid) || set.gid.is_some_and(|gid| gid != self.gid)
        {
            return reply.error(FuseErrno::EPERM);
        }
        let change = SetAttr {
            size: set.size,
            perm: set
                .mode
                .map(|mode| u16::try_from(mode & 0o7777).unwrap_or(0)),
            atime: set.atime.map(time_set),
            mtime: set.mtime.map(time_set),
        };
        // A truncation changes the content in place: not under opens passed through.
        let through = self
            .passthrough
            .as_ref()
            .filter(|_| set.size.is_some())
            .cloned();
        if let Some(passthrough) = &through
            && !passthrough.begin_write(ino)
        {
            return reply.error(ETXTBSY);
        }
        let vfs = Arc::clone(&self.vfs);
        let tools = self.tools();
        let fh = set.fh;
        self.drive(
            async move {
                let attr = vfs.setattr(ino, fh, change).await;
                (vfs, attr)
            },
            move |(vfs, attr)| {
                if let Some(passthrough) = through {
                    passthrough.write_ended(ino);
                }
                match attr {
                    Ok(attr) => reply.attr(&tools.attr(&attr), ttl(vfs.is_changed(ino))),
                    Err(error) => reply.error(errno(error)),
                }
            },
        );
    }

    fn readlink(&self, _ctx: &Context<'_>, ino: u64, reply: ReplyData) {
        if is_link_ino(ino) {
            let Some(link) = self.redirections.by_ino(ino).filter(|link| !link.bound) else {
                return reply.error(FuseErrno::EINVAL);
            };
            made_again(self.env.fs(), &link);
            return reply.data(link.target());
        }
        if Self::is_synthetic(ino) {
            return reply.error(FuseErrno::EINVAL);
        }
        let vfs = Arc::clone(&self.vfs);
        self.drive(
            async move { vfs.readlink(ino).await },
            move |target| match target {
                Ok(target) => reply.data(&target),
                Err(error) => reply.error(errno(error)),
            },
        );
    }

    fn symlink(
        &self,
        _ctx: &Context<'_>,
        parent: u64,
        name: &OsStr,
        target: &OsStr,
        reply: ReplyEntry,
    ) {
        let name = name.as_bytes();
        if let Some(refused) = self.refuse_new(parent, name) {
            return reply.error(refused);
        }
        let below = self.below(parent, name);
        let vfs = Arc::clone(&self.vfs);
        let tools = self.tools();
        let (name, target) = (name.to_vec(), target.as_bytes().to_vec());
        self.drive(
            async move {
                if redirect::the_one_in(&vfs, parent, below).await.is_some() {
                    return (vfs, Err(Errno::Exist));
                }
                let outcome = vfs.symlink(parent, &name, &target).await;
                (vfs, outcome)
            },
            move |(vfs, outcome)| answer_entry(&vfs, &tools, reply, outcome),
        );
    }

    fn mknod(&self, _ctx: &Context<'_>, parent: u64, args: &Mknod<'_>, reply: ReplyEntry) {
        // Only regular files: a repository keeps no other kind (CREATE makes them first).
        if args.mode & 0o170_000 != 0o100_000 {
            return reply.error(FuseErrno::EPERM);
        }
        let name = args.name.as_bytes();
        if let Some(refused) = self.refuse_new(parent, name) {
            return reply.error(refused);
        }
        let below = self.below(parent, name);
        let vfs = Arc::clone(&self.vfs);
        let tools = self.tools();
        let name = name.to_vec();
        let mode = args.mode;
        self.drive(
            async move {
                if redirect::the_one_in(&vfs, parent, below).await.is_some() {
                    return (vfs, Err(Errno::Exist));
                }
                let flags = OpenFlags {
                    exclusive: true,
                    ..OpenFlags::read_only()
                };
                let outcome = match vfs.create(parent, &name, mode, flags).await {
                    Ok((entry, opened)) => {
                        vfs.release(entry.attr.ino, opened.fh).await.map(|()| entry)
                    }
                    Err(error) => Err(error),
                };
                (vfs, outcome)
            },
            move |(vfs, outcome)| answer_entry(&vfs, &tools, reply, outcome),
        );
    }

    fn mkdir(&self, _ctx: &Context<'_>, parent: u64, args: &Mkdir<'_>, reply: ReplyEntry) {
        let name = args.name.as_bytes();
        if let Some(refused) = self.refuse_new(parent, name) {
            return reply.error(refused);
        }
        let below = self.below(parent, name);
        let vfs = Arc::clone(&self.vfs);
        let tools = self.tools();
        let name = name.to_vec();
        let mode = args.mode;
        self.drive(
            async move {
                if redirect::the_one_in(&vfs, parent, below).await.is_some() {
                    return (vfs, Err(Errno::Exist));
                }
                let outcome = vfs.mkdir(parent, &name, mode).await;
                (vfs, outcome)
            },
            move |(vfs, outcome)| answer_entry(&vfs, &tools, reply, outcome),
        );
    }

    fn unlink(&self, _ctx: &Context<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let name = name.as_bytes();
        if let Some(refused) = self.refuse_gone(parent, name) {
            return reply.error(refused);
        }
        let below = match self.redirected(parent, name) {
            Ok(link) => vec![link],
            Err(below) => below,
        };
        let vfs = Arc::clone(&self.vfs);
        let (env, redirections) = (self.env.clone(), Arc::clone(&self.redirections));
        let runtime = self.runtime.clone();
        let name = name.to_vec();
        self.drive(
            async move {
                // A link removed, as a build's cleaning removes its folder of output, empties
                // the folder instead, and stays.
                let link = match below.as_slice() {
                    [link] if link.at_top() => Some(link.clone()),
                    _ => redirect::the_one_in(&vfs, parent, below).await,
                };
                if let Some(link) = link {
                    return emptied(&env, &runtime, &redirections, &link).await;
                }
                vfs.unlink(parent, &name).await
            },
            move |done| {
                answer_empty(reply, done);
            },
        );
    }

    fn rmdir(&self, _ctx: &Context<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let name = name.as_bytes();
        if let Some(refused) = self.refuse_gone(parent, name) {
            return reply.error(refused);
        }
        let Err(below) = self.redirected(parent, name) else {
            return reply.error(FuseErrno::ENOTDIR);
        };
        let vfs = Arc::clone(&self.vfs);
        let name = name.to_vec();
        self.drive(
            async move {
                if redirect::the_one_in(&vfs, parent, below).await.is_some() {
                    return Err(Errno::NotDir);
                }
                vfs.rmdir(parent, &name).await
            },
            move |done| {
                answer_empty(reply, done);
            },
        );
    }

    fn rename(&self, _ctx: &Context<'_>, parent: u64, args: &Rename<'_>, reply: ReplyEmpty) {
        let (name, new_name) = (args.name.as_bytes(), args.newname.as_bytes());
        let new_parent = args.newparent;
        if let Some(refused) = self
            .refuse_moved(parent, name)
            .or_else(|| self.refuse_moved(new_parent, new_name))
            .or_else(|| self.refuse_gone(parent, name))
            .or_else(|| self.refuse_new(new_parent, new_name))
        {
            return reply.error(refused);
        }
        if args.flags & !(NOREPLACE | EXCHANGE) != 0 {
            // RENAME_WHITEOUT and what may come: not kept by a repository.
            return reply.error(FuseErrno::EINVAL);
        }
        let flags = RenameFlags {
            no_replace: args.flags & NOREPLACE != 0,
            exchange: args.flags & EXCHANGE != 0,
        };
        let (from_below, to_below) = (self.below(parent, name), self.below(new_parent, new_name));
        let vfs = Arc::clone(&self.vfs);
        let (name, new_name) = (name.to_vec(), new_name.to_vec());
        self.drive(
            async move {
                // A link of a redirected path is neither moved nor replaced.
                if redirect::the_one_in(&vfs, parent, from_below)
                    .await
                    .is_some()
                    || redirect::the_one_in(&vfs, new_parent, to_below)
                        .await
                        .is_some()
                {
                    return Err(Errno::Perm);
                }
                vfs.rename(parent, &name, new_parent, &new_name, flags)
                    .await
            },
            move |done| answer_empty(reply, done),
        );
    }

    fn open(&self, _ctx: &Context<'_>, ino: u64, args: &Open, reply: ReplyOpen) {
        if ino == URD_FILE_INO {
            let access = OFlags::from_bits_retain(args.flags) & OFlags::RWMODE;
            if access != OFlags::RDONLY {
                return reply.error(FuseErrno::EACCES);
            }
            return reply.opened(0, urd_fuse::abi::fopen::DIRECT_IO);
        }
        if ino == URD_DIR_INO {
            return reply.error(FuseErrno::EISDIR);
        }
        if is_link_ino(ino) {
            return reply.error(FuseErrno::ELOOP);
        }
        let flags = open_flags(args.flags, false);
        let Some(passthrough) = self.passthrough.clone() else {
            let (vfs, holds) = (Arc::clone(&self.vfs), Arc::clone(&self.holds));
            return self.drive(
                async move { vfs.open(ino, flags).await },
                move |opened| match opened {
                    Ok(opened) => {
                        holds.opened(&opened);
                        reply.opened(opened.fh, fopen(&opened));
                    }
                    Err(error) => reply.error(errno(error)),
                },
            );
        };
        let write = flags.write || flags.truncate;
        if write && !passthrough.begin_write(ino) {
            return reply.error(ETXTBSY);
        }
        let (vfs, holds) = (Arc::clone(&self.vfs), Arc::clone(&self.holds));
        let runtime = self.runtime.clone();
        let on = passthrough.is_on();
        self.drive(
            async move {
                let opened = vfs.open(ino, flags).await;
                (vfs, opened)
            },
            move |(vfs, opened)| match opened {
                Ok(opened) => {
                    // The size decides, for an open to read of a file with a backing file.
                    let size = (on && !write).then_some(opened.size);
                    let decision =
                        passthrough.opened(ino, opened.fh, write, opened.backing.as_deref(), size);
                    match decision {
                        Decision::Plain => {
                            holds.opened(&opened);
                            reply.opened(opened.fh, fopen(&opened));
                        }
                        Decision::Through(id) => {
                            holds.opened(&opened);
                            reply.passthrough(opened.fh, 0, &BackingId::from_raw(id));
                        }
                        Decision::Busy => {
                            reply.error(ETXTBSY);
                            // The core's handle goes: no RELEASE comes for a refused open.
                            let fh = opened.fh;
                            runtime.spawn(async move {
                                let _ = vfs.release(ino, fh).await;
                            });
                        }
                    }
                }
                Err(error) => {
                    if write {
                        passthrough.write_ended(ino);
                    }
                    reply.error(errno(error));
                }
            },
        );
    }

    fn read(&self, _ctx: &Context<'_>, ino: u64, args: &Read, reply: ReplyData) {
        if ino == URD_FILE_INO {
            let bytes = self.urd.as_deref().unwrap_or_default();
            let start = usize::try_from(args.offset)
                .unwrap_or(usize::MAX)
                .min(bytes.len());
            let end = start
                .saturating_add(usize::try_from(args.size).unwrap_or(usize::MAX))
                .min(bytes.len());
            return reply.data(&bytes[start..end]);
        }
        if is_link_ino(ino) {
            return reply.error(FuseErrno::EBADF);
        }
        self.stats.reads.fetch_add(1, Ordering::Relaxed);
        let vfs = Arc::clone(&self.vfs);
        let (fh, offset, size) = (args.fh, args.offset, args.size);
        self.drive(
            async move { vfs.read(ino, fh, offset, size).await },
            move |read| match read {
                Ok(bytes) => reply.data(&bytes),
                Err(error) => reply.error(errno(error)),
            },
        );
    }

    fn write(&self, _ctx: &Context<'_>, ino: u64, args: &Write<'_>, reply: ReplyWrite) {
        if Self::is_synthetic(ino) {
            return reply.error(FuseErrno::EBADF);
        }
        let vfs = Arc::clone(&self.vfs);
        let (fh, offset, data) = (args.fh, args.offset, args.data.to_vec());
        self.drive(
            async move { vfs.write(ino, fh, offset, &data).await },
            move |written| match written {
                Ok(size) => reply.written(size),
                Err(error) => reply.error(errno(error)),
            },
        );
    }

    fn flush(&self, _ctx: &Context<'_>, ino: u64, args: &Flush, reply: ReplyEmpty) {
        if Self::is_synthetic(ino) {
            return reply.ok();
        }
        let vfs = Arc::clone(&self.vfs);
        let fh = args.fh;
        self.drive(async move { vfs.flush(ino, fh).await }, move |done| {
            answer_empty(reply, done);
        });
    }

    fn release(&self, _ctx: &Context<'_>, ino: u64, args: &Release, reply: ReplyEmpty) {
        if Self::is_synthetic(ino) {
            return reply.ok();
        }
        let vfs = Arc::clone(&self.vfs);
        let fh = args.fh;
        self.holds.released(fh);
        if let Some(passthrough) = &self.passthrough {
            passthrough.released(fh);
        }
        self.drive(async move { vfs.release(ino, fh).await }, move |done| {
            answer_empty(reply, done);
        });
    }

    fn fsync(&self, _ctx: &Context<'_>, ino: u64, args: &Fsync, reply: ReplyEmpty) {
        if Self::is_synthetic(ino) {
            return reply.ok();
        }
        let vfs = Arc::clone(&self.vfs);
        let (fh, datasync) = (args.fh, args.datasync);
        self.drive(
            async move { vfs.fsync(ino, fh, datasync).await },
            move |done| answer_empty(reply, done),
        );
    }

    fn opendir(&self, _ctx: &Context<'_>, ino: u64, _args: &Open, reply: ReplyOpen) {
        if ino == URD_DIR_INO {
            return reply.opened(0, 0);
        }
        if is_link_ino(ino) && self.bound(ino) {
            return reply.opened(0, 0);
        }
        if ino == URD_FILE_INO || is_link_ino(ino) {
            return reply.error(FuseErrno::ENOTDIR);
        }
        let vfs = Arc::clone(&self.vfs);
        self.drive(
            async move { vfs.opendir(ino).await },
            move |opened| match opened {
                Ok(fh) => reply.opened(fh, 0),
                Err(error) => reply.error(errno(error)),
            },
        );
    }

    fn readdir(&self, _ctx: &Context<'_>, ino: u64, args: &Read, mut reply: ReplyDirectory) {
        if ino == URD_DIR_INO {
            let entries: [(u64, FileType, &str); 3] = [
                (URD_DIR_INO, FileType::Directory, "."),
                (ROOT, FileType::Directory, ".."),
                (URD_FILE_INO, FileType::RegularFile, URD_FILE_NAME),
            ];
            for (index, (number, kind, name)) in entries.iter().enumerate().skip(offset(args)) {
                if !reply.push(*number, index as u64 + 1, *kind, OsStr::new(name)) {
                    break;
                }
            }
            return reply.ok();
        }
        if is_link_ino(ino) && self.bound(ino) {
            // Empty: `.` and `..`.
            for (index, name) in [".", ".."].iter().enumerate().skip(offset(args)) {
                if !reply.push(ino, index as u64 + 1, FileType::Directory, OsStr::new(name)) {
                    break;
                }
            }
            return reply.ok();
        }
        if is_link_ino(ino) {
            return reply.error(FuseErrno::ENOTDIR);
        }
        let fixed = self.added(ino);
        let known = self.links_known(ino);
        let vfs = Arc::clone(&self.vfs);
        let hidden = Arc::clone(&self.hidden);
        let redirections = Arc::clone(&self.redirections);
        let urd = self.urd.is_some();
        let (fh, mut start) = (args.fh, args.offset);
        self.drive(
            async move {
                let links = redirect::links_known_or_in(&vfs, &redirections, ino, known).await;
                // What the mount adds: `.`, `..`, `.urd` at the top, and the links.
                let added = fixed + links.len() as u64;
                while start < added {
                    let (number, kind, name) = match start {
                        0 => (ino, FileType::Directory, &b"."[..]),
                        1 => (ino, FileType::Directory, &b".."[..]),
                        n if n < fixed => {
                            (URD_DIR_INO, FileType::Directory, URD_DIR_NAME.as_bytes())
                        }
                        n => {
                            let link = &links[usize::try_from(n - fixed).unwrap_or(usize::MAX)];
                            let kind = if link.bound {
                                FileType::Directory
                            } else {
                                FileType::Symlink
                            };
                            (link.ino, kind, link.name())
                        }
                    };
                    if !reply.push(number, start + 1, kind, OsStr::from_bytes(name)) {
                        return (Ok(()), reply);
                    }
                    start += 1;
                }
                let mut last = 0;
                let listed = vfs
                    .readdir(ino, fh, start - added, false, &mut |entry: DirEntry<'_>| {
                        // A step of the core that stopped for a fetch gives its entries
                        // again: each is taken once.
                        if entry.next <= last {
                            return true;
                        }
                        if left_out(&hidden, urd, ino, entry.name.as_bytes(), &links) {
                            last = entry.next;
                            return true;
                        }
                        let taken = reply.push(
                            entry.ino,
                            entry.next + added,
                            file_type(entry.kind),
                            OsStr::new(entry.name),
                        );
                        if taken {
                            last = entry.next;
                        }
                        taken
                    })
                    .await;
                (listed, reply)
            },
            move |(listed, reply)| match listed {
                Ok(()) => reply.ok(),
                Err(error) => reply.error(errno(error)),
            },
        );
    }

    fn readdirplus(
        &self,
        _ctx: &Context<'_>,
        ino: u64,
        args: &Read,
        mut reply: ReplyDirectoryPlus,
    ) {
        if ino == URD_DIR_INO {
            return self.list_urd_plus(args, reply);
        }
        if is_link_ino(ino) && self.bound(ino) {
            let _ = reply.ok();
            return;
        }
        if is_link_ino(ino) {
            return reply.error(FuseErrno::ENOTDIR);
        }
        let fixed = self.added(ino);
        let known = self.links_known(ino);
        let urd_entry = self.urd_entry(URD_DIR_INO);
        let size = usize::try_from(args.size).unwrap_or(usize::MAX);
        let vfs = Arc::clone(&self.vfs);
        let hidden = Arc::clone(&self.hidden);
        let redirections = Arc::clone(&self.redirections);
        let urd = self.urd.is_some();
        let tools = self.tools();
        let pusher = tools.clone();
        let (fh, mut start) = (args.fh, args.offset);
        self.drive(
            async move {
                let tools = pusher;
                let links = redirect::links_known_or_in(&vfs, &redirections, ino, known).await;
                // What the mount adds: `.`, `..`, `.urd` at the top, and the links, which
                // count no lookup.
                let added = fixed + links.len() as u64;
                let mut used = 0;
                while start < added {
                    let (entry, name) = added_plus(ino, start, fixed, urd_entry, &links, &tools);
                    if !reply.push(&entry, start + 1, OsStr::from_bytes(name)) {
                        return (vfs, Ok(()), Vec::new(), reply);
                    }
                    used += urd_fuse::abi::direntplus_size(name.len());
                    start += 1;
                }
                // The core counts a lookup for each entry it gives, under its lock: the
                // entries are taken while they fit, then given to the kernel once the lock is
                // let go, with what the core says of each, changed or not.
                let mut room = size.saturating_sub(used);
                let mut last = 0;
                let mut taken: Vec<(String, Attr, u64)> = Vec::new();
                // Lookups counted for entries not given: to give back.
                let mut again: Vec<u64> = Vec::new();
                let listed = vfs
                    .readdir(ino, fh, start - added, true, &mut |entry: DirEntry<'_>| {
                        let Some(attr) = entry.attr else {
                            return false;
                        };
                        if entry.next <= last
                            || left_out(&hidden, urd, ino, entry.name.as_bytes(), &links)
                        {
                            // Given again by a step that stopped for a fetch, or left out:
                            // taken, and so counted, but not given.
                            last = last.max(entry.next);
                            again.push(entry.ino);
                            return true;
                        }
                        let size = urd_fuse::abi::direntplus_size(entry.name.len());
                        if size > room {
                            return false;
                        }
                        room -= size;
                        last = entry.next;
                        taken.push((entry.name.to_owned(), attr, entry.next));
                        true
                    })
                    .await;
                for ino in again {
                    vfs.forget(ino, 1);
                }
                let mut given = Vec::with_capacity(taken.len());
                if listed.is_ok() {
                    for (name, attr, next) in taken {
                        let fuse = tools.entry(
                            &Entry {
                                attr,
                                generation: 0,
                            },
                            vfs.is_changed(attr.ino),
                        );
                        if reply.push(&fuse, next + added, OsStr::new(&name)) {
                            given.push(attr.ino);
                        } else {
                            vfs.forget(attr.ino, 1);
                        }
                    }
                } else {
                    for (_, attr, _) in taken {
                        vfs.forget(attr.ino, 1);
                    }
                }
                (vfs, listed, given, reply)
            },
            move |(vfs, listed, given, reply)| match listed {
                Ok(()) => {
                    if tools.lost(reply.ok()) {
                        for ino in given {
                            vfs.forget(ino, 1);
                        }
                    }
                }
                Err(error) => reply.error(errno(error)),
            },
        );
    }

    fn releasedir(&self, _ctx: &Context<'_>, ino: u64, args: &Release, reply: ReplyEmpty) {
        if Self::is_synthetic(ino) {
            return reply.ok();
        }
        let vfs = Arc::clone(&self.vfs);
        let fh = args.fh;
        self.drive(async move { vfs.releasedir(ino, fh).await }, move |done| {
            answer_empty(reply, done);
        });
    }

    fn fsyncdir(&self, _ctx: &Context<'_>, ino: u64, args: &Fsync, reply: ReplyEmpty) {
        if Self::is_synthetic(ino) {
            return reply.ok();
        }
        let vfs = Arc::clone(&self.vfs);
        let (fh, datasync) = (args.fh, args.datasync);
        self.drive(
            async move { vfs.fsyncdir(ino, fh, datasync).await },
            move |done| answer_empty(reply, done),
        );
    }

    fn statfs(&self, _ctx: &Context<'_>, _ino: u64, reply: ReplyStatfs) {
        let vfs = Arc::clone(&self.vfs);
        self.drive(
            async move { vfs.statfs(ROOT).await },
            move |stat| match stat {
                Ok(stat) => reply.statfs(&Statfs {
                    blocks: stat.blocks,
                    bfree: stat.blocks_free,
                    bavail: stat.blocks_available,
                    files: stat.files,
                    ffree: stat.files_free,
                    bsize: stat.block_size,
                    namelen: stat.name_max,
                    frsize: stat.block_size,
                }),
                Err(error) => reply.error(errno(error)),
            },
        );
    }

    fn create(&self, _ctx: &Context<'_>, parent: u64, args: &Create<'_>, reply: ReplyCreate) {
        let name = args.name.as_bytes();
        if let Some(refused) = self.refuse_new(parent, name) {
            return reply.error(refused);
        }
        let exclusive = OFlags::from_bits_retain(args.flags).contains(OFlags::EXCL);
        let flags = open_flags(args.flags, exclusive);
        let below = self.below(parent, name);
        let vfs = Arc::clone(&self.vfs);
        let tools = self.tools();
        let name = name.to_vec();
        let mode = args.mode;
        let passthrough = self.passthrough.clone();
        self.drive(
            async move {
                if redirect::the_one_in(&vfs, parent, below).await.is_some() {
                    return (vfs, Err(Errno::Exist));
                }
                let outcome = vfs.create(parent, &name, mode, flags).await;
                (vfs, outcome)
            },
            move |(vfs, outcome)| match outcome {
                Ok((entry, opened)) => {
                    let ino = entry.attr.ino;
                    if let Some(passthrough) = &passthrough {
                        passthrough.created(ino, opened.fh);
                    }
                    let fuse = tools.entry(&entry, vfs.is_changed(ino));
                    let delivery = reply.created(&fuse, opened.fh, fopen(&opened));
                    if tools.lost(delivery) {
                        // No reference, and no open file either: no RELEASE will come.
                        if let Some(passthrough) = &passthrough {
                            passthrough.released(opened.fh);
                        }
                        vfs.forget(ino, 1);
                        let release = Arc::clone(&vfs);
                        tokio::spawn(async move {
                            let _ = release.release(ino, opened.fh).await;
                        });
                    }
                }
                Err(error) => reply.error(errno(error)),
            },
        );
    }
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Adapter<E, S, O> {
    /// Why an entry may not be outcome at `parent`'s `name`, if it may not: in `.urd`, at
    /// `.urd`'s own name (it is there), or where a folder is left out.
    fn refuse_new(&self, parent: u64, name: &[u8]) -> Option<FuseErrno> {
        if Self::is_synthetic(parent) {
            Some(FuseErrno::EACCES)
        } else if self.is_urd(parent, name) {
            Some(FuseErrno::EEXIST)
        } else if self.is_hidden(parent, name) {
            Some(FuseErrno::EACCES)
        } else if parent == ROOT && self.redirections.at_top(name).is_some() {
            // The link of a redirected path is there.
            Some(FuseErrno::EEXIST)
        } else {
            None
        }
    }

    /// The links below the top of `parent`'s entry `name`'s name, for a call that makes,
    /// moves or removes an entry, which one of them is if its folder is at their folder's
    /// path: the link at the top was answered by [`refuse_new`](Self::refuse_new).
    fn below(&self, parent: u64, name: &[u8]) -> Vec<Link> {
        if parent == ROOT {
            Vec::new()
        } else {
            self.redirections.named_below(name)
        }
    }

    /// Lists `.urd`, with attributes.
    fn list_urd_plus(&self, args: &Read, mut reply: ReplyDirectoryPlus) {
        let entries: [(FuseEntry, &str); 3] = [
            (dot(self.urd_attr(URD_DIR_INO)), "."),
            (dot(self.urd_attr(URD_DIR_INO)), ".."),
            (self.urd_entry(URD_FILE_INO), URD_FILE_NAME),
        ];
        for (index, (entry, name)) in entries.iter().enumerate().skip(offset(args)) {
            if !reply.push(entry, index as u64 + 1, OsStr::new(name)) {
                break;
            }
        }
        // `.urd` counts no reference.
        let _ = reply.ok();
    }

    /// Why `parent`'s entry `name` may not be removed or moved, if it may not.
    fn refuse_gone(&self, parent: u64, name: &[u8]) -> Option<FuseErrno> {
        if Self::is_synthetic(parent) || self.is_urd(parent, name) {
            Some(FuseErrno::EPERM)
        } else if self.is_hidden(parent, name) {
            Some(FuseErrno::ENOENT)
        } else {
            None
        }
    }

    /// Why `parent`'s entry `name` may be neither moved away nor replaced by a move, if it is
    /// the link of a redirected path at the top.
    fn refuse_moved(&self, parent: u64, name: &[u8]) -> Option<FuseErrno> {
        (parent == ROOT && self.redirections.at_top(name).is_some()).then_some(FuseErrno::EPERM)
    }
}

/// Whether the core's entry `name` of `dir` is left out of a listing: a folder hidden, an
/// entry of the base named as the mount's own folder, or one named as a link of `links`, the
/// links of redirected paths in `dir`.
fn left_out(hidden: &Hidden, urd: bool, dir: u64, name: &[u8], links: &[Link]) -> bool {
    (urd && dir == ROOT && name == URD_DIR_NAME.as_bytes())
        || hidden.get(&dir).is_some_and(|names| names.contains(name))
        || links.iter().any(|link| link.name() == name)
}

/// Makes the folder `folder` if it is missing.
pub(super) fn made<F: urd_env::Fs>(fs: &F, folder: &Path) -> io::Result<()> {
    match fs.metadata(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs.create_dir_all(folder),
        Err(error) => Err(error),
        Ok(_) => Ok(()),
    }
}

/// Makes the folder of the link `link` again if it went, as a link to nothing breaks a
/// build: at each walk through the link, and each read of it. A failure is logged.
fn made_again<F: urd_env::Fs>(fs: &F, link: &Link) {
    if let Err(error) = made(fs, &link.folder) {
        tracing::warn!(folder = %link.folder.display(), %error, "the folder of a redirected path was not made again");
    }
}

/// Empties the folder of the link `link`, of `redirections`, as its removal asks: the folder
/// goes into the trash, from where a task of `runtime` removes it, and a new empty one takes
/// its place; the link, given a new node id, points at it.
async fn emptied<E: Env>(
    env: &E,
    runtime: &Handle,
    redirections: &Redirections,
    link: &Link,
) -> Result<(), Errno> {
    let name = format!("{:016x}", env.random_u64().map_err(|_| Errno::Io)?);
    let (fs, folder, trash) = (
        env.fs().clone(),
        link.folder.clone(),
        redirections.trash().to_path_buf(),
    );
    let thrown = env
        .blocking(move || -> io::Result<Option<PathBuf>> {
            if trash.as_os_str().is_empty() {
                // No trash: emptied in place.
                crate::place::remove_tree(&fs, &folder)?;
                fs.create_dir_all(&folder)?;
                return Ok(None);
            }
            fs.create_dir_all(&trash)?;
            let to = trash.join(name);
            let thrown = match fs.rename(&folder, &to) {
                Ok(()) => Some(to),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            };
            fs.create_dir_all(&folder)?;
            Ok(thrown)
        })
        .await
        .map_err(|error| {
            tracing::warn!(folder = %link.folder.display(), %error, "the folder of a redirected path was not emptied");
            Errno::Io
        })?;
    redirections.renew(&link.path);
    if let Some(thrown) = thrown {
        let (fs, removal) = (env.fs().clone(), env.clone());
        runtime.spawn(async move {
            let at = thrown.clone();
            if let Err(error) = removal.blocking(move || crate::place::remove_tree(&fs, &at)).await {
                tracing::warn!(folder = %thrown.display(), %error, "an emptied folder of a redirected path was not removed");
            }
        });
    }
    Ok(())
}

/// Where a listing of a fixed folder starts, for the kernel's offset.
fn offset(args: &Read) -> usize {
    usize::try_from(args.offset).unwrap_or(usize::MAX)
}

/// The entry of `.` or `..` in a listing with attributes: no node, which the kernel takes
/// as no lookup.
/// The entry at `offset` of a listing of the folder `ino` with readdirplus, among those the
/// mount adds: `.`, `..`, then `.urd` at the top (`fixed` of them), then the links `links`.
fn added_plus<'a>(
    ino: u64,
    offset: u64,
    fixed: u64,
    urd: FuseEntry,
    links: &'a [Link],
    tools: &Tools,
) -> (FuseEntry, &'a [u8]) {
    let dir = FuseAttr {
        ino,
        mode: libc_mode(Kind::Dir),
        ..FuseAttr::default()
    };
    match offset {
        0 => (dot(dir), b"."),
        1 => (dot(dir), b".."),
        n if n < fixed => (urd, URD_DIR_NAME.as_bytes()),
        n => {
            let link = &links[usize::try_from(n - fixed).unwrap_or(usize::MAX)];
            (tools.link_entry(link), link.name())
        }
    }
}

fn dot(attr: FuseAttr) -> FuseEntry {
    FuseEntry {
        ino: 0,
        generation: 0,
        attr,
        entry_ttl: Duration::ZERO,
        attr_ttl: Duration::ZERO,
    }
}

/// Answers a call that outcome an entry: the entry, whose lookup is given back if the kernel
/// didn't take it.
fn answer_entry<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    tools: &Tools,
    reply: ReplyEntry,
    outcome: Result<Entry, Errno>,
) {
    match outcome {
        Ok(entry) => {
            let ino = entry.attr.ino;
            let delivery = reply.entry(&tools.entry(&entry, vfs.is_changed(ino)));
            if tools.lost(delivery) {
                vfs.forget(ino, 1);
            }
        }
        Err(error) => reply.error(errno(error)),
    }
}

fn answer_empty(reply: ReplyEmpty, done: Result<(), Errno>) {
    match done {
        Ok(()) => reply.ok(),
        Err(error) => reply.error(errno(error)),
    }
}

/// Tells the kernel what changes it didn't make left stale, as the core names it.
pub struct Invalidator {
    connection: Connection,
    stats: Arc<Stats>,
}

impl Invalidator {
    /// The invalidator of the mount of `connection`.
    pub fn new(connection: Connection, stats: Arc<Stats>) -> Self {
        Self { connection, stats }
    }

    /// Sends a notification for each of `invalidations`: an entry dropped, or the
    /// attributes and pages of an inode. A notification about what the kernel doesn't
    /// hold is a success. Blocks while the kernel takes it: not to be called while a
    /// request on the same node waits for an answer from the caller.
    ///
    /// # Errors
    ///
    /// The first failure of the device; the notifications after it are still sent.
    pub fn send(&self, invalidations: &[Invalidation]) -> io::Result<()> {
        let mut first = Ok(());
        for invalidation in invalidations {
            let sent = match invalidation {
                Invalidation::Entry { parent, name } => self
                    .connection
                    .inval_entry(*parent, OsStr::new(name.as_str())),
                Invalidation::Inode { ino } => self.connection.inval_inode(*ino, 0, 0),
            };
            match sent {
                Ok(()) => {
                    self.stats.invalidations.fetch_add(1, Ordering::Relaxed);
                }
                Err(error) => {
                    if first.is_ok() {
                        first = Err(error);
                    }
                }
            }
        }
        first
    }

    /// Raises the epoch of the mount: every name the kernel cached is looked up again.
    /// Whether the kernel took it: one too old to (before FUSE 7.44) is no failure.
    ///
    /// # Errors
    ///
    /// The failure of the device.
    pub fn inc_epoch(&self) -> io::Result<bool> {
        match self.connection.inc_epoch() {
            Ok(()) => {
                self.stats.invalidations.fetch_add(1, Ordering::Relaxed);
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(false),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_goes_to_the_kernel_and_back_whole() {
        for time in [
            UNIX_EPOCH,
            UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789),
            UNIX_EPOCH - Duration::new(5, 0),
            UNIX_EPOCH - Duration::new(5, 250_000_000),
        ] {
            assert_eq!(system_time(timestamp(time)), time, "{time:?}");
        }
        assert_eq!(
            timestamp(UNIX_EPOCH - Duration::new(5, 250_000_000)),
            Timestamp {
                secs: -6,
                nanos: 750_000_000
            }
        );
    }

    #[test]
    fn the_flags_of_an_open_say_how_the_file_is_used() {
        let raw = |flags: OFlags| flags.bits();
        assert_eq!(
            open_flags(raw(OFlags::RDONLY), false),
            OpenFlags::read_only()
        );
        assert_eq!(
            open_flags(raw(OFlags::RDWR), false),
            OpenFlags::read_write()
        );
        let written = open_flags(raw(OFlags::WRONLY | OFlags::APPEND | OFlags::TRUNC), true);
        assert!(!written.read && written.write && written.append && written.truncate);
        assert!(written.exclusive);
    }

    #[test]
    fn each_error_of_the_core_is_the_kernel_s_own() {
        use rustix::io::Errno as Raw;
        for (error, raw) in [
            (Errno::Perm, Raw::PERM),
            (Errno::NoEnt, Raw::NOENT),
            (Errno::Io, Raw::IO),
            (Errno::BadF, Raw::BADF),
            (Errno::Exist, Raw::EXIST),
            (Errno::NotDir, Raw::NOTDIR),
            (Errno::IsDir, Raw::ISDIR),
            (Errno::Inval, Raw::INVAL),
            (Errno::FBig, Raw::FBIG),
            (Errno::NoSpc, Raw::NOSPC),
            (Errno::NameTooLong, Raw::NAMETOOLONG),
            (Errno::NotEmpty, Raw::NOTEMPTY),
            (Errno::Loop, Raw::LOOP),
            (Errno::Stale, Raw::STALE),
            (Errno::IlSeq, Raw::ILSEQ),
            (Errno::NotSup, Raw::OPNOTSUPP),
        ] {
            assert_eq!(errno(error).raw(), raw.raw_os_error(), "{error:?}");
        }
    }

    #[test]
    fn the_kernel_keeps_the_pages_of_a_file_whose_content_is_the_base_s() {
        let opened = |keep_cache| Opened {
            fh: 7,
            keep_cache,
            backing: None,
            size: 0,
        };
        assert_eq!(fopen(&opened(true)), urd_fuse::abi::fopen::KEEP_CACHE);
        assert_eq!(fopen(&opened(false)), 0);
    }

    #[test]
    fn the_files_of_the_base_held_open_when_the_mount_ends_are_closed_with_it() {
        let held = Arc::new(crate::room::Held::new(
            urd_env::RealEnv::new(),
            Arc::new(tokio::sync::Notify::new()),
        ));
        let (kept, changed) = (PathBuf::from("/files/ab/cdef"), PathBuf::from("/ws/12"));
        let holds = Holds {
            held: Some(Arc::clone(&held)),
            handles: Mutex::default(),
        };
        let opened = |fh, keep_cache, path: &Path| Opened {
            fh,
            keep_cache,
            backing: Some(path.to_path_buf()),
            size: 0,
        };
        holds.opened(&opened(1, true, &kept));
        holds.opened(&opened(2, true, &kept));
        // A changed file is not the cache's: never told.
        holds.opened(&opened(3, false, &changed));
        assert!(held.seen(&kept).0);
        assert!(!held.seen(&changed).0);
        holds.released(1);
        assert!(held.seen(&kept).0, "one handle holds it still");
        drop(holds);
        assert!(!held.seen(&kept).0);
    }
}
