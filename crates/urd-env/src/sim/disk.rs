//! The simulated disk: one per host, in memory, with what a real disk promises after a
//! crash and no more.
//!
//! # The model
//!
//! Files and directories are nodes. A **file** has a durable image and the operations made
//! since its last sync (writes and length changes), applied in order to a live image that
//! readers see. A **directory** has durable and live entries; the changes to entries
//! (creations, renames, removals) wait in a journal, in the order they were made.
//!
//! - [`File::sync_data`](crate::File::sync_data) makes the file's operations so far durable.
//! - [`Fs::sync_dir`](crate::Fs::sync_dir) makes durable every journaled change up to the
//!   last one that touches the directory, as a journaling file system commits its journal in
//!   order. A change to another directory made earlier becomes durable with it.
//! - A sync takes effect when it **returns**: inside [`Env::blocking`](crate::Env::blocking)
//!   work, that is once the work has slept its disk time. A crash before may lose what it
//!   syncs, as during a real `fsync`. Outside blocking work, a sync takes effect at once.
//! - A **crash** keeps every durable thing. Of the journal, it keeps a prefix chosen by the
//!   seed. Of each file's pending operations, it keeps a prefix too, and may tear the last
//!   kept write at a sector boundary; in the harder [`CrashMode::AnySubset`], it keeps any
//!   subset, and may tear any write it keeps.
//! - Then, if a file was longer just before the crash than what survived of it, the crash
//!   may leave a **zero tail**: with the probability [`ZERO_TAIL_CHANCE`], the seed extends
//!   the file with zeros, to a length between the two. Some file systems make a file's new
//!   length durable before its data, so a power cut leaves the part that never landed as
//!   zeros. A zero tail never shortens a file, never changes a byte that survived, and never
//!   follows a file whose operations were all synced.
//! - Then the live state becomes the durable state.
//!
//! So a new file may vanish unless its directory was synced, an unsynced rename may be
//! undone (but never half done), and unsynced data may be lost, cut, followed by zeros or,
//! in the harder mode, holed.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Component, Path};
use std::time::Duration;

use super::rng::SimRng;

/// The unit of a torn write: a crash keeps or loses each sector of a write.
pub const SECTOR_SIZE: u64 = 512;

/// The probability that a crash leaves a **zero tail** after a file.
///
/// When a file was longer just before a crash than what survived of its unsynced
/// operations, the crash may extend what survived with zeros, to a length between the two
/// that the seed picks. Some file systems make a file's new length durable before its data,
/// and a power cut then leaves the part that never landed as zeros. A zero tail never
/// shortens a file, never changes a byte that survived, and never follows a file whose
/// operations were all synced. It happens in both [`CrashMode`]s.
pub const ZERO_TAIL_CHANCE: f64 = 0.25;

/// What a crash keeps of the operations not yet synced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CrashMode {
    /// A prefix of each file's pending operations, the last kept write possibly torn.
    #[default]
    Prefix,
    /// Any subset of each file's pending operations, any kept write possibly torn. Directory
    /// changes still survive as a prefix.
    AnySubset,
}

/// The faults of one host's disk. Probabilities are per operation, and the seed decides.
///
/// They can change while a simulation runs: see `Sim::set_disk_faults`.
#[derive(Clone, Debug, PartialEq)]
pub struct DiskFaults {
    /// The probability that a read (of a file or a directory) fails.
    pub read_error: f64,
    /// The probability that a change fails: a write, a length change, or creating, renaming
    /// or removing an entry. A failed change changes nothing.
    pub write_error: f64,
    /// The probability that a sync (of a file or a directory) fails. A failed sync makes
    /// nothing durable.
    pub sync_error: f64,
    /// The size of the disk: a change that would make the files larger fails with
    /// [`io::ErrorKind::StorageFull`]. `None` for no limit.
    pub capacity: Option<u64>,
    /// The shortest time an operation other than a sync takes.
    ///
    /// Disk time passes only inside [`Env::blocking`](crate::Env::blocking) work, which
    /// sleeps the sum of its operations' times once it returns, as a thread blocked on the
    /// disk would hold its caller. Outside blocking work, operations take no time.
    pub min_latency: Duration,
    /// The longest time an operation other than a sync takes. Each takes a time in between,
    /// chosen by the seed. Note that tokio's timers round a sleep up to a whole millisecond.
    pub max_latency: Duration,
    /// The shortest time a sync takes: syncs reach the device, and are slower.
    pub min_sync_latency: Duration,
    /// The longest time a sync takes.
    pub max_sync_latency: Duration,
    /// What a crash keeps.
    pub crash_mode: CrashMode,
}

impl Default for DiskFaults {
    /// No faults, no limit, 100 µs per operation, syncs included, crashes keep prefixes.
    fn default() -> Self {
        Self {
            read_error: 0.0,
            write_error: 0.0,
            sync_error: 0.0,
            capacity: None,
            min_latency: Duration::from_micros(100),
            max_latency: Duration::from_micros(100),
            min_sync_latency: Duration::from_micros(100),
            max_sync_latency: Duration::from_micros(100),
            crash_mode: CrashMode::Prefix,
        }
    }
}

/// Formats the faults for a trace line.
impl fmt::Display for DiskFaults {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "read_error={} write_error={} sync_error={} capacity={:?} latency={:?}..{:?} \
             sync_latency={:?}..{:?} crash={:?}",
            self.read_error,
            self.write_error,
            self.sync_error,
            self.capacity,
            self.min_latency,
            self.max_latency,
            self.min_sync_latency,
            self.max_sync_latency,
            self.crash_mode
        )
    }
}

/// What a disk operation costs in time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cost {
    /// A read or a change.
    Plain,
    /// A sync.
    Sync,
}

impl DiskFaults {
    /// The range of the latency of an operation that costs `cost`.
    pub(crate) fn latency(&self, cost: Cost) -> (Duration, Duration) {
        match cost {
            Cost::Plain => (self.min_latency, self.max_latency),
            Cost::Sync => (self.min_sync_latency, self.max_sync_latency),
        }
    }
}

type NodeId = u64;

const ROOT: NodeId = 0;

enum Node {
    File(FileNode),
    Dir(DirNode),
}

#[derive(Default)]
struct FileNode {
    durable: Vec<u8>,
    live: Vec<u8>,
    pending: Vec<DataOp>,
    /// How many operations ever left `pending`, made durable or lost: the number of the
    /// first one in it.
    consumed: u64,
    /// Open handles, so that a removed file lives on while one is open.
    open: u32,
}

/// A sync that takes effect later: it makes durable what was pending when it was asked
/// for, and nothing after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SyncPoint {
    /// A file's operations, up to this number.
    File { node: NodeId, through: u64 },
    /// The journal's changes, up to this number.
    Journal { through: u64 },
}

#[derive(Default)]
struct DirNode {
    durable: BTreeMap<OsString, NodeId>,
    live: BTreeMap<OsString, NodeId>,
}

enum DataOp {
    Write { offset: u64, data: Vec<u8> },
    SetLen(u64),
}

/// A change to directory entries, waiting in the journal.
enum MetaOp {
    Link {
        dir: NodeId,
        name: OsString,
        node: NodeId,
    },
    Unlink {
        dir: NodeId,
        name: OsString,
        node: NodeId,
    },
    Rename {
        from_dir: NodeId,
        from_name: OsString,
        to_dir: NodeId,
        to_name: OsString,
        node: NodeId,
    },
}

impl MetaOp {
    fn touches(&self, dir: NodeId) -> bool {
        match self {
            Self::Link { dir: d, .. } | Self::Unlink { dir: d, .. } => *d == dir,
            Self::Rename {
                from_dir, to_dir, ..
            } => *from_dir == dir || *to_dir == dir,
        }
    }

    fn nodes(&self) -> [NodeId; 3] {
        match self {
            Self::Link { dir, node, .. } | Self::Unlink { dir, node, .. } => [*dir, *dir, *node],
            Self::Rename {
                from_dir,
                to_dir,
                node,
                ..
            } => [*from_dir, *to_dir, *node],
        }
    }
}

/// One host's disk.
pub(crate) struct Disk {
    nodes: BTreeMap<NodeId, Node>,
    next_id: NodeId,
    journal: Vec<MetaOp>,
    /// How many changes ever left the journal: the number of the first one in it.
    journal_consumed: u64,
}

fn error(kind: io::ErrorKind, message: &'static str) -> io::Error {
    io::Error::new(kind, message)
}

/// The names along `path`, from the root.
fn components(path: &Path) -> io::Result<Vec<OsString>> {
    let mut names = Vec::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => names.push(name.to_os_string()),
            Component::ParentDir | Component::Prefix(_) => {
                return Err(error(
                    io::ErrorKind::InvalidInput,
                    "simulated paths have no `..` and no drive prefix",
                ));
            }
        }
    }
    Ok(names)
}

impl Disk {
    pub(crate) fn new() -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(ROOT, Node::Dir(DirNode::default()));
        Self {
            nodes,
            next_id: ROOT + 1,
            journal: Vec::new(),
            journal_consumed: 0,
        }
    }

    fn dir(&self, id: NodeId) -> io::Result<&DirNode> {
        match self.nodes.get(&id) {
            Some(Node::Dir(dir)) => Ok(dir),
            Some(Node::File(_)) => Err(error(io::ErrorKind::NotADirectory, "not a directory")),
            None => Err(error(io::ErrorKind::NotFound, "no such directory")),
        }
    }

    fn dir_mut(&mut self, id: NodeId) -> io::Result<&mut DirNode> {
        match self.nodes.get_mut(&id) {
            Some(Node::Dir(dir)) => Ok(dir),
            Some(Node::File(_)) => Err(error(io::ErrorKind::NotADirectory, "not a directory")),
            None => Err(error(io::ErrorKind::NotFound, "no such directory")),
        }
    }

    fn file(&self, id: NodeId) -> io::Result<&FileNode> {
        match self.nodes.get(&id) {
            Some(Node::File(file)) => Ok(file),
            Some(Node::Dir(_)) => Err(error(io::ErrorKind::IsADirectory, "a directory")),
            None => Err(error(io::ErrorKind::NotFound, "no such file")),
        }
    }

    fn file_mut(&mut self, id: NodeId) -> io::Result<&mut FileNode> {
        match self.nodes.get_mut(&id) {
            Some(Node::File(file)) => Ok(file),
            Some(Node::Dir(_)) => Err(error(io::ErrorKind::IsADirectory, "a directory")),
            None => Err(error(io::ErrorKind::NotFound, "no such file")),
        }
    }

    fn is_dir(&self, id: NodeId) -> bool {
        matches!(self.nodes.get(&id), Some(Node::Dir(_)))
    }

    /// The node at `path`, in the live tree.
    fn lookup(&self, path: &Path) -> io::Result<NodeId> {
        let mut id = ROOT;
        for name in components(path)? {
            id = *self
                .dir(id)?
                .live
                .get(&name)
                .ok_or_else(|| error(io::ErrorKind::NotFound, "no such file or directory"))?;
        }
        Ok(id)
    }

    /// The directory that holds `path`, and the last name of `path`.
    fn parent(&self, path: &Path) -> io::Result<(NodeId, OsString)> {
        let mut names = components(path)?;
        let name = names
            .pop()
            .ok_or_else(|| error(io::ErrorKind::InvalidInput, "the root has no parent"))?;
        let mut id = ROOT;
        for part in names {
            id = *self
                .dir(id)?
                .live
                .get(&part)
                .ok_or_else(|| error(io::ErrorKind::NotFound, "no such directory"))?;
        }
        self.dir(id)?;
        Ok((id, name))
    }

    fn new_node(&mut self, node: Node) -> NodeId {
        let id = self.next_id;
        self.next_id += 1;
        self.nodes.insert(id, node);
        id
    }

    /// Links a new node as `name` in `dir`, in the live tree and the journal.
    fn link(&mut self, dir: NodeId, name: OsString, node: Node) -> io::Result<NodeId> {
        let id = self.new_node(node);
        self.dir_mut(dir)?.live.insert(name.clone(), id);
        self.journal.push(MetaOp::Link {
            dir,
            name,
            node: id,
        });
        Ok(id)
    }

    /// Whether opening `path` would create a file, for the faults of changes.
    pub(crate) fn would_create(&self, path: &Path) -> bool {
        self.parent(path)
            .is_ok_and(|(dir, name)| self.dir(dir).is_ok_and(|d| !d.live.contains_key(&name)))
    }

    /// Opens the file at `path`; the options have been checked.
    pub(crate) fn open(
        &mut self,
        path: &Path,
        create: bool,
        create_new: bool,
        truncate: bool,
    ) -> io::Result<NodeId> {
        let (dir, name) = self.parent(path)?;
        let existing = self.dir(dir)?.live.get(&name).copied();
        let id = match existing {
            Some(id) => {
                self.file(id)?;
                if create_new {
                    return Err(error(io::ErrorKind::AlreadyExists, "the file exists"));
                }
                if truncate {
                    self.set_len(id, 0, None)?;
                }
                id
            }
            None if create || create_new => {
                self.link(dir, name, Node::File(FileNode::default()))?
            }
            None => return Err(error(io::ErrorKind::NotFound, "no such file")),
        };
        self.file_mut(id)?.open += 1;
        Ok(id)
    }

    /// Forgets an open handle of the file `id`.
    pub(crate) fn close(&mut self, id: NodeId) {
        if let Ok(file) = self.file_mut(id) {
            file.open = file.open.saturating_sub(1);
        }
        self.collect_garbage();
    }

    /// Forgets every open handle: their process is gone.
    pub(crate) fn close_all(&mut self) {
        for node in self.nodes.values_mut() {
            if let Node::File(file) = node {
                file.open = 0;
            }
        }
        self.collect_garbage();
    }

    /// Whether `create_dir_all(path)` would create anything.
    pub(crate) fn would_create_dirs(&self, path: &Path) -> bool {
        self.lookup(path).is_err()
    }

    pub(crate) fn create_dir_all(&mut self, path: &Path) -> io::Result<()> {
        let mut id = ROOT;
        for name in components(path)? {
            let next = self.dir(id)?.live.get(&name).copied();
            id = match next {
                Some(next) => {
                    self.dir(next)?;
                    next
                }
                None => self.link(id, name, Node::Dir(DirNode::default()))?,
            };
        }
        Ok(())
    }

    pub(crate) fn read_dir(&self, path: &Path) -> io::Result<Vec<crate::DirEntry>> {
        let dir = self.dir(self.lookup(path)?)?;
        Ok(dir
            .live
            .iter()
            .map(|(name, id)| crate::DirEntry {
                name: name.clone(),
                kind: if self.is_dir(*id) {
                    crate::EntryKind::Dir
                } else {
                    crate::EntryKind::File
                },
            })
            .collect())
    }

    pub(crate) fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        let (from_dir, from_name) = self.parent(from)?;
        let node = *self
            .dir(from_dir)?
            .live
            .get(&from_name)
            .ok_or_else(|| error(io::ErrorKind::NotFound, "no such file or directory"))?;
        let (to_dir, to_name) = self.parent(to)?;
        if from_dir == to_dir && from_name == to_name {
            return Ok(());
        }
        if let Some(&target) = self.dir(to_dir)?.live.get(&to_name) {
            if self.is_dir(target) {
                return Err(error(
                    io::ErrorKind::IsADirectory,
                    "a rename can't replace a directory",
                ));
            }
            if self.is_dir(node) {
                return Err(error(
                    io::ErrorKind::NotADirectory,
                    "a directory can't replace a file",
                ));
            }
        }
        if self.is_dir(node) && self.is_within(to_dir, node) {
            return Err(error(
                io::ErrorKind::InvalidInput,
                "a directory can't move into itself",
            ));
        }
        self.dir_mut(from_dir)?.live.remove(&from_name);
        self.dir_mut(to_dir)?.live.insert(to_name.clone(), node);
        self.journal.push(MetaOp::Rename {
            from_dir,
            from_name,
            to_dir,
            to_name,
            node,
        });
        self.collect_garbage();
        Ok(())
    }

    /// Whether the directory `id` is `ancestor` or below it, in the live tree.
    fn is_within(&self, id: NodeId, ancestor: NodeId) -> bool {
        let mut stack = vec![ancestor];
        while let Some(dir) = stack.pop() {
            if dir == id {
                return true;
            }
            if let Ok(dir) = self.dir(dir) {
                stack.extend(dir.live.values().copied().filter(|&c| self.is_dir(c)));
            }
        }
        false
    }

    pub(crate) fn remove(&mut self, path: &Path, want_dir: bool) -> io::Result<()> {
        let (dir, name) = self.parent(path)?;
        let node = *self
            .dir(dir)?
            .live
            .get(&name)
            .ok_or_else(|| error(io::ErrorKind::NotFound, "no such file or directory"))?;
        match (want_dir, self.is_dir(node)) {
            (true, false) => {
                return Err(error(io::ErrorKind::NotADirectory, "not a directory"));
            }
            (false, true) => return Err(error(io::ErrorKind::IsADirectory, "a directory")),
            (true, true) if !self.dir(node)?.live.is_empty() => {
                return Err(error(
                    io::ErrorKind::DirectoryNotEmpty,
                    "the directory is not empty",
                ));
            }
            _ => {}
        }
        self.dir_mut(dir)?.live.remove(&name);
        self.journal.push(MetaOp::Unlink { dir, name, node });
        self.collect_garbage();
        Ok(())
    }

    pub(crate) fn check_dir(&self, path: &Path) -> io::Result<()> {
        self.dir(self.lookup(path)?).map(drop)
    }

    /// The sync of the directory at `path`: the journal up to its last change to the
    /// directory.
    pub(crate) fn sync_dir(&self, path: &Path) -> io::Result<SyncPoint> {
        let id = self.lookup(path)?;
        self.dir(id)?;
        let upto = self
            .journal
            .iter()
            .rposition(|op| op.touches(id))
            .map_or(0, |last| last + 1);
        Ok(SyncPoint::Journal {
            through: self.journal_consumed + upto as u64,
        })
    }

    /// The sync of the file `id`: its operations so far.
    pub(crate) fn sync_data(&self, id: NodeId) -> io::Result<SyncPoint> {
        let file = self.file(id)?;
        Ok(SyncPoint::File {
            node: id,
            through: file.consumed + file.pending.len() as u64,
        })
    }

    /// Makes durable what `point` covers and is still pending: a crash since may have taken
    /// it, and another sync made it durable already.
    pub(crate) fn commit(&mut self, point: SyncPoint) {
        match point {
            SyncPoint::File { node, through } => {
                if let Ok(FileNode {
                    durable,
                    pending,
                    consumed,
                    ..
                }) = self.file_mut(node)
                {
                    let count = usize::try_from(through.saturating_sub(*consumed))
                        .unwrap_or(usize::MAX)
                        .min(pending.len());
                    for op in pending.drain(..count) {
                        apply_part(durable, &op, None);
                    }
                    *consumed += count as u64;
                }
            }
            SyncPoint::Journal { through } => {
                let count = usize::try_from(through.saturating_sub(self.journal_consumed))
                    .unwrap_or(usize::MAX)
                    .min(self.journal.len());
                let committed: Vec<MetaOp> = self.journal.drain(..count).collect();
                for op in &committed {
                    self.apply_durable(op);
                }
                self.journal_consumed += count as u64;
                self.collect_garbage();
            }
        }
    }

    fn apply_durable(&mut self, op: &MetaOp) {
        match op {
            MetaOp::Link { dir, name, node } => {
                if let Ok(dir) = self.dir_mut(*dir) {
                    dir.durable.insert(name.clone(), *node);
                }
            }
            MetaOp::Unlink { dir, name, node } => {
                if let Ok(dir) = self.dir_mut(*dir)
                    && dir.durable.get(name) == Some(node)
                {
                    dir.durable.remove(name);
                }
            }
            MetaOp::Rename {
                from_dir,
                from_name,
                to_dir,
                to_name,
                node,
            } => {
                if let Ok(dir) = self.dir_mut(*from_dir)
                    && dir.durable.get(from_name) == Some(node)
                {
                    dir.durable.remove(from_name);
                }
                if let Ok(dir) = self.dir_mut(*to_dir) {
                    dir.durable.insert(to_name.clone(), *node);
                }
            }
        }
    }

    pub(crate) fn read_at(&self, id: NodeId, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let live = &self.file(id)?.live;
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(live.len());
        let n = buf.len().min(live.len() - start);
        buf[..n].copy_from_slice(&live[start..start + n]);
        Ok(n)
    }

    pub(crate) fn len(&self, id: NodeId) -> io::Result<u64> {
        Ok(self.file(id)?.live.len() as u64)
    }

    /// The bytes all files hold, in their live images.
    fn used(&self) -> u64 {
        self.nodes
            .values()
            .map(|node| match node {
                Node::File(file) => file.live.len() as u64,
                Node::Dir(_) => 0,
            })
            .sum()
    }

    fn check_growth(&self, id: NodeId, new_len: u64, capacity: Option<u64>) -> io::Result<()> {
        let Some(capacity) = capacity else {
            return Ok(());
        };
        let old_len = self.len(id)?;
        if new_len > old_len && self.used() + (new_len - old_len) > capacity {
            return Err(error(io::ErrorKind::StorageFull, "the disk is full"));
        }
        Ok(())
    }

    pub(crate) fn write_at(
        &mut self,
        id: NodeId,
        data: &[u8],
        offset: u64,
        capacity: Option<u64>,
    ) -> io::Result<()> {
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| error(io::ErrorKind::InvalidInput, "the write ends past 2^64"))?;
        self.check_growth(id, end.max(self.len(id)?), capacity)?;
        let file = self.file_mut(id)?;
        apply_write(&mut file.live, offset, data)?;
        file.pending.push(DataOp::Write {
            offset,
            data: data.to_vec(),
        });
        Ok(())
    }

    pub(crate) fn set_len(
        &mut self,
        id: NodeId,
        len: u64,
        capacity: Option<u64>,
    ) -> io::Result<()> {
        self.check_growth(id, len, capacity)?;
        let file = self.file_mut(id)?;
        resize(&mut file.live, len)?;
        file.pending.push(DataOp::SetLen(len));
        Ok(())
    }

    /// The live content of the file at `path`, or `None` if there is no such file.
    pub(crate) fn read_file(&self, path: &Path) -> Option<Vec<u8>> {
        let id = self.lookup(path).ok()?;
        self.file(id).ok().map(|file| file.live.clone())
    }

    /// Flips one byte of the durable image of the file at `path`, chosen by `rng`, and
    /// returns its offset; `None` if there is no such file or it is empty.
    ///
    /// The live image changes too if the file has no pending operations; otherwise the
    /// running host only sees the damage after a crash, as with a page cache.
    pub(crate) fn corrupt(&mut self, path: &Path, rng: &mut SimRng) -> Option<u64> {
        let id = self.lookup(path).ok()?;
        let file = self.file_mut(id).ok()?;
        if file.durable.is_empty() {
            return None;
        }
        let offset = rng.index(file.durable.len());
        let mask = u8::try_from(1 + rng.below(255)).unwrap_or(1);
        file.durable[offset] ^= mask;
        if file.pending.is_empty()
            && let Some(byte) = file.live.get_mut(offset)
        {
            *byte ^= mask;
        }
        Some(offset as u64)
    }

    /// A power loss: keeps what is durable and what the seed lets survive of the rest, then
    /// makes the live state the durable state. Returns what happened, for the trace.
    pub(crate) fn crash(&mut self, rng: &mut SimRng, mode: CrashMode) -> String {
        let journal = std::mem::take(&mut self.journal);
        self.journal_consumed += journal.len() as u64;
        let kept = rng.index(journal.len() + 1);
        for op in &journal[..kept] {
            self.apply_durable(op);
        }
        let mut report = vec![format!("kept {kept}/{} directory changes", journal.len())];

        let ids: Vec<NodeId> = self.nodes.keys().copied().collect();
        for id in ids {
            let Some(Node::File(file)) = self.nodes.get_mut(&id) else {
                continue;
            };
            if !file.pending.is_empty() {
                let pending = std::mem::take(&mut file.pending);
                file.consumed += pending.len() as u64;
                let outcome = survive(&mut file.durable, &pending, rng, mode);
                match zero_tail(&mut file.durable, file.live.len(), rng) {
                    Some((from, to)) => {
                        report.push(format!("node {id}: {outcome}, zero tail {from}..{to}"));
                    }
                    None => report.push(format!("node {id}: {outcome}")),
                }
            }
            file.live.clone_from(&file.durable);
            file.open = 0;
        }
        for node in self.nodes.values_mut() {
            if let Node::Dir(dir) = node {
                dir.live.clone_from(&dir.durable);
            }
        }
        self.collect_garbage();
        report.join("; ")
    }

    /// Forgets the nodes nothing can reach any more: not the live or durable tree, not the
    /// journal, not an open handle.
    fn collect_garbage(&mut self) {
        let mut reachable = std::collections::BTreeSet::new();
        let mut stack = vec![ROOT];
        for op in &self.journal {
            stack.extend(op.nodes());
        }
        for (&id, node) in &self.nodes {
            if let Node::File(file) = node
                && file.open > 0
            {
                stack.push(id);
            }
        }
        while let Some(id) = stack.pop() {
            if !reachable.insert(id) {
                continue;
            }
            if let Some(Node::Dir(dir)) = self.nodes.get(&id) {
                stack.extend(dir.live.values().chain(dir.durable.values()).copied());
            }
        }
        self.nodes.retain(|id, _| reachable.contains(id));
    }
}

/// Applies the operations of `pending` that survive a crash to `durable`, and says what
/// happened.
fn survive(durable: &mut Vec<u8>, pending: &[DataOp], rng: &mut SimRng, mode: CrashMode) -> String {
    let mut kept = 0;
    let mut torn = Vec::new();
    match mode {
        CrashMode::Prefix => {
            let count = rng.index(pending.len() + 1);
            for (i, op) in pending[..count].iter().enumerate() {
                let last = i + 1 == count;
                let cut = if last { tear(op, rng) } else { None };
                apply_part(durable, op, cut);
                kept += 1;
                torn.extend(cut);
            }
        }
        CrashMode::AnySubset => {
            for op in pending {
                if rng.chance(0.5) {
                    let cut = tear(op, rng);
                    apply_part(durable, op, cut);
                    kept += 1;
                    torn.extend(cut);
                }
            }
        }
    }
    let mut outcome = vec![format!("kept {kept}/{} operations", pending.len())];
    outcome.extend(torn.iter().map(|cut| format!("torn at {cut}")));
    outcome.join(", ")
}

/// Maybe extends `durable`, what survived of a file, with zeros, as far as `live_len`, its
/// length before the crash (see [`ZERO_TAIL_CHANCE`]). Returns the range of zeros.
fn zero_tail(durable: &mut Vec<u8>, live_len: usize, rng: &mut SimRng) -> Option<(usize, usize)> {
    let survived = durable.len();
    if live_len <= survived || !rng.chance(ZERO_TAIL_CHANCE) {
        return None;
    }
    let len = survived + 1 + rng.index(live_len - survived);
    durable.resize(len, 0);
    Some((survived, len))
}

/// Whether to tear the write `op`, and where: half the time, at a sector boundary strictly
/// inside it, if it crosses one.
fn tear(op: &DataOp, rng: &mut SimRng) -> Option<u64> {
    let DataOp::Write { offset, data } = op else {
        return None;
    };
    let end = offset + data.len() as u64;
    let first = (offset / SECTOR_SIZE + 1) * SECTOR_SIZE;
    if first >= end || !rng.chance(0.5) {
        return None;
    }
    let boundaries = (end - 1 - first) / SECTOR_SIZE + 1;
    Some(first + rng.below(boundaries) * SECTOR_SIZE)
}

/// Applies `op`, or only its bytes before the absolute offset `cut`.
fn apply_part(image: &mut Vec<u8>, op: &DataOp, cut: Option<u64>) {
    let result = match (op, cut) {
        (DataOp::Write { offset, data }, Some(cut)) => {
            let keep = usize::try_from(cut - offset).unwrap_or(data.len());
            apply_write(image, *offset, &data[..keep.min(data.len())])
        }
        _ => apply(image, op),
    };
    // Every operation was applied to the live image before, so it fits in memory.
    debug_assert!(result.is_ok());
}

fn apply(image: &mut Vec<u8>, op: &DataOp) -> io::Result<()> {
    match op {
        DataOp::Write { offset, data } => apply_write(image, *offset, data),
        DataOp::SetLen(len) => resize(image, *len),
    }
}

fn apply_write(image: &mut Vec<u8>, offset: u64, data: &[u8]) -> io::Result<()> {
    let start = usize::try_from(offset).map_err(|_| {
        error(
            io::ErrorKind::StorageFull,
            "a simulated file must fit in memory",
        )
    })?;
    let end = start + data.len();
    if image.len() < end {
        image.resize(end, 0);
    }
    image[start..end].copy_from_slice(data);
    Ok(())
}

fn resize(image: &mut Vec<u8>, len: u64) -> io::Result<()> {
    let len = usize::try_from(len).map_err(|_| {
        error(
            io::ErrorKind::StorageFull,
            "a simulated file must fit in memory",
        )
    })?;
    image.resize(len, 0);
    Ok(())
}
