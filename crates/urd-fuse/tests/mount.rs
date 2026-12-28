//! Real mounts, through `fusermount3`, of a small read-write filesystem in memory, used with
//! `std::fs` as any program uses a folder.
//!
//! Each test mounts at a folder of its own under the build's folder for tests
//! (`CARGO_TARGET_TMPDIR`), and unmounts even when it fails. Without `/dev/fuse` or
//! `fusermount3` the tests are skipped with the reason printed, unless
//! `URD_FUSE_MOUNT_TESTS=required` (as in CI), which makes that a failure.
//!
//! The tests mount one at a time: a test that starts a process (`fusermount3`) while another
//! holds a file open in its mount gives the child a copy of that file until it execs, and
//! the other test, unmounting then, would find its mount busy.
//!
//! A session that stops answering would leave the test waiting in its own mount forever,
//! and its process unkillable: each mount has a [`Watchdog`] that aborts its connection
//! once the test has run for [`DEADLINE`], and the test then fails with `ENOTCONN`. The
//! tests after it fail at once.

#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "tests and their helpers, which may panic on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests use a real mount as programs do: files, folders, threads and processes"
)]

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use urd_fuse::abi::{ROOT_ID, init_flags};
use urd_fuse::init::{Config, Negotiated};
use urd_fuse::reply::{
    Attr, Delivery, Entry, FileType, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty,
    ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Statfs,
};
use urd_fuse::request::{
    Create, Flush, Fsync, Mkdir, Mknod, Open, Read, Release, Rename, SetAttr, TimeOrNow, Timestamp,
    Write,
};
use urd_fuse::{Connection, Context, Errno, Filesystem, Mount, MountOptions, Session, mount};

/// Whether mounts can be made here: skips (printing why) or fails, as asked.
fn can_mount() -> bool {
    let missing = if !Path::new("/dev/fuse").exists() {
        Some("there is no /dev/fuse")
    } else if Command::new("fusermount3").arg("-V").output().is_err() {
        Some("fusermount3 is not installed (package fuse3)")
    } else {
        None
    };
    let Some(missing) = missing else {
        return true;
    };
    assert!(
        std::env::var_os("URD_FUSE_MOUNT_TESTS").is_none_or(|v| v != "required"),
        "mount tests are required, but {missing}"
    );
    eprintln!("skipped: {missing}");
    false
}

/// The time every node starts with.
const T0: Timestamp = Timestamp {
    secs: 1_700_000_000,
    nanos: 0,
};

enum Kind {
    File(Vec<u8>),
    Dir(BTreeMap<OsString, u64>),
    Symlink(OsString),
}

struct Node {
    attr: Attr,
    kind: Kind,
    parent: u64,
}

/// The state of the filesystem, which the tests read and change behind the kernel's back.
struct State {
    nodes: BTreeMap<u64, Node>,
    next_ino: u64,
    next_fh: u64,
    /// What reached the filesystem that the tests check: renames' flags, syncs.
    calls: Vec<String>,
    /// Where the lookups of `slow` are handed, unanswered.
    held: Option<Sender<(ReplyEntry, Entry)>>,
    /// The folder of backing files, for opens passed through.
    backing: Option<PathBuf>,
    /// How each open asked to be passed through went.
    passthrough: Vec<Result<(), ErrorKind>>,
    /// The lookup references the kernel took and hasn't given back, by node.
    lookups: BTreeMap<u64, u64>,
    /// Forgets of references the kernel never took, which must not happen.
    bad_forgets: Vec<String>,
}

impl State {
    /// Counts the lookup reference an answer handed over, if the kernel took it.
    fn count(&mut self, ino: u64, delivery: Delivery) {
        if delivery == Delivery::Delivered {
            *self.lookups.entry(ino).or_default() += 1;
        }
    }

    fn node(&self, ino: u64) -> Result<&Node, Errno> {
        self.nodes.get(&ino).ok_or(Errno::ENOENT)
    }

    fn node_mut(&mut self, ino: u64) -> Result<&mut Node, Errno> {
        self.nodes.get_mut(&ino).ok_or(Errno::ENOENT)
    }

    fn children(&self, ino: u64) -> Result<&BTreeMap<OsString, u64>, Errno> {
        match &self.node(ino)?.kind {
            Kind::Dir(children) => Ok(children),
            _ => Err(Errno::ENOTDIR),
        }
    }

    fn children_mut(&mut self, ino: u64) -> Result<&mut BTreeMap<OsString, u64>, Errno> {
        match &mut self.node_mut(ino)?.kind {
            Kind::Dir(children) => Ok(children),
            _ => Err(Errno::ENOTDIR),
        }
    }

    fn child(&self, parent: u64, name: &OsStr) -> Result<u64, Errno> {
        self.children(parent)?
            .get(name)
            .copied()
            .ok_or(Errno::ENOENT)
    }

    /// Adds a node named `name` in `parent`.
    fn add(
        &mut self,
        parent: u64,
        name: &OsStr,
        kind: Kind,
        mode: u32,
        owner: (u32, u32),
    ) -> Result<u64, Errno> {
        if self.children(parent)?.contains_key(name) {
            return Err(Errno::EEXIST);
        }
        let ino = self.next_ino;
        self.next_ino += 1;
        let size = match &kind {
            Kind::File(data) => data.len() as u64,
            Kind::Symlink(target) => target.len() as u64,
            Kind::Dir(_) => 0,
        };
        let attr = Attr {
            ino,
            size,
            atime: T0,
            mtime: T0,
            ctime: T0,
            mode,
            nlink: 1,
            uid: owner.0,
            gid: owner.1,
            blksize: 4096,
            ..Attr::default()
        };
        self.nodes.insert(ino, Node { attr, kind, parent });
        self.children_mut(parent)?.insert(name.to_owned(), ino);
        Ok(ino)
    }

    /// Sets the contents of the file `ino`.
    fn set_contents(&mut self, ino: u64, data: &[u8]) {
        let node = self.nodes.get_mut(&ino).unwrap();
        node.attr.size = data.len() as u64;
        node.kind = Kind::File(data.to_vec());
    }
}

/// A read-write filesystem in memory.
struct MemFs {
    state: Arc<Mutex<State>>,
    ttl: Duration,
    owner: (u32, u32),
    connection: OnceLock<Connection>,
}

impl MemFs {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn entry(&self, attr: Attr) -> Entry {
        Entry {
            ino: attr.ino,
            generation: 0,
            attr,
            entry_ttl: self.ttl,
            attr_ttl: self.ttl,
        }
    }

    fn reply_new(&self, made: Result<u64, Errno>, reply: ReplyEntry) {
        let mut state = self.state();
        match made.and_then(|ino| Ok(state.node(ino)?.attr)) {
            Ok(attr) => {
                let delivery = reply.entry(&self.entry(attr));
                state.count(attr.ino, delivery);
            }
            Err(e) => reply.error(e),
        }
    }

    fn new_fh(&self) -> u64 {
        let mut state = self.state();
        state.next_fh += 1;
        state.next_fh
    }

    /// Writes the contents of `ino` to a backing file and registers it: the id, or why not.
    fn backing(&self, ino: u64) -> Option<Result<urd_fuse::BackingId, std::io::Error>> {
        let (dir, data) = {
            let state = self.state();
            let dir = state.backing.clone()?;
            let Ok(Kind::File(data)) = state.node(ino).map(|n| &n.kind) else {
                return None;
            };
            (dir, data.clone())
        };
        let path = dir.join(ino.to_string());
        fs::write(&path, data).unwrap();
        let file = File::open(&path).unwrap();
        Some(self.connection.get().unwrap().open_backing(file.as_fd()))
    }
}

impl Filesystem for MemFs {
    fn init(&self, connection: &Connection) {
        self.connection.set(connection.clone()).unwrap();
    }

    fn lookup(&self, _: &Context<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let mut state = self.state();
        let found = state
            .child(parent, name)
            .and_then(|ino| Ok(state.node(ino)?.attr));
        match found {
            Ok(attr) if name == "slow" && state.held.is_some() => {
                let entry = self.entry(attr);
                state.held.as_ref().unwrap().send((reply, entry)).unwrap();
            }
            Ok(attr) => {
                let delivery = reply.entry(&self.entry(attr));
                state.count(attr.ino, delivery);
            }
            Err(e) => reply.error(e),
        }
    }

    fn forget(&self, _: &Context<'_>, ino: u64, nlookup: u64) {
        let mut state = self.state();
        let taken = state.lookups.get(&ino).copied().unwrap_or_default();
        if nlookup > taken {
            state
                .bad_forgets
                .push(format!("{nlookup} of node {ino}, which holds {taken}"));
        }
        state.lookups.insert(ino, taken.saturating_sub(nlookup));
    }

    fn getattr(&self, _: &Context<'_>, ino: u64, _: Option<u64>, reply: ReplyAttr) {
        match self.state().node(ino) {
            Ok(node) => reply.attr(&node.attr, self.ttl),
            Err(e) => reply.error(e),
        }
    }

    fn setattr(&self, _: &Context<'_>, ino: u64, set: &SetAttr, reply: ReplyAttr) {
        let mut state = self.state();
        let node = match state.node_mut(ino) {
            Ok(node) => node,
            Err(e) => return reply.error(e),
        };
        if let Some(mode) = set.mode {
            node.attr.mode = node.attr.mode & 0o170_000 | mode & 0o7777;
        }
        if let Some(uid) = set.uid {
            node.attr.uid = uid;
        }
        if let Some(gid) = set.gid {
            node.attr.gid = gid;
        }
        if let Some(size) = set.size {
            let Kind::File(data) = &mut node.kind else {
                return reply.error(Errno::EISDIR);
            };
            data.resize(usize::try_from(size).unwrap(), 0);
            node.attr.size = size;
        }
        let time = |t: TimeOrNow| match t {
            TimeOrNow::Time(t) => t,
            TimeOrNow::Now => Timestamp {
                secs: T0.secs + 1,
                nanos: 0,
            },
        };
        if let Some(t) = set.atime {
            node.attr.atime = time(t);
        }
        if let Some(t) = set.mtime {
            node.attr.mtime = time(t);
        }
        if let Some(t) = set.ctime {
            node.attr.ctime = t;
        }
        reply.attr(&node.attr, self.ttl);
    }

    fn readlink(&self, _: &Context<'_>, ino: u64, reply: ReplyData) {
        match self.state().node(ino).map(|n| &n.kind) {
            Ok(Kind::Symlink(target)) => reply.data(target.as_bytes()),
            Ok(_) => reply.error(Errno::EINVAL),
            Err(e) => reply.error(e),
        }
    }

    fn symlink(
        &self,
        _: &Context<'_>,
        parent: u64,
        name: &OsStr,
        target: &OsStr,
        reply: ReplyEntry,
    ) {
        let made = self.state().add(
            parent,
            name,
            Kind::Symlink(target.to_owned()),
            0o120_777,
            self.owner,
        );
        self.reply_new(made, reply);
    }

    fn mknod(&self, _: &Context<'_>, parent: u64, args: &Mknod<'_>, reply: ReplyEntry) {
        if FileType::from_mode(args.mode) != Some(FileType::RegularFile) {
            return reply.error(Errno::EPERM);
        }
        let made = self.state().add(
            parent,
            args.name,
            Kind::File(Vec::new()),
            args.mode,
            self.owner,
        );
        self.reply_new(made, reply);
    }

    fn mkdir(&self, _: &Context<'_>, parent: u64, args: &Mkdir<'_>, reply: ReplyEntry) {
        let dir_mode = 0o040_000 | args.mode & 0o7777;
        let made = self.state().add(
            parent,
            args.name,
            Kind::Dir(BTreeMap::new()),
            dir_mode,
            self.owner,
        );
        self.reply_new(made, reply);
    }

    fn unlink(&self, _: &Context<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let mut state = self.state();
        let removed = state.child(parent, name).and_then(|ino| {
            if matches!(state.node(ino)?.kind, Kind::Dir(_)) {
                return Err(Errno::EISDIR);
            }
            state.children_mut(parent)?.remove(name);
            state.nodes.remove(&ino);
            Ok(())
        });
        match removed {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rmdir(&self, _: &Context<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let mut state = self.state();
        let removed = state.child(parent, name).and_then(|ino| {
            if !state.children(ino)?.is_empty() {
                return Err(Errno::ENOTEMPTY);
            }
            state.children_mut(parent)?.remove(name);
            state.nodes.remove(&ino);
            Ok(())
        });
        match removed {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rename(&self, _: &Context<'_>, parent: u64, args: &Rename<'_>, reply: ReplyEmpty) {
        const NOREPLACE: u32 = 1;
        const EXCHANGE: u32 = 2;
        let mut state = self.state();
        state.calls.push(format!("rename flags={}", args.flags));
        let renamed = (|| {
            let ino = state.child(parent, args.name)?;
            let target = state.child(args.newparent, args.newname).ok();
            if args.flags & EXCHANGE != 0 {
                let other = target.ok_or(Errno::ENOENT)?;
                state
                    .children_mut(parent)?
                    .insert(args.name.to_owned(), other);
                state
                    .children_mut(args.newparent)?
                    .insert(args.newname.to_owned(), ino);
                state.node_mut(other)?.parent = parent;
                state.node_mut(ino)?.parent = args.newparent;
                return Ok(());
            }
            if let Some(target) = target {
                if args.flags & NOREPLACE != 0 {
                    return Err(Errno::EEXIST);
                }
                if let Kind::Dir(children) = &state.node(target)?.kind
                    && !children.is_empty()
                {
                    return Err(Errno::ENOTEMPTY);
                }
                state.nodes.remove(&target);
            }
            state.children_mut(parent)?.remove(args.name);
            state
                .children_mut(args.newparent)?
                .insert(args.newname.to_owned(), ino);
            state.node_mut(ino)?.parent = args.newparent;
            Ok(())
        })();
        match renamed {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn open(&self, _: &Context<'_>, ino: u64, _: &Open, reply: ReplyOpen) {
        let fh = self.new_fh();
        match self.backing(ino) {
            Some(Ok(id)) => {
                self.state().passthrough.push(Ok(()));
                reply.passthrough(fh, 0, &id);
                // The kernel holds the backing file from the open on.
                self.connection.get().unwrap().close_backing(id).unwrap();
            }
            Some(Err(e)) => {
                self.state().passthrough.push(Err(e.kind()));
                reply.opened(fh, 0);
            }
            None => reply.opened(fh, 0),
        }
    }

    fn read(&self, _: &Context<'_>, ino: u64, args: &Read, reply: ReplyData) {
        match self.state().node(ino).map(|n| &n.kind) {
            Ok(Kind::File(data)) => {
                let start = usize::try_from(args.offset).unwrap().min(data.len());
                let end = (start + args.size as usize).min(data.len());
                reply.data(&data[start..end]);
            }
            Ok(_) => reply.error(Errno::EISDIR),
            Err(e) => reply.error(e),
        }
    }

    fn write(&self, _: &Context<'_>, ino: u64, args: &Write<'_>, reply: ReplyWrite) {
        let mut state = self.state();
        let Ok(node) = state.node_mut(ino) else {
            return reply.error(Errno::ENOENT);
        };
        let Kind::File(data) = &mut node.kind else {
            return reply.error(Errno::EISDIR);
        };
        let start = usize::try_from(args.offset).unwrap();
        let end = start + args.data.len();
        if data.len() < end {
            data.resize(end, 0);
        }
        data[start..end].copy_from_slice(args.data);
        node.attr.size = data.len() as u64;
        reply.written(u32::try_from(args.data.len()).unwrap());
    }

    fn flush(&self, _: &Context<'_>, _: u64, _: &Flush, reply: ReplyEmpty) {
        reply.ok();
    }

    fn release(&self, _: &Context<'_>, _: u64, _: &Release, reply: ReplyEmpty) {
        reply.ok();
    }

    fn fsync(&self, _: &Context<'_>, ino: u64, args: &Fsync, reply: ReplyEmpty) {
        self.state()
            .calls
            .push(format!("fsync {ino} datasync={}", args.datasync));
        reply.ok();
    }

    fn opendir(&self, _: &Context<'_>, ino: u64, _: &Open, reply: ReplyOpen) {
        match self.state().children(ino) {
            Ok(_) => reply.opened(0, 0),
            Err(e) => reply.error(e),
        }
    }

    fn readdir(&self, _: &Context<'_>, ino: u64, args: &Read, mut reply: ReplyDirectory) {
        let state = self.state();
        let Ok(children) = state.children(ino) else {
            return reply.error(Errno::ENOTDIR);
        };
        let parent = state.node(ino).map_or(ROOT_ID, |n| n.parent);
        let mut entries = vec![
            (ino, FileType::Directory, OsString::from(".")),
            (parent, FileType::Directory, OsString::from("..")),
        ];
        for (name, &child) in children {
            let kind = state
                .node(child)
                .ok()
                .and_then(|n| FileType::from_mode(n.attr.mode))
                .unwrap_or(FileType::RegularFile);
            entries.push((child, kind, name.clone()));
        }
        let skip = usize::try_from(args.offset).unwrap();
        for (i, (child, kind, name)) in entries.iter().enumerate().skip(skip) {
            if !reply.push(*child, i as u64 + 1, *kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&self, _: &Context<'_>, _: u64, _: &Release, reply: ReplyEmpty) {
        reply.ok();
    }

    fn statfs(&self, _: &Context<'_>, _: u64, reply: ReplyStatfs) {
        reply.statfs(&Statfs {
            blocks: 1000,
            bfree: 500,
            bavail: 500,
            files: 100,
            ffree: 50,
            bsize: 4096,
            namelen: 255,
            frsize: 4096,
        });
    }

    fn create(&self, _: &Context<'_>, parent: u64, args: &Create<'_>, reply: ReplyCreate) {
        let file_mode = 0o100_000 | args.mode & 0o7777;
        let made = self.state().add(
            parent,
            args.name,
            Kind::File(Vec::new()),
            file_mode,
            self.owner,
        );
        let fh = self.new_fh();
        let mut state = self.state();
        match made.and_then(|ino| Ok(state.node(ino)?.attr)) {
            Ok(attr) => {
                let delivery = reply.created(&self.entry(attr), fh, 0);
                state.count(attr.ino, delivery);
            }
            Err(e) => reply.error(e),
        }
    }
}

/// How long a test may hold a mount: its operations take milliseconds, so only a session
/// that stopped answering makes a test wait this long.
const DEADLINE: Duration = Duration::from_secs(30);

/// Whether a [`Watchdog`] aborted a mount: the tests after it fail at once, rather than
/// each waiting out the deadline.
static ABORTED: AtomicBool = AtomicBool::new(false);

/// Aborts the connection of the mount at a test's folder once [`DEADLINE`] passes, unless
/// dropped first: the calls waiting in the mount then fail (`ENOTCONN`), the workers end,
/// and the test fails rather than hangs. Through `/sys/fs/fuse/connections`, whose folder
/// of a connection belongs to the user who mounted it; where that is not mounted, nothing.
struct Watchdog {
    _stop: Sender<()>,
}

impl Watchdog {
    /// Watches the folder `point`, the test's own, mounted or about to be.
    fn new(point: &Path) -> Watchdog {
        let (stop, stopped) = channel::<()>();
        let point = point.to_owned();
        std::thread::spawn(move || {
            if stopped.recv_timeout(DEADLINE) != Err(RecvTimeoutError::Timeout) {
                return;
            }
            ABORTED.store(true, Ordering::SeqCst);
            // Whatever FUSE mount is at the test's own folder is the test's.
            match device_of(&point) {
                Some((major, minor)) => {
                    let id = (major << 20) | minor;
                    eprintln!("the test ran past {DEADLINE:?}: aborting connection {id}");
                    let abort = format!("/sys/fs/fuse/connections/{id}/abort");
                    if let Err(e) = fs::write(&abort, "1") {
                        eprintln!("{abort}: {e}");
                    }
                }
                None => eprintln!("the test ran past {DEADLINE:?}, its mount gone"),
            }
        });
        Watchdog { _stop: stop }
    }
}

/// The device (major, minor) of the FUSE mount at `point`, as `/proc/self/mountinfo` says.
fn device_of(point: &Path) -> Option<(u32, u32)> {
    let info = fs::read_to_string("/proc/self/mountinfo").ok()?;
    let point = point.to_str()?;
    info.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(' ').collect();
        let fstype = fields.iter().skip_while(|&&f| f != "-").nth(1)?;
        if fields.get(4) != Some(&point) || !fstype.starts_with("fuse") {
            return None;
        }
        let (major, minor) = fields.get(2)?.split_once(':')?;
        Some((major.parse().ok()?, minor.parse().ok()?))
    })
}

/// A mount of [`MemFs`] for one test, unmounted when dropped, even on a failure.
struct TestMount {
    dir: PathBuf,
    mounted: Option<urd_fuse::Mounted>,
    state: Arc<Mutex<State>>,
    _watchdog: Watchdog,
    /// Dropped last, once the mount is gone.
    _one_at_a_time: MutexGuard<'static, ()>,
}

/// Held by a test for as long as it mounts: see the top of the file. Fails if an earlier
/// test's mount stopped answering.
fn one_at_a_time() -> MutexGuard<'static, ()> {
    static MOUNTING: Mutex<()> = Mutex::new(());
    let guard = MOUNTING.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(
        !ABORTED.load(Ordering::SeqCst),
        "an earlier test's mount stopped answering"
    );
    guard
}

/// A new folder of the test's own under the build's folder for tests.
fn test_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("urd-fuse-mounts")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(&dir).unwrap()
}

fn empty_state(owner: (u32, u32)) -> State {
    let mut nodes = BTreeMap::new();
    nodes.insert(
        ROOT_ID,
        Node {
            attr: Attr {
                ino: ROOT_ID,
                atime: T0,
                mtime: T0,
                ctime: T0,
                mode: 0o040_755,
                nlink: 2,
                uid: owner.0,
                gid: owner.1,
                blksize: 4096,
                ..Attr::default()
            },
            kind: Kind::Dir(BTreeMap::new()),
            parent: ROOT_ID,
        },
    );
    State {
        nodes,
        next_ino: ROOT_ID + 1,
        next_fh: 0,
        calls: Vec::new(),
        held: None,
        backing: None,
        passthrough: Vec::new(),
        lookups: BTreeMap::new(),
        bad_forgets: Vec::new(),
    }
}

impl TestMount {
    /// Mounts a new, empty [`MemFs`] whose kernel caches last `ttl`; `None` if mounts
    /// can't be made here.
    fn new(name: &str, ttl: Duration, config: &Config) -> Option<TestMount> {
        if !can_mount() {
            return None;
        }
        let serial = one_at_a_time();
        let dir = test_dir(name);
        let point = dir.join("mnt");
        fs::create_dir(&point).unwrap();
        let meta = fs::metadata(&point).unwrap();
        let ids = (meta.uid(), meta.gid());
        let state = Arc::new(Mutex::new(empty_state(ids)));
        let fs = MemFs {
            state: state.clone(),
            ttl,
            owner: ids,
            connection: OnceLock::new(),
        };
        let options = MountOptions::new()
            .fsname("urd-fuse-test")
            .subtype("memfs")
            .default_permissions();
        let watchdog = Watchdog::new(&point);
        let mounted = mount(&point, &options, config, fs).unwrap();
        Some(TestMount {
            _watchdog: watchdog,
            dir,
            mounted: Some(mounted),
            state,
            _one_at_a_time: serial,
        })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join("mnt").join(name)
    }

    fn connection(&self) -> &Connection {
        self.mounted.as_ref().unwrap().connection()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Unmounts, waits for the session, and checks that nothing is left mounted.
    fn unmount(mut self) {
        self.mounted.take().unwrap().unmount().unwrap();
        assert!(!mounted_at(&self.dir.join("mnt")), "still mounted");
        let bad = self.state().bad_forgets.clone();
        assert_eq!(
            bad,
            Vec::<String>::new(),
            "the kernel forgot references it never took"
        );
    }
}

impl Drop for TestMount {
    fn drop(&mut self) {
        // Dropping the mount unmounts it lazily, whatever the test did.
        drop(self.mounted.take());
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Whether something is mounted at `point`, as `/proc/self/mountinfo` says.
fn mounted_at(point: &Path) -> bool {
    let info = fs::read_to_string("/proc/self/mountinfo").unwrap();
    let point = point.to_str().unwrap();
    info.lines()
        .any(|line| line.split(' ').nth(4) == Some(point))
}

fn ttl0() -> Config {
    Config::default()
}

#[test]
fn files_are_created_written_read_renamed_and_removed() {
    let Some(m) = TestMount::new("files", Duration::ZERO, &ttl0()) else {
        return;
    };
    assert!(mounted_at(&m.dir.join("mnt")));
    fs::write(m.path("a"), b"hello").unwrap();
    assert_eq!(fs::read(m.path("a")).unwrap(), b"hello");
    let mut f = OpenOptions::new().append(true).open(m.path("a")).unwrap();
    f.write_all(b", world").unwrap();
    drop(f);
    assert_eq!(fs::read_to_string(m.path("a")).unwrap(), "hello, world");
    assert_eq!(fs::metadata(m.path("a")).unwrap().len(), 12);
    fs::rename(m.path("a"), m.path("b")).unwrap();
    assert_eq!(
        fs::metadata(m.path("a")).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(fs::read(m.path("b")).unwrap(), b"hello, world");
    let names: Vec<_> = fs::read_dir(m.path(""))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["b"]);
    fs::remove_file(m.path("b")).unwrap();
    assert_eq!(fs::read_dir(m.path("")).unwrap().count(), 0);
    let st = rustix::fs::statvfs(m.path("").as_path()).unwrap();
    assert_eq!((st.f_blocks, st.f_bfree, st.f_namemax), (1000, 500, 255));
    m.unmount();
}

#[test]
fn a_rename_that_must_not_replace_refuses_an_existing_name() {
    let Some(m) = TestMount::new("noreplace", Duration::ZERO, &ttl0()) else {
        return;
    };
    fs::write(m.path("a"), b"a").unwrap();
    fs::write(m.path("b"), b"b").unwrap();
    let noreplace = |from: &str, to: &str| {
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            m.path(from),
            rustix::fs::CWD,
            m.path(to),
            rustix::fs::RenameFlags::NOREPLACE,
        )
    };
    assert_eq!(noreplace("a", "b"), Err(rustix::io::Errno::EXIST));
    assert_eq!(fs::read(m.path("b")).unwrap(), b"b");
    noreplace("a", "c").unwrap();
    assert_eq!(fs::read(m.path("c")).unwrap(), b"a");
    let calls = m.state().calls.clone();
    assert!(calls.contains(&"rename flags=1".to_owned()), "{calls:?}");
    m.unmount();
}

#[test]
fn directories_and_symbolic_links_are_made_listed_and_removed() {
    let Some(m) = TestMount::new("dirs", Duration::ZERO, &ttl0()) else {
        return;
    };
    fs::create_dir(m.path("d")).unwrap();
    fs::write(m.path("d/inner"), b"x").unwrap();
    assert!(fs::metadata(m.path("d")).unwrap().is_dir());
    assert_eq!(
        fs::remove_dir(m.path("d")).unwrap_err().raw_os_error(),
        Some(Errno::ENOTEMPTY.raw())
    );
    std::os::unix::fs::symlink("d/inner", m.path("link")).unwrap();
    assert_eq!(fs::read_link(m.path("link")).unwrap(), Path::new("d/inner"));
    assert_eq!(fs::read(m.path("link")).unwrap(), b"x");
    assert!(
        fs::symlink_metadata(m.path("link"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let mut names: Vec<_> = fs::read_dir(m.path(""))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["d", "link"]);
    fs::remove_file(m.path("d/inner")).unwrap();
    fs::remove_dir(m.path("d")).unwrap();
    fs::remove_file(m.path("link")).unwrap();
    assert_eq!(fs::read_dir(m.path("")).unwrap().count(), 0);
    m.unmount();
}

#[test]
fn attributes_are_set_and_syncs_reach_the_filesystem() {
    let Some(m) = TestMount::new("setattr", Duration::ZERO, &ttl0()) else {
        return;
    };
    fs::write(m.path("f"), b"0123456789").unwrap();
    let f = OpenOptions::new().write(true).open(m.path("f")).unwrap();
    f.set_len(4).unwrap();
    f.sync_all().unwrap();
    drop(f);
    assert_eq!(fs::read(m.path("f")).unwrap(), b"0123");
    fs::set_permissions(m.path("f"), fs::Permissions::from_mode(0o600)).unwrap();
    let meta = fs::metadata(m.path("f")).unwrap();
    assert_eq!(meta.mode(), 0o100_600);
    assert_eq!(meta.len(), 4);
    let calls = m.state().calls.clone();
    assert!(calls.iter().any(|c| c.starts_with("fsync ")), "{calls:?}");
    m.unmount();
}

#[test]
fn a_reply_held_by_the_filesystem_is_answered_from_another_thread() {
    let Some(m) = TestMount::new("held", Duration::ZERO, &ttl0()) else {
        return;
    };
    fs::write(m.path("slow"), b"slow contents").unwrap();
    let (tx, held) = channel();
    m.state().held = Some(tx);
    let path = m.path("slow");
    let reader = std::thread::spawn(move || fs::read(path));
    let (reply, entry) = held.recv_timeout(DEADLINE).unwrap();
    // The other operations go on while the lookup waits.
    fs::write(m.path("other"), b"o").unwrap();
    assert_eq!(fs::read(m.path("other")).unwrap(), b"o");
    let state = m.state.clone();
    std::thread::spawn(move || {
        let mut state = state.lock().unwrap();
        let delivery = reply.entry(&entry);
        assert_eq!(delivery, Delivery::Delivered);
        state.count(entry.ino, delivery);
    })
    .join()
    .unwrap();
    assert_eq!(reader.join().unwrap().unwrap(), b"slow contents");
    m.state().held = None;
    m.unmount();
}

#[test]
fn an_answer_the_kernel_no_longer_waits_for_is_lost() {
    let Some(m) = TestMount::new("lost", Duration::ZERO, &ttl0()) else {
        return;
    };
    fs::write(m.path("slow"), b"slow contents").unwrap();
    let (tx, held) = channel();
    m.state().held = Some(tx);
    let path = m.path("slow");
    let reader = std::thread::spawn(move || fs::read(path));
    let (reply, entry) = held.recv_timeout(DEADLINE).unwrap();
    // The lookups from now on are answered at once.
    m.state().held = None;
    match m.connection().resend() {
        Ok(()) => {
            // The kernel queued the lookup again under a new unique, answered at once, and
            // no longer waits for the first: an answer to it is refused (ENOENT), and hands
            // over no reference.
            assert_eq!(reader.join().unwrap().unwrap(), b"slow contents");
            let mut state = m.state();
            let delivery = reply.entry(&entry);
            assert_eq!(delivery, Delivery::Lost);
            state.count(entry.ino, delivery);
        }
        Err(e) => {
            assert!(
                !m.connection().negotiated().offers(init_flags::HAS_RESEND),
                "{e}"
            );
            eprintln!("partly skipped: the kernel can't resend its requests ({e})");
            let mut state = m.state();
            let delivery = reply.entry(&entry);
            assert_eq!(delivery, Delivery::Delivered);
            state.count(entry.ino, delivery);
            drop(state);
            assert_eq!(reader.join().unwrap().unwrap(), b"slow contents");
        }
    }
    m.unmount();
}

#[test]
fn the_kernel_drops_what_a_notification_invalidates() {
    let Some(m) = TestMount::new("inval", Duration::from_secs(3600), &ttl0()) else {
        return;
    };
    fs::write(m.path("f"), b"a").unwrap();
    let ino = fs::metadata(m.path("f")).unwrap().ino();
    // Behind the kernel's back: it still shows what it cached.
    m.state().set_contents(ino, b"abc");
    assert_eq!(fs::metadata(m.path("f")).unwrap().len(), 1);
    m.connection().inval_inode(ino, 0, 0).unwrap();
    assert_eq!(fs::metadata(m.path("f")).unwrap().len(), 3);
    assert_eq!(fs::read(m.path("f")).unwrap(), b"abc");

    // A name removed behind its back stays until invalidated.
    m.state()
        .children_mut(ROOT_ID)
        .unwrap()
        .remove(OsStr::new("f"));
    assert!(fs::metadata(m.path("f")).is_ok());
    m.connection()
        .inval_entry(ROOT_ID, OsStr::new("f"))
        .unwrap();
    assert_eq!(
        fs::metadata(m.path("f")).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    // Invalidating what the kernel doesn't hold is no error.
    m.connection()
        .inval_entry(ROOT_ID, OsStr::new("never"))
        .unwrap();
    m.connection().inval_inode(999_999, 0, 0).unwrap();

    // An epoch drops every cached name at once, where the kernel knows it.
    fs::write(m.path("g"), b"g").unwrap();
    let g = fs::metadata(m.path("g")).unwrap().ino();
    m.state()
        .children_mut(ROOT_ID)
        .unwrap()
        .remove(OsStr::new("g"));
    assert!(fs::metadata(m.path("g")).is_ok());
    match m.connection().inc_epoch() {
        Ok(()) => assert_eq!(
            fs::metadata(m.path("g")).unwrap_err().kind(),
            ErrorKind::NotFound
        ),
        Err(e) => {
            assert!(m.connection().negotiated().minor < 44, "{e}");
            m.connection().delete(ROOT_ID, g, OsStr::new("g")).unwrap();
            assert_eq!(
                fs::metadata(m.path("g")).unwrap_err().kind(),
                ErrorKind::NotFound
            );
        }
    }
    m.unmount();
}

#[test]
fn reads_go_through_a_backing_file_or_through_the_filesystem() {
    let config = Config::default().with(init_flags::PASSTHROUGH);
    let Some(m) = TestMount::new("passthrough", Duration::ZERO, &config) else {
        return;
    };
    let backing = m.dir.join("backing");
    fs::create_dir(&backing).unwrap();
    fs::write(m.path("f"), b"through or not").unwrap();
    m.state().backing = Some(backing);
    let mut contents = Vec::new();
    File::open(m.path("f"))
        .unwrap()
        .read_to_end(&mut contents)
        .unwrap();
    assert_eq!(contents, b"through or not");
    let outcomes = m.state().passthrough.clone();
    let negotiated = *m.connection().negotiated();
    // Passed through with CAP_SYS_ADMIN; refused with EPERM without it, or not agreed by a
    // kernel without passthrough: the reads went through the filesystem then.
    for outcome in &outcomes {
        match outcome {
            Ok(()) | Err(ErrorKind::PermissionDenied) => assert!(negotiated.passthrough()),
            Err(ErrorKind::Unsupported) => assert!(!negotiated.passthrough()),
            Err(other) => panic!("open_backing failed with {other:?}"),
        }
    }
    assert_ne!(outcomes, []);
    eprintln!(
        "passthrough agreed: {}, outcomes: {outcomes:?}",
        negotiated.passthrough()
    );
    m.state().backing = None;
    m.unmount();
}

#[test]
fn a_busy_mount_is_refused_then_detached_lazily() {
    let Some(mut m) = TestMount::new("busy", Duration::ZERO, &ttl0()) else {
        return;
    };
    fs::write(m.path("f"), b"open").unwrap();
    let mut open = File::open(m.path("f")).unwrap();
    let mounted = m.mounted.take().unwrap();
    let e = mounted.unmount().unwrap_err();
    assert_eq!(e.kind(), ErrorKind::ResourceBusy, "{e}");
    // Detached at once, yet the open file is still served.
    assert!(!mounted_at(&m.dir.join("mnt")));
    let mut contents = String::new();
    open.read_to_string(&mut contents).unwrap();
    assert_eq!(contents, "open");
    drop(open);
}

#[test]
fn a_connection_taken_over_goes_on_without_a_second_init() {
    if !can_mount() {
        return;
    }
    let _one_at_a_time = one_at_a_time();
    let dir = test_dir("takeover");
    let point = dir.join("mnt");
    fs::create_dir(&point).unwrap();
    let meta = fs::metadata(&point).unwrap();
    let ids = (meta.uid(), meta.gid());
    let _watchdog = Watchdog::new(&point);
    let (mut mount, fd) = Mount::new(&point, &MountOptions::new()).unwrap();
    let session = Session::new(fd, &Config::default()).unwrap();
    // What one process hands to the next: the descriptor and the agreement's bytes.
    let bytes = session.negotiated().to_bytes();
    let fd = session.into_fd().unwrap();
    let negotiated = Negotiated::from_bytes(&bytes).unwrap();
    let state = Arc::new(Mutex::new(empty_state(ids)));
    let fs = MemFs {
        state,
        ttl: Duration::ZERO,
        owner: ids,
        connection: OnceLock::new(),
    };
    let running = Session::resume(fd, negotiated, &Config::default())
        .spawn(fs)
        .unwrap();
    fs::write(point.join("f"), b"served").unwrap();
    assert_eq!(fs::read(point.join("f")).unwrap(), b"served");
    mount.unmount().unwrap();
    running.join().unwrap();
    assert!(!mounted_at(&point));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_mount_fusermount3_refuses_is_an_error() {
    if !can_mount() {
        return;
    }
    let _one_at_a_time = one_at_a_time();
    let dir = test_dir("refused");
    let e = Mount::new(&dir.join("not-there"), &MountOptions::new()).unwrap_err();
    assert!(e.to_string().contains("fusermount3"), "{e}");
    // It gave up before sending anything.
    assert!(e.to_string().contains("it sent no descriptor"), "{e}");
    let e = Mount::new(&dir, &MountOptions::new().option("a,b")).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidInput);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn each_option_of_a_mount_is_the_option_fusermount3_takes() {
    let option = |o: &str| MountOptions::new().option(o);
    assert_eq!(MountOptions::new().fsname("urd"), option("fsname=urd"));
    assert_eq!(
        MountOptions::new().subtype("memfs"),
        option("subtype=memfs")
    );
    assert_eq!(MountOptions::new().read_only(), option("ro"));
    assert_eq!(
        MountOptions::new().default_permissions(),
        option("default_permissions")
    );
    assert_eq!(MountOptions::new().allow_other(), option("allow_other"));
    assert_ne!(MountOptions::new().read_only(), MountOptions::new());
}

/// A mount no [`Mount`] holds, unmounted lazily when dropped: so that a test that fails
/// leaves nothing mounted.
struct Left(PathBuf);

impl Drop for Left {
    fn drop(&mut self) {
        let _ = mount::unmount(&self.0, true);
    }
}

#[test]
fn a_mount_whose_process_died_is_unmounted_by_its_folder() {
    if !can_mount() {
        return;
    }
    let _one_at_a_time = one_at_a_time();
    let dir = test_dir("left");
    let point = dir.join("mnt");
    fs::create_dir(&point).unwrap();
    let _watchdog = Watchdog::new(&point);
    let (mount, fd) = Mount::new(&point, &MountOptions::new()).unwrap();
    let left = Left(point.clone());
    // What a process that dies after its start leaves: the mount, and no one to answer it.
    mount.keep();
    drop(Session::new(fd, &Config::default()).unwrap());
    let e = fs::metadata(&point).unwrap_err();
    // ENOTCONN.
    assert_eq!(e.raw_os_error(), Some(107), "{e}");
    mount::unmount(&point, true).unwrap();
    assert!(!mounted_at(&point));
    assert!(fs::metadata(&point).unwrap().is_dir());
    assert!(
        mount::unmount(&point, false).is_err(),
        "nothing is mounted there"
    );
    drop(left);
    let _ = fs::remove_dir_all(&dir);
}
