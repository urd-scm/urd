//! The core: an inode table over the current snapshot, a file cache that materialises
//! contents on first open, and moving the base with the invalidations it needs.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::api::{
    Attr, DirEntry, Errno, Kind, KernelCache, Lookup, Opened, ROOT, RequestFs, nothing_cached,
};
use crate::tree::{Contents, DirNode, FileNode, Node, Snapshot};

/// How the core is set up.
#[derive(Clone, Debug)]
pub struct Options {
    /// How long the kernel may keep entries and attributes.
    pub ttl: Duration,
    /// Whether misses are answered as negative entries the kernel keeps for `ttl`.
    pub negative: bool,
    /// Whether an open lets the kernel keep the pages of an earlier open.
    pub keep_cache: bool,
    /// Where materialised files go.
    pub cache_dir: PathBuf,
}

/// How the kernel's caches are told when the base moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalidate {
    /// An entry notification per changed name, an inode notification per changed inode.
    Full,
    /// Nothing: the negative control, which the stale check must catch.
    None,
    /// One epoch increment for every entry, nothing per inode.
    Epoch,
    /// One epoch increment, and an inode notification per changed inode.
    EpochInodes,
}

impl Invalidate {
    /// Parses a mode's name.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "full" => Self::Full,
            "none" => Self::None,
            "epoch" => Self::Epoch,
            "epoch-inodes" => Self::EpochInodes,
            _ => return None,
        })
    }
}

/// What moving the base did.
#[derive(Clone, Debug, Default)]
pub struct SwitchStats {
    /// Time to diff and update the inode table.
    pub update: Duration,
    /// Time to send the notifications.
    pub notify: Duration,
    /// Entry notifications sent.
    pub entries: u64,
    /// Inode notifications sent.
    pub inodes: u64,
    /// Notifications the kernel answered with "nothing cached".
    pub uncached: u64,
    /// Notifications that failed otherwise.
    pub errors: u64,
    /// The first such failure.
    pub first_error: Option<String>,
    /// Whether an epoch increment was sent and taken.
    pub epoch: bool,
}

/// Requests served, by operation.
#[derive(Debug, Default)]
pub struct Counters {
    /// `lookup`.
    pub lookup: AtomicU64,
    /// `getattr`.
    pub getattr: AtomicU64,
    /// `readdir` calls.
    pub readdir: AtomicU64,
    /// `open`.
    pub open: AtomicU64,
    /// `read`.
    pub read: AtomicU64,
    /// `forget` calls.
    pub forget: AtomicU64,
    /// Files materialised.
    pub materialised: AtomicU64,
}

impl Counters {
    /// One line for a report.
    pub fn line(&self) -> String {
        let g = |c: &AtomicU64| c.load(Ordering::Relaxed);
        format!(
            "lookup={} getattr={} readdir={} open={} read={} forget={} materialised={}",
            g(&self.lookup),
            g(&self.getattr),
            g(&self.readdir),
            g(&self.open),
            g(&self.read),
            g(&self.forget),
            g(&self.materialised)
        )
    }
}

#[derive(Debug)]
struct Inode {
    parent: u64,
    name: Box<str>,
    node: Node,
    nlookup: u64,
}

#[derive(Debug)]
struct State {
    snapshot: Arc<Snapshot>,
    inodes: HashMap<u64, Inode>,
    names: HashMap<u64, HashMap<Box<str>, u64>>,
    next_ino: u64,
}

impl State {
    fn child_ino(&mut self, parent: u64, name: &str, node: &Node) -> u64 {
        if let Some(&ino) = self.names.get(&parent).and_then(|m| m.get(name)) {
            return ino;
        }
        let ino = self.next_ino;
        self.next_ino += 1;
        self.inodes.insert(
            ino,
            Inode {
                parent,
                name: name.into(),
                node: node.clone(),
                nlookup: 0,
            },
        );
        self.names.entry(parent).or_default().insert(name.into(), ino);
        ino
    }

    /// Removes `ino` and everything below it from the names (the kernel may still hold the
    /// inodes: they stay until forgotten).
    fn unhash(&mut self, ino: u64) {
        if let Some(children) = self.names.remove(&ino) {
            for (_, child) in children {
                self.unhash(child);
            }
        }
        if let Some(inode) = self.inodes.get(&ino) {
            let (parent, name) = (inode.parent, inode.name.clone());
            if let Some(m) = self.names.get_mut(&parent)
                && m.get(&name) == Some(&ino)
            {
                m.remove(&name);
            }
        }
        if self.inodes.get(&ino).is_some_and(|i| i.nlookup == 0) {
            self.inodes.remove(&ino);
        }
    }
}

enum Notify {
    Entry(u64, Box<str>),
    Inode(u64),
}

/// The filesystem every layer mounts.
pub struct SpikeFs {
    state: Mutex<State>,
    snapshots: Vec<Arc<Snapshot>>,
    contents: Arc<dyn Contents>,
    options: Options,
    handles: Mutex<HashMap<u64, Arc<File>>>,
    next_fh: AtomicU64,
    uid: u32,
    gid: u32,
    /// Requests served.
    pub counters: Counters,
}

impl SpikeFs {
    /// The filesystem over `snapshots[0]`.
    ///
    /// # Errors
    ///
    /// If the cache directory can't be made.
    pub fn new(
        snapshots: Vec<Arc<Snapshot>>,
        contents: Arc<dyn Contents>,
        options: Options,
    ) -> io::Result<Self> {
        fs::create_dir_all(&options.cache_dir)?;
        let first = snapshots.first().cloned().ok_or_else(|| io::Error::other("no snapshot"))?;
        let mut inodes = HashMap::new();
        inodes.insert(
            ROOT,
            Inode {
                parent: ROOT,
                name: "".into(),
                node: Node::Dir(first.root.clone()),
                nlookup: 1,
            },
        );
        // SAFETY: getuid and getgid can't fail.
        #[allow(unsafe_code)]
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        Ok(Self {
            state: Mutex::new(State {
                snapshot: first,
                inodes,
                names: HashMap::new(),
                next_ino: ROOT + 1,
            }),
            snapshots,
            contents,
            options,
            handles: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
            uid,
            gid,
            counters: Counters::default(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The snapshots the base moves through.
    pub fn snapshots(&self) -> &[Arc<Snapshot>] {
        &self.snapshots
    }

    /// The current base.
    pub fn current(&self) -> Arc<Snapshot> {
        self.state().snapshot.clone()
    }

    /// How many inodes the core holds.
    pub fn inode_count(&self) -> usize {
        self.state().inodes.len()
    }

    fn attr(&self, ino: u64, node: &Node, time: i64) -> Attr {
        Attr {
            ino,
            kind: node.kind(),
            size: node.size(),
            time,
            uid: self.uid,
            gid: self.gid,
        }
    }

    fn cache_path(&self, file: &FileNode) -> PathBuf {
        let mut name = String::with_capacity(64);
        for b in &file.key {
            name.push_str(&format!("{b:02x}"));
        }
        self.options.cache_dir.join(name)
    }

    /// The materialised file of `file`, written now if it is not yet.
    ///
    /// # Errors
    ///
    /// Those of the cache and the store.
    pub fn materialise(&self, file: &FileNode) -> io::Result<PathBuf> {
        let path = self.cache_path(file);
        if fs::metadata(&path).is_ok_and(|m| m.len() == file.size) {
            return Ok(path);
        }
        let tmp = path.with_extension(format!(
            "tmp{}",
            self.next_fh.fetch_add(1, Ordering::Relaxed)
        ));
        {
            let mut out = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
            self.contents.write_to(file, &mut out)?;
            out.flush()?;
        }
        fs::rename(&tmp, &path)?;
        self.counters.materialised.fetch_add(1, Ordering::Relaxed);
        Ok(path)
    }

    /// Moves the base to snapshot `index`, telling the kernel as `mode` says through
    /// `cache`.
    ///
    /// The inode table is updated first, under its lock; the notifications are sent after,
    /// without it, so that a request the kernel holds while it takes a notification can be
    /// answered.
    pub fn switch(&self, index: usize, mode: Invalidate, cache: &dyn KernelCache) -> SwitchStats {
        let mut stats = SwitchStats::default();
        let Some(target) = self.snapshots.get(index).cloned() else {
            stats.first_error = Some(format!("no snapshot {index}"));
            return stats;
        };
        let start = Instant::now();
        let mut notes = Vec::new();
        {
            let mut st = self.state();
            let old = st.snapshot.root.clone();
            if old.id != target.root.id {
                if let Some(root) = st.inodes.get_mut(&ROOT) {
                    root.node = Node::Dir(target.root.clone());
                }
                notes.push(Notify::Inode(ROOT));
                walk(&mut st, ROOT, &old, &target.root, self.options.negative, &mut notes);
            }
            st.snapshot = target;
        }
        stats.update = start.elapsed();
        let start = Instant::now();
        let count = |r: io::Result<()>, stats: &mut SwitchStats| match r {
            Ok(()) => {}
            Err(e) if nothing_cached(&e) => stats.uncached += 1,
            Err(e) => {
                stats.errors += 1;
                if stats.first_error.is_none() {
                    stats.first_error = Some(e.to_string());
                }
            }
        };
        if matches!(mode, Invalidate::Epoch | Invalidate::EpochInodes) {
            match cache.increment_epoch() {
                Ok(taken) => stats.epoch = taken,
                Err(e) => count(Err(e), &mut stats),
            }
        }
        for note in &notes {
            match (note, mode) {
                (Notify::Entry(parent, name), Invalidate::Full) => {
                    stats.entries += 1;
                    count(
                        cache.invalidate_entry(*parent, OsStr::from_bytes(name.as_bytes())),
                        &mut stats,
                    );
                }
                (Notify::Inode(ino), Invalidate::Full | Invalidate::EpochInodes) => {
                    stats.inodes += 1;
                    count(cache.invalidate_inode(*ino), &mut stats);
                }
                _ => {}
            }
        }
        stats.notify = start.elapsed();
        stats
    }
}

/// Updates the inodes below the loaded directory `ino` from `old` to `new`, and notes what
/// the kernel must drop. Directories that were never looked up hold nothing the kernel
/// caches, so the walk never enters them: its cost follows the diff and what is loaded.
fn walk(
    st: &mut State,
    ino: u64,
    old: &DirNode,
    new: &DirNode,
    negative: bool,
    notes: &mut Vec<Notify>,
) {
    use std::cmp::Ordering as O;
    // The kernel holds only what it looked up and has not forgotten: an inode the core made
    // for a listing, or one forgotten since, needs no notification.
    let known = |st: &State, ino: u64| st.inodes.get(&ino).is_some_and(|i| i.nlookup > 0);
    let parent_known = known(st, ino);
    let (mut i, mut j) = (0, 0);
    while i < old.children.len() || j < new.children.len() {
        let o = old.children.get(i);
        let n = new.children.get(j);
        let order = match (o, n) {
            (Some((a, _)), Some((b, _))) => a.cmp(b),
            (Some(_), None) => O::Less,
            (None, _) => O::Greater,
        };
        match order {
            O::Less => {
                let name = &o.unwrap_or_else(|| unreachable!()).0;
                if let Some(&child) = st.names.get(&ino).and_then(|m| m.get(name)) {
                    if known(st, child) {
                        notes.push(Notify::Entry(ino, name.clone()));
                    }
                    st.unhash(child);
                }
                i += 1;
            }
            O::Greater => {
                let name = &n.unwrap_or_else(|| unreachable!()).0;
                if negative && parent_known {
                    notes.push(Notify::Entry(ino, name.clone()));
                }
                j += 1;
            }
            O::Equal => {
                let (name, a) = o.unwrap_or_else(|| unreachable!());
                let b = &n.unwrap_or_else(|| unreachable!()).1;
                i += 1;
                j += 1;
                if a.same(b) {
                    continue;
                }
                let Some(&child) = st.names.get(&ino).and_then(|m| m.get(name)) else {
                    continue;
                };
                if a.kind().type_bits() != b.kind().type_bits() {
                    if known(st, child) {
                        notes.push(Notify::Entry(ino, name.clone()));
                    }
                    st.unhash(child);
                    continue;
                }
                if let Some(inode) = st.inodes.get_mut(&child) {
                    inode.node = b.clone();
                }
                if known(st, child) {
                    notes.push(Notify::Inode(child));
                }
                if let (Node::Dir(x), Node::Dir(y)) = (a, b) {
                    let (x, y) = (x.clone(), y.clone());
                    walk(st, child, &x, &y, negative, notes);
                }
            }
        }
    }
}

impl RequestFs for SpikeFs {
    fn lookup(&self, parent: u64, name: &OsStr) -> Result<Lookup, Errno> {
        self.counters.lookup.fetch_add(1, Ordering::Relaxed);
        let name = name.to_str().ok_or(libc::ENOENT)?;
        let ttl = self.options.ttl;
        let mut st = self.state();
        let time = st.snapshot.time;
        let dir = match &st.inodes.get(&parent).ok_or(libc::ESTALE)?.node {
            Node::Dir(d) => d.clone(),
            Node::File(_) => return Err(libc::ENOTDIR),
        };
        let Some(node) = dir.get(name) else {
            return if self.options.negative {
                Ok(Lookup::Missing { ttl })
            } else {
                Err(libc::ENOENT)
            };
        };
        let ino = st.child_ino(parent, name, node);
        let inode = st.inodes.get_mut(&ino).ok_or(libc::EIO)?;
        inode.nlookup += 1;
        inode.node = node.clone();
        Ok(Lookup::Found {
            attr: self.attr(ino, node, time),
            entry_ttl: ttl,
            attr_ttl: ttl,
        })
    }

    fn getattr(&self, ino: u64) -> Result<(Attr, Duration), Errno> {
        self.counters.getattr.fetch_add(1, Ordering::Relaxed);
        let st = self.state();
        let inode = st.inodes.get(&ino).ok_or(libc::ESTALE)?;
        Ok((self.attr(ino, &inode.node, st.snapshot.time), self.options.ttl))
    }

    fn readdir(
        &self,
        ino: u64,
        offset: u64,
        add: &mut dyn FnMut(&DirEntry) -> bool,
    ) -> Result<(), Errno> {
        self.counters.readdir.fetch_add(1, Ordering::Relaxed);
        let mut st = self.state();
        let inode = st.inodes.get(&ino).ok_or(libc::ESTALE)?;
        let parent = inode.parent;
        let dir = match &inode.node {
            Node::Dir(d) => d.clone(),
            Node::File(_) => return Err(libc::ENOTDIR),
        };
        // Offsets: 1 after ".", 2 after "..", 3 + i after child i.
        if offset < 1 {
            let e = DirEntry { ino, next: 1, kind: Kind::Dir, name: ".".into() };
            if !add(&e) {
                return Ok(());
            }
        }
        if offset < 2 {
            let e = DirEntry { ino: parent, next: 2, kind: Kind::Dir, name: "..".into() };
            if !add(&e) {
                return Ok(());
            }
        }
        let skip = usize::try_from(offset.saturating_sub(2)).unwrap_or(usize::MAX);
        for (i, (name, node)) in dir.children.iter().enumerate().skip(skip) {
            let child = st.child_ino(ino, name, node);
            let e = DirEntry {
                ino: child,
                next: 3 + i as u64,
                kind: node.kind(),
                name: name.clone(),
            };
            if !add(&e) {
                break;
            }
        }
        Ok(())
    }

    fn readlink(&self, ino: u64) -> Result<Vec<u8>, Errno> {
        let node = self.state().inodes.get(&ino).ok_or(libc::ESTALE)?.node.clone();
        match node {
            Node::File(f) if f.kind == Kind::Symlink => {
                self.contents.read_all(&f).map_err(|_| libc::EIO)
            }
            _ => Err(libc::EINVAL),
        }
    }

    fn open(&self, ino: u64, flags: i32) -> Result<Opened, Errno> {
        self.counters.open.fetch_add(1, Ordering::Relaxed);
        if flags & libc::O_ACCMODE != libc::O_RDONLY {
            return Err(libc::EROFS);
        }
        let node = self.state().inodes.get(&ino).ok_or(libc::ESTALE)?.node.clone();
        let file = match node {
            Node::File(f) => f,
            Node::Dir(_) => return Err(libc::EISDIR),
        };
        let path = self.materialise(&file).map_err(|_| libc::EIO)?;
        let backing = Arc::new(File::open(path).map_err(|_| libc::EIO)?);
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        self.handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(fh, backing.clone());
        Ok(Opened {
            fh,
            backing,
            keep_cache: self.options.keep_cache,
        })
    }

    fn read(&self, _ino: u64, fh: u64, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        self.counters.read.fetch_add(1, Ordering::Relaxed);
        let file = self
            .handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&fh)
            .cloned()
            .ok_or(libc::EBADF)?;
        let mut buf = vec![0u8; size as usize];
        let mut done = 0;
        while done < buf.len() {
            match file.read_at(&mut buf[done..], offset + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Err(libc::EIO),
            }
        }
        buf.truncate(done);
        Ok(buf)
    }

    fn release(&self, _ino: u64, fh: u64) {
        self.handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&fh);
    }

    fn forget(&self, ino: u64, nlookup: u64) {
        self.counters.forget.fetch_add(1, Ordering::Relaxed);
        if ino == ROOT {
            return;
        }
        let mut st = self.state();
        let Some(inode) = st.inodes.get_mut(&ino) else {
            return;
        };
        inode.nlookup = inode.nlookup.saturating_sub(nlookup);
        if inode.nlookup == 0 {
            let (parent, name) = (inode.parent, inode.name.clone());
            let hashed = st.names.get(&parent).and_then(|m| m.get(&name)) == Some(&ino);
            // A hashed inode stays (its number is the path's); an unhashed one goes.
            if !hashed {
                st.inodes.remove(&ino);
            }
        }
    }
}
