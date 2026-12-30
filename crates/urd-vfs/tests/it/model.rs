//! The VFS model test: random sequences of operations on a workspace through `RequestFs`
//! and on a file system in memory, every answer and the final trees compared.
//!
//! The test plays the kernel: it walks each path from the root by lookups, as a kernel with
//! no cache of names would, counts the lookups it was given, and forgets them all now and
//! then. It knows the inode number of every path it looked up, and checks that a path keeps
//! its number while its entry lives: across renames, forgets, the core dropping inodes past
//! its bound, and reopenings of the workspace from its overlay.
//!
//! The base is generated too: files, executables, links and directories over a few names,
//! so that operations meet the base's entries as often as their own; and so are a few other
//! bases made from it by small edits (an entry put, removed, a line of a file changed), to
//! which the workspace moves now and then. The model merges as the core must: the same rules
//! on its own trees, the same line merge. The test also plays the kernel's caches: what it
//! looked up, the attributes and contents it got and the listings it read since the last
//! change it made; after a move, every one of them that changed must be named to
//! invalidate, and none that didn't. A change the kernel made names nothing, but the inode
//! of a file copied into the overlay while a handle was given the cache's file to pass reads
//! through.
//!
//! A fixed run of cases is part of the normal tests; `URD_VFS_MODEL_CASES` runs more (and
//! `URD_VFS_MODEL_OPS` makes each longer).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "a test, which panics on a failure"
)]

use crate::support;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;
use support::{BaseItem, MemVfs, Place, build_base, runtime};
use urd_types::changeset::FileKind;
use urd_types::id::{ContentId, TreeId};
use urd_types::path::RepoPath;
use urd_vfs::{
    Attr, Change, Conflict, ConflictKind, DirEntry, Errno, FileInfo, Invalidation, JournalKind,
    JournalToken, Kind, MemSource, MoveLabels, OpenFlags, Options, ROOT, RenameFlags, RequestFs,
    SetAttr, TimeSet,
};

// ----- the model -----

#[derive(Clone, Debug, PartialEq, Eq)]
enum MNode {
    File {
        data: Vec<u8>,
        perm: u16,
        /// The time a setattr set, until the content changes.
        mtime: Option<SystemTime>,
    },
    Dir {
        /// By key (the name, folded where case doesn't count): the name and the node.
        entries: BTreeMap<String, (String, u64)>,
        perm: u16,
        mtime: Option<SystemTime>,
    },
    Link {
        target: Vec<u8>,
        mtime: Option<SystemTime>,
    },
}

#[derive(Clone, Debug)]
struct MHandle {
    node: u64,
    read: bool,
    write: bool,
    append: bool,
}

#[derive(Clone, Debug)]
struct Model {
    nodes: BTreeMap<u64, MNode>,
    next: u64,
    ci: bool,
    /// Every change, as the journal names it.
    journal: Vec<(String, String)>,
}

const MROOT: u64 = 0;

fn key(ci: bool, name: &str) -> String {
    if ci {
        name.to_lowercase()
    } else {
        name.to_owned()
    }
}

impl Model {
    fn new(base: &BTreeMap<String, BaseItem>, ci: bool) -> Self {
        let mut model = Self {
            nodes: BTreeMap::new(),
            next: 1,
            ci,
            journal: Vec::new(),
        };
        model.nodes.insert(
            MROOT,
            MNode::Dir {
                entries: BTreeMap::new(),
                perm: 0o755,
                mtime: None,
            },
        );
        for (path, item) in base {
            let (parent, name) = split(path);
            let dir = model.resolve(parent).unwrap();
            let node = match item {
                BaseItem::File { exec, data } => MNode::File {
                    data: data.clone(),
                    perm: if *exec { 0o755 } else { 0o644 },
                    mtime: None,
                },
                BaseItem::Link(target) => MNode::Link {
                    target: target.clone(),
                    mtime: None,
                },
                BaseItem::Dir => MNode::Dir {
                    entries: BTreeMap::new(),
                    perm: 0o755,
                    mtime: None,
                },
            };
            model.insert(dir, name, node);
        }
        model.journal.clear();
        model
    }

    fn insert(&mut self, dir: u64, name: &str, node: MNode) -> u64 {
        let id = self.next;
        self.next += 1;
        self.nodes.insert(id, node);
        let k = key(self.ci, name);
        let Some(MNode::Dir { entries, mtime, .. }) = self.nodes.get_mut(&dir) else {
            panic!("not a dir");
        };
        entries.insert(k, (name.to_owned(), id));
        *mtime = None;
        id
    }

    fn entries(&self, dir: u64) -> Result<&BTreeMap<String, (String, u64)>, Errno> {
        match self.nodes.get(&dir) {
            Some(MNode::Dir { entries, .. }) => Ok(entries),
            _ => Err(Errno::NotDir),
        }
    }

    fn lookup(&self, dir: u64, name: &str) -> Result<(String, u64), Errno> {
        self.entries(dir)?
            .get(&key(self.ci, name))
            .cloned()
            .ok_or(Errno::NoEnt)
    }

    fn resolve(&self, path: &str) -> Result<u64, Errno> {
        let mut at = MROOT;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            at = self.lookup(at, name)?.1;
        }
        Ok(at)
    }

    /// The path of a node, if it is in the tree.
    fn path_of(&self, node: u64) -> Option<String> {
        if node == MROOT {
            return Some(String::new());
        }
        let mut stack = vec![(MROOT, String::new())];
        while let Some((dir, path)) = stack.pop() {
            for (name, id) in self.entries(dir).unwrap().values() {
                let child = join(&path, name);
                if *id == node {
                    return Some(child);
                }
                if matches!(self.nodes[id], MNode::Dir { .. }) {
                    stack.push((*id, child));
                }
            }
        }
        None
    }

    fn is_under(&self, node: u64, ancestor: u64) -> bool {
        let (Some(path), Some(top)) = (self.path_of(node), self.path_of(ancestor)) else {
            return false;
        };
        path == top || top.is_empty() || path.starts_with(&format!("{top}/"))
    }

    fn log(&mut self, kind: &str, path: Option<String>) {
        if let Some(path) = path
            && !path.is_empty()
        {
            self.journal.push((kind.to_owned(), path));
        }
    }

    fn remove_entry(&mut self, dir: u64, name: &str) {
        let k = key(self.ci, name);
        if let Some(MNode::Dir { entries, mtime, .. }) = self.nodes.get_mut(&dir) {
            entries.remove(&k);
            *mtime = None;
        }
    }

    /// The files of the tree: path to what a status sees.
    fn files(&self) -> BTreeMap<String, FileInfo> {
        let mut files = BTreeMap::new();
        let mut stack = vec![(MROOT, String::new())];
        while let Some((dir, path)) = stack.pop() {
            for (name, id) in self.entries(dir).unwrap().values() {
                let child = join(&path, name);
                match &self.nodes[id] {
                    MNode::File { data, perm, .. } => {
                        let kind = if perm & 0o100 == 0 {
                            FileKind::Regular
                        } else {
                            FileKind::Executable
                        };
                        files.insert(child, info(kind, data));
                    }
                    MNode::Link { target, .. } => {
                        files.insert(child, info(FileKind::Symlink, target));
                    }
                    MNode::Dir { .. } => stack.push((*id, child)),
                }
            }
        }
        files
    }
}

fn info(kind: FileKind, bytes: &[u8]) -> FileInfo {
    FileInfo {
        kind,
        content: ContentId::of(bytes),
        size: bytes.len() as u64,
    }
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// The changes between two sets of files, as a status gives them.
fn diff(before: &BTreeMap<String, FileInfo>, after: &BTreeMap<String, FileInfo>) -> Vec<Change> {
    let paths: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let mut changes: Vec<Change> = paths
        .into_iter()
        .filter_map(|path| {
            let (b, a) = (before.get(path).copied(), after.get(path).copied());
            (b != a).then(|| Change {
                path: RepoPath::new(path.clone()).unwrap(),
                before: b,
                after: a,
            })
        })
        .collect();
    changes.sort_by(|x, y| x.path.cmp(&y.path));
    changes
}

// ----- the operations -----

#[derive(Clone, Debug)]
enum Op {
    Create {
        path: String,
        perm: u16,
        exclusive: bool,
        truncate: bool,
    },
    Open {
        path: String,
        read: bool,
        write: bool,
        truncate: bool,
        append: bool,
    },
    Write {
        h: usize,
        offset: u64,
        data: Vec<u8>,
    },
    Read {
        h: usize,
        offset: u64,
        size: u32,
    },
    Truncate {
        path: String,
        size: u64,
    },
    Chmod {
        path: String,
        perm: u16,
    },
    Touch {
        path: String,
        secs: u64,
    },
    Rename {
        from: String,
        to: String,
        flags: u8,
    },
    Unlink(String),
    Mkdir(String, u16),
    Rmdir(String),
    Symlink(String, String),
    Readlink(String),
    Readdir(String, bool),
    Getattr(String),
    Release(usize),
    Fsync(usize),
    Flush(usize),
    Forget,
    Token,
    Since(usize),
    Status,
    Reopen,
    /// A move of the base to one of the other bases (0 is the first).
    Move(usize),
}

fn name(ci: bool) -> impl Strategy<Value = String> {
    let names = if ci {
        vec!["a", "A", "b", "B", "c"]
    } else {
        vec!["a", "b", "c", "d"]
    };
    select(names).prop_map(str::to_owned)
}

fn path(ci: bool) -> impl Strategy<Value = String> {
    vec(name(ci), 1..=3).prop_map(|names| names.join("/"))
}

fn perm() -> impl Strategy<Value = u16> {
    select(vec![0o644, 0o755, 0o600, 0o700, 0o444])
}

/// An offset in a file: mostly near its start, sometimes far past it.
fn offset() -> impl Strategy<Value = u64> {
    prop_oneof![8 => 0..48_u64, 1 => 65_500..65_600_u64]
}

/// A line of text.
fn line() -> impl Strategy<Value = Vec<u8>> {
    select(vec!["one\n", "two\n", "three\n", "x\n", "y\n", "z"])
        .prop_map(|line| line.as_bytes().to_vec())
}

/// Lines of text.
fn text(lines: std::ops::Range<usize>) -> impl Strategy<Value = Vec<u8>> {
    vec(line(), lines).prop_map(|lines| lines.concat())
}

/// What a write writes: bytes, or lines.
fn written() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![3 => vec(any::<u8>(), 1..24), 2 => text(1..3)]
}

fn op(ci: bool) -> impl Strategy<Value = Op> {
    // A move may bring a name that differs from one of the workspace's only by case: the
    // core doesn't look for those, so the variant ignoring case doesn't move.
    prop_oneof![
        2 => (0..4_usize).prop_map(move |k| if ci { Op::Status } else { Op::Move(k) }),
        4 => (path(ci), perm(), any::<bool>(), any::<bool>()).prop_map(|(path, perm, exclusive, truncate)| Op::Create { path, perm, exclusive, truncate }),
        4 => (path(ci), any::<bool>(), any::<bool>(), any::<bool>(), any::<bool>()).prop_map(|(path, read, write, truncate, append)| Op::Open { path, read: read || !write, write, truncate, append }),
        6 => (0..8_usize, offset(), written()).prop_map(|(h, offset, data)| Op::Write { h, offset, data }),
        3 => (0..8_usize, offset(), 0..64_u32).prop_map(|(h, offset, size)| Op::Read { h, offset, size }),
        2 => (path(ci), 0..40_u64).prop_map(|(path, size)| Op::Truncate { path, size }),
        1 => (path(ci), perm()).prop_map(|(path, perm)| Op::Chmod { path, perm }),
        1 => (path(ci), 0..1000_u64).prop_map(|(path, secs)| Op::Touch { path, secs }),
        4 => (path(ci), path(ci), 0..4_u8).prop_map(|(from, to, flags)| Op::Rename { from, to, flags }),
        2 => path(ci).prop_map(Op::Unlink),
        3 => (path(ci), perm()).prop_map(|(path, perm)| Op::Mkdir(path, perm | 0o700)),
        2 => path(ci).prop_map(Op::Rmdir),
        1 => (path(ci), path(ci)).prop_map(|(path, target)| Op::Symlink(path, target)),
        1 => path(ci).prop_map(Op::Readlink),
        2 => (path(ci), any::<bool>()).prop_map(|(path, plus)| Op::Readdir(path, plus)),
        2 => path(ci).prop_map(Op::Getattr),
        2 => (0..8_usize).prop_map(Op::Release),
        1 => (0..8_usize).prop_map(Op::Fsync),
        1 => (0..8_usize).prop_map(Op::Flush),
        1 => Just(Op::Forget),
        1 => Just(Op::Token),
        1 => (0..4_usize).prop_map(Op::Since),
        1 => Just(Op::Status),
        1 => Just(Op::Reopen),
    ]
}

fn base_item() -> impl Strategy<Value = BaseItem> {
    let data = prop_oneof![vec(any::<u8>(), 0..40), text(0..6)];
    prop_oneof![
        4 => (any::<bool>(), data).prop_map(|(exec, data)| BaseItem::File { exec, data }),
        1 => path(false).prop_map(|target| BaseItem::Link(target.into_bytes())),
        2 => Just(BaseItem::Dir),
    ]
}

fn base_items() -> impl Strategy<Value = Vec<(String, BaseItem)>> {
    vec((path(false), base_item()), 0..12)
}

/// A small edit that makes another base from one.
#[derive(Clone, Debug)]
enum Edit {
    Put(String, BaseItem),
    Remove(String),
    /// Puts `line` in place of the line `index` (of the lines it has) of the file `file`
    /// (of the files the base has).
    Line {
        file: usize,
        index: usize,
        line: Vec<u8>,
    },
}

fn edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        2 => (path(false), base_item()).prop_map(|(path, item)| Edit::Put(path, item)),
        1 => path(false).prop_map(Edit::Remove),
        4 => (0..12_usize, 0..8_usize, line()).prop_map(|(file, index, line)| Edit::Line { file, index, line }),
    ]
}

/// The edits of the other bases.
fn targets() -> impl Strategy<Value = Vec<Vec<Edit>>> {
    vec(vec(edit(), 1..6), 1..=3)
}

/// The items of `base` changed by `edits`.
fn edited(base: &BTreeMap<String, BaseItem>, edits: &[Edit]) -> Vec<(String, BaseItem)> {
    let mut items = base.clone();
    for edit in edits {
        match edit {
            Edit::Put(path, item) => {
                items.insert(path.clone(), item.clone());
            }
            Edit::Remove(path) => {
                let below = format!("{path}/");
                items.retain(|at, _| at != path && !at.starts_with(&below));
            }
            Edit::Line { file, index, line } => {
                let files: Vec<String> = items
                    .iter()
                    .filter(|(_, item)| matches!(item, BaseItem::File { .. }))
                    .map(|(path, _)| path.clone())
                    .collect();
                if files.is_empty() {
                    continue;
                }
                let path = &files[file % files.len()];
                let Some(BaseItem::File { data, .. }) = items.get_mut(path) else {
                    continue;
                };
                let mut lines: Vec<Vec<u8>> = data
                    .split_inclusive(|&byte| byte == b'\n')
                    .map(<[u8]>::to_vec)
                    .collect();
                if lines.is_empty() {
                    lines.push(line.clone());
                } else {
                    let at = index % lines.len();
                    lines[at].clone_from(line);
                }
                *data = lines.concat();
            }
        }
    }
    items.into_iter().collect()
}

// ----- the harness: the kernel -----

/// What the kernel holds in its caches: the answers it got since the last change it made.
#[derive(Default)]
struct KernelCache {
    /// Lookups: the number found, or none.
    entries: BTreeMap<(u64, String), Option<u64>>,
    attrs: BTreeMap<u64, Attr>,
    /// Contents read: the pages of a file the kernel holds, and its size, modelled as the
    /// whole of it.
    reads: BTreeMap<u64, Vec<u8>>,
    links: BTreeMap<u64, Vec<u8>>,
    listings: BTreeMap<u64, BTreeMap<String, (u64, Kind)>>,
}

impl KernelCache {
    fn clear(&mut self) {
        *self = Self::default();
    }
}

/// What a move changed, for the journal's answers after it.
#[derive(Clone, Debug)]
struct MoveMark {
    /// The paths where the two bases differ.
    region: BTreeSet<String>,
    /// The paths whose file, or whose change against the base, the move changed.
    changed: BTreeSet<String>,
}

struct Harness {
    place: Place,
    vfs: Option<MemVfs>,
    model: Model,
    base_files: BTreeMap<String, FileInfo>,
    /// The items of the base the workspace is on.
    base: BTreeMap<String, BaseItem>,
    /// The bases it may move to: the first, then the others.
    targets: Vec<(TreeId, BTreeMap<String, BaseItem>)>,
    max_merge: u64,
    kernel: KernelCache,
    /// The moves made, which the model's journal names by their index.
    moves: Vec<MoveMark>,
    /// The handles: the core's (inode, handle), the model's.
    handles: Vec<(u64, u64, MHandle)>,
    /// The lookups the core gave, by inode.
    lookups: BTreeMap<u64, u64>,
    /// The inode number of each path looked up, while its entry lives.
    known: BTreeMap<String, u64>,
    /// The model's node of each inode number the core gave: a number never names another.
    owners: BTreeMap<u64, u64>,
    /// The tokens taken: the core's, and the length of the model's journal then.
    tokens: Vec<(JournalToken, usize)>,
    /// The inodes a handle was given the cache's file of, to pass reads through.
    backed: BTreeSet<u64>,
    log: Vec<String>,
}

fn same<T: PartialEq + std::fmt::Debug>(what: &str, core: &T, model: &T, log: &[String]) {
    assert_eq!(
        core,
        model,
        "{what}: the core and the model differ after:\n{}",
        log.join("\n")
    );
}

impl Harness {
    fn vfs(&self) -> &MemVfs {
        self.vfs.as_ref().unwrap()
    }

    /// Looks `path` up from the root, as the kernel would, and checks each answer against
    /// the model: the inode, or the error both give.
    async fn walk(&mut self, path: &str) -> Result<(u64, u64), Errno> {
        let mut ino = ROOT;
        let mut node = MROOT;
        let mut at = String::new();
        for name in path.split('/').filter(|name| !name.is_empty()) {
            let found = self.vfs().lookup(ino, name.as_bytes()).await;
            let expected = self.model.lookup(node, name);
            match (found, expected) {
                (Ok(entry), Ok((real, id))) => {
                    *self.lookups.entry(entry.attr.ino).or_default() += 1;
                    self.kernel
                        .entries
                        .insert((ino, name.to_owned()), Some(entry.attr.ino));
                    self.kernel.attrs.insert(entry.attr.ino, entry.attr);
                    at = join(&at, &real);
                    self.check_number(&at, entry.attr.ino);
                    self.check_attr(&entry.attr, id);
                    ino = entry.attr.ino;
                    node = id;
                }
                (Err(e), Err(m)) => {
                    same(&format!("lookup {path}"), &e, &m, &self.log);
                    if e == Errno::NoEnt {
                        self.kernel.entries.insert((ino, name.to_owned()), None);
                    }
                    return Err(e);
                }
                (found, expected) => panic!(
                    "lookup {name} in {path}: core {found:?}, model {expected:?}, after:\n{}",
                    self.log.join("\n")
                ),
            }
        }
        Ok((ino, node))
    }

    fn check_number(&mut self, path: &str, ino: u64) {
        if let Some(known) = self.known.get(path) {
            assert_eq!(
                *known,
                ino,
                "{path} changed its number, after:\n{}",
                self.log.join("\n")
            );
        }
        self.known.insert(path.to_owned(), ino);
    }

    fn check_attr(&self, attr: &Attr, node: u64) {
        let (kind, size, perm, mtime) = match &self.model.nodes[&node] {
            MNode::File { data, perm, mtime } => (Kind::File, data.len() as u64, *perm, *mtime),
            MNode::Dir { perm, mtime, .. } => (Kind::Dir, 0, *perm, *mtime),
            MNode::Link { target, mtime } => (Kind::Symlink, target.len() as u64, 0o777, *mtime),
        };
        same("kind", &attr.kind, &kind, &self.log);
        same("size", &attr.size, &size, &self.log);
        same("perm", &attr.perm, &perm, &self.log);
        if let Some(mtime) = mtime {
            same("mtime", &attr.mtime, &mtime, &self.log);
        }
    }

    /// Forgets the numbers of `path` and below: its entry is gone.
    fn drop_known(&mut self, path: &str) {
        let below = format!("{path}/");
        self.known
            .retain(|known, _| known != path && !known.starts_with(&below));
    }

    /// Moves the numbers of `from` and below to `to`.
    fn move_known(&mut self, from: &str, to: &str) {
        let below = format!("{from}/");
        let moved: Vec<(String, u64)> = self
            .known
            .iter()
            .filter(|(known, _)| *known == from || known.starts_with(&below))
            .map(|(known, ino)| (format!("{to}{}", &known[from.len()..]), *ino))
            .collect();
        self.known
            .retain(|known, _| known != from && !known.starts_with(&below));
        self.known.extend(moved);
    }

    /// Resolves the directory of `path` in both, and gives its name.
    async fn parent<'p>(&mut self, path: &'p str) -> Result<(u64, u64, &'p str), Errno> {
        let (dir, name) = split(path);
        let (ino, node) = self.walk(dir).await?;
        Ok((ino, node, name))
    }

    fn handle(&self, h: usize) -> Option<usize> {
        if self.handles.is_empty() {
            None
        } else {
            Some(h % self.handles.len())
        }
    }

    async fn run(&mut self, op: &Op) {
        self.log.push(format!("{op:?}"));
        self.run_op(op).await;
        if !matches!(op, Op::Move(_)) {
            self.check_copies(op);
        }
        let changes = match op {
            Op::Open {
                write, truncate, ..
            } => *write || *truncate,
            Op::Create { .. }
            | Op::Write { .. }
            | Op::Truncate { .. }
            | Op::Chmod { .. }
            | Op::Touch { .. }
            | Op::Rename { .. }
            | Op::Unlink(_)
            | Op::Mkdir(..)
            | Op::Rmdir(_)
            | Op::Symlink(..)
            | Op::Forget
            | Op::Reopen => true,
            _ => false,
        };
        if changes {
            // The kernel made the change, and keeps its caches right by itself: the model
            // of them starts again.
            self.kernel.clear();
        }
    }

    async fn run_op(&mut self, op: &Op) {
        match op {
            Op::Create {
                path,
                perm,
                exclusive,
                truncate,
            } => {
                let Ok((dir, mdir, name)) = self.parent(path).await else {
                    return;
                };
                let flags = OpenFlags {
                    read: true,
                    write: true,
                    append: false,
                    truncate: *truncate,
                    exclusive: *exclusive,
                };
                let core = self
                    .vfs()
                    .create(dir, name.as_bytes(), u32::from(*perm), flags)
                    .await;
                let model = self.model_create(mdir, name, *perm, *exclusive, *truncate);
                match (core, model) {
                    (Ok((entry, opened)), Ok(node)) => {
                        *self.lookups.entry(entry.attr.ino).or_default() += 1;
                        let real = self.model.path_of(node).unwrap();
                        self.check_number(&real, entry.attr.ino);
                        self.check_attr(&entry.attr, node);
                        let handle = MHandle {
                            node,
                            read: true,
                            write: true,
                            append: false,
                        };
                        self.note_backing(entry.attr.ino, &opened);
                        self.handles.push((entry.attr.ino, opened.fh, handle));
                    }
                    (core, model) => same(
                        &format!("create {path}"),
                        &core.map(|_| ()),
                        &model.map(|_| ()),
                        &self.log,
                    ),
                }
            }
            Op::Open {
                path,
                read,
                write,
                truncate,
                append,
            } => {
                let Ok((ino, node)) = self.walk(path).await else {
                    return;
                };
                let flags = OpenFlags {
                    read: *read,
                    write: *write,
                    append: *append,
                    truncate: *truncate,
                    exclusive: false,
                };
                let core = self.vfs().open(ino, flags).await;
                let model = self.model_open(node, *truncate);
                same(
                    &format!("open {path}"),
                    &core.as_ref().map(|_| ()).map_err(|e| *e),
                    &model,
                    &self.log,
                );
                if let Ok(opened) = core {
                    let handle = MHandle {
                        node,
                        read: *read,
                        write: *write,
                        append: *append,
                    };
                    self.note_backing(ino, &opened);
                    self.handles.push((ino, opened.fh, handle));
                }
            }
            Op::Write { h, offset, data } => {
                let Some(h) = self.handle(*h) else { return };
                let (ino, fh, handle) = self.handles[h].clone();
                let core = self.vfs().write(ino, fh, *offset, data).await;
                let model = if handle.write {
                    let path = self.model.path_of(handle.node);
                    let Some(MNode::File {
                        data: bytes, mtime, ..
                    }) = self.model.nodes.get_mut(&handle.node)
                    else {
                        panic!("a handle on a file")
                    };
                    let at = if handle.append {
                        bytes.len()
                    } else {
                        usize::try_from(*offset).unwrap()
                    };
                    if bytes.len() < at + data.len() {
                        bytes.resize(at + data.len(), 0);
                    }
                    bytes[at..at + data.len()].copy_from_slice(data);
                    *mtime = None;
                    self.model.log("modified", path);
                    Ok(u32::try_from(data.len()).unwrap())
                } else {
                    Err(Errno::BadF)
                };
                same("write", &core, &model, &self.log);
            }
            Op::Read { h, offset, size } => {
                let Some(h) = self.handle(*h) else { return };
                let (ino, fh, handle) = self.handles[h].clone();
                let core = self.vfs().read(ino, fh, *offset, *size).await;
                let model = if handle.read {
                    let MNode::File { data, .. } = &self.model.nodes[&handle.node] else {
                        panic!("a handle on a file")
                    };
                    if core.is_ok() {
                        self.kernel.reads.insert(ino, data.clone());
                    }
                    let start = usize::try_from(*offset).unwrap().min(data.len());
                    let end = (start + *size as usize).min(data.len());
                    Ok(data[start..end].to_vec())
                } else {
                    Err(Errno::BadF)
                };
                same("read", &core, &model, &self.log);
            }
            Op::Truncate { path, size } => {
                let set = SetAttr {
                    size: Some(*size),
                    ..SetAttr::default()
                };
                self.setattr(path, set).await;
            }
            Op::Chmod { path, perm } => {
                let set = SetAttr {
                    perm: Some(*perm),
                    ..SetAttr::default()
                };
                self.setattr(path, set).await;
            }
            Op::Touch { path, secs } => {
                let set = SetAttr {
                    mtime: Some(TimeSet::At(UNIX_EPOCH + Duration::from_secs(*secs))),
                    ..SetAttr::default()
                };
                self.setattr(path, set).await;
            }
            Op::Rename { from, to, flags } => self.rename(from, to, *flags).await,
            Op::Unlink(path) => {
                let Ok((dir, mdir, name)) = self.parent(path).await else {
                    return;
                };
                let core = self.vfs().unlink(dir, name.as_bytes()).await;
                let model = match self.model.lookup(mdir, name) {
                    Err(e) => Err(e),
                    Ok((_, id)) if matches!(self.model.nodes[&id], MNode::Dir { .. }) => {
                        Err(Errno::IsDir)
                    }
                    Ok((real, id)) => {
                        let gone = self.model.path_of(id).unwrap();
                        self.model.remove_entry(mdir, &real);
                        self.model.log("removed", Some(gone.clone()));
                        self.drop_known(&gone);
                        Ok(())
                    }
                };
                same(&format!("unlink {path}"), &core, &model, &self.log);
            }
            Op::Mkdir(path, perm) => {
                let Ok((dir, mdir, name)) = self.parent(path).await else {
                    return;
                };
                let core = self
                    .vfs()
                    .mkdir(dir, name.as_bytes(), u32::from(*perm))
                    .await;
                let model = match self.model.lookup(mdir, name) {
                    Ok(_) => Err(Errno::Exist),
                    Err(Errno::NoEnt) => {
                        let node = MNode::Dir {
                            entries: BTreeMap::new(),
                            perm: *perm,
                            mtime: None,
                        };
                        let id = self.model.insert(mdir, name, node);
                        self.model.log("created", self.model.path_of(id));
                        Ok(id)
                    }
                    Err(e) => Err(e),
                };
                self.check_entry(&format!("mkdir {path}"), core, model);
            }
            Op::Rmdir(path) => {
                let Ok((dir, mdir, name)) = self.parent(path).await else {
                    return;
                };
                let core = self.vfs().rmdir(dir, name.as_bytes()).await;
                let model = match self.model.lookup(mdir, name) {
                    Err(e) => Err(e),
                    Ok((real, id)) => match &self.model.nodes[&id] {
                        MNode::Dir { entries, .. } if entries.is_empty() => {
                            let gone = self.model.path_of(id).unwrap();
                            self.model.remove_entry(mdir, &real);
                            self.model.log("removed", Some(gone.clone()));
                            self.drop_known(&gone);
                            Ok(())
                        }
                        MNode::Dir { .. } => Err(Errno::NotEmpty),
                        _ => Err(Errno::NotDir),
                    },
                };
                same(&format!("rmdir {path}"), &core, &model, &self.log);
            }
            Op::Symlink(path, target) => {
                let Ok((dir, mdir, name)) = self.parent(path).await else {
                    return;
                };
                let core = self
                    .vfs()
                    .symlink(dir, name.as_bytes(), target.as_bytes())
                    .await;
                let model = match self.model.lookup(mdir, name) {
                    Ok(_) => Err(Errno::Exist),
                    Err(Errno::NoEnt) => {
                        let node = MNode::Link {
                            target: target.clone().into_bytes(),
                            mtime: None,
                        };
                        let id = self.model.insert(mdir, name, node);
                        self.model.log("created", self.model.path_of(id));
                        Ok(id)
                    }
                    Err(e) => Err(e),
                };
                self.check_entry(&format!("symlink {path}"), core, model);
            }
            Op::Readlink(path) => {
                let Ok((ino, node)) = self.walk(path).await else {
                    return;
                };
                let core = self.vfs().readlink(ino).await;
                if let Ok(target) = &core {
                    self.kernel.links.insert(ino, target.clone());
                }
                let model = match &self.model.nodes[&node] {
                    MNode::Link { target, .. } => Ok(target.clone()),
                    _ => Err(Errno::Inval),
                };
                same(&format!("readlink {path}"), &core, &model, &self.log);
            }
            Op::Readdir(path, plus) => {
                let Ok((ino, node)) = self.walk(path).await else {
                    return;
                };
                self.readdir(path, ino, node, *plus).await;
            }
            Op::Getattr(path) => {
                let Ok((ino, node)) = self.walk(path).await else {
                    return;
                };
                let attr = self.vfs().getattr(ino).await.unwrap();
                self.kernel.attrs.insert(ino, attr);
                self.check_attr(&attr, node);
            }
            Op::Release(h) => {
                let Some(h) = self.handle(*h) else { return };
                let (ino, fh, _) = self.handles.remove(h);
                self.vfs().release(ino, fh).await.unwrap();
            }
            Op::Fsync(h) => {
                let Some(h) = self.handle(*h) else { return };
                let (ino, fh, _) = self.handles[h].clone();
                self.vfs().fsync(ino, fh, false).await.unwrap();
            }
            Op::Flush(h) => {
                let Some(h) = self.handle(*h) else { return };
                let (ino, fh, _) = self.handles[h].clone();
                self.vfs().flush(ino, fh).await.unwrap();
            }
            Op::Forget => {
                for (ino, count) in std::mem::take(&mut self.lookups) {
                    self.vfs().forget(ino, count);
                }
            }
            Op::Token => {
                let token = self.vfs().token();
                self.tokens.push((token, self.model.journal.len()));
            }
            Op::Since(t) => {
                if self.tokens.is_empty() {
                    return;
                }
                let (token, mark) = self.tokens[t % self.tokens.len()];
                let since = self.vfs().since(token);
                assert!(since.complete, "since {token}: not complete");
                let notified: BTreeSet<String> = since
                    .entries
                    .iter()
                    .filter(|entry| entry.kind == JournalKind::Notified)
                    .map(|entry| entry.path.as_str().to_owned())
                    .collect();
                let core: BTreeSet<(String, String)> = since
                    .entries
                    .iter()
                    .filter(|entry| entry.kind != JournalKind::Notified)
                    .flat_map(|entry| {
                        let kind = match &entry.kind {
                            JournalKind::Created => "created",
                            JournalKind::Removed => "removed",
                            JournalKind::Modified => "modified",
                            JournalKind::Renamed { .. } => "renamed",
                            JournalKind::Notified => "notified",
                        };
                        let mut named = vec![(kind.to_owned(), entry.path.as_str().to_owned())];
                        if let JournalKind::Renamed { from } = &entry.kind {
                            named.push(("renamed-from".to_owned(), from.as_str().to_owned()));
                        }
                        named
                    })
                    .collect();
                let model: BTreeSet<(String, String)> = self.model.journal[mark..]
                    .iter()
                    .filter(|(kind, _)| kind != "moved")
                    .cloned()
                    .collect();
                same(&format!("since {token}"), &core, &model, &self.log);
                // A move's entries: each in what the two bases changed, and every path
                // whose file or change the move changed at or below one.
                let marks: Vec<&MoveMark> = self.model.journal[mark..]
                    .iter()
                    .filter(|(kind, _)| kind == "moved")
                    .map(|(_, index)| &self.moves[index.parse::<usize>().unwrap()])
                    .collect();
                for path in &notified {
                    assert!(
                        marks.iter().any(|mark| mark.region.contains(path)),
                        "since {token}: {path} is named, and no move changed it, after:\n{}",
                        self.log.join("\n")
                    );
                }
                for mark in &marks {
                    for path in &mark.changed {
                        assert!(
                            notified.iter().any(|named| covers(named, path)),
                            "since {token}: a move changed {path}, and the journal doesn't say, after:\n{}",
                            self.log.join("\n")
                        );
                    }
                }
                let touched: Vec<String> = model
                    .iter()
                    .map(|(_, path)| path.clone())
                    .chain(notified.iter().cloned())
                    .collect();
                let status = self.vfs().status_since(token).await.unwrap();
                assert!(status.complete);
                let expected: Vec<Change> = diff(&self.base_files, &self.model.files())
                    .into_iter()
                    .filter(|change| {
                        let path = change.path.as_str();
                        touched
                            .iter()
                            .any(|t| path == t || path.starts_with(&format!("{t}/")))
                    })
                    .collect();
                same("status since", &status.changes, &expected, &self.log);
            }
            Op::Status => self.check_status().await,
            Op::Reopen => {
                let vfs = self.vfs.take().unwrap();
                vfs.sync().await.unwrap();
                drop(vfs);
                self.vfs = Some(self.place.open().await);
                self.handles.clear();
                self.lookups.clear();
                self.backed.clear();
                // The model's handles are gone with the core's: their files too, if unlinked.
            }
            Op::Move(target) => {
                let target = target % self.targets.len();
                self.move_to(target).await;
            }
        }
    }

    /// Notes the inode `ino` if `opened` gave the cache's file to pass reads through.
    fn note_backing(&mut self, ino: u64, opened: &urd_vfs::Opened) {
        if opened.keep_cache && opened.backing.is_some() {
            self.backed.insert(ino);
        }
    }

    /// Checks what the core named after `op`, a change the kernel made or none: at most
    /// the inode of a file the op copied into the overlay, while a handle could pass reads
    /// through the cache's file.
    fn check_copies(&self, op: &Op) {
        let copies = matches!(
            op,
            Op::Create { .. } | Op::Open { .. } | Op::Write { .. } | Op::Truncate { .. }
        );
        for invalidation in self.vfs().take_invalidations() {
            assert!(
                copies
                    && matches!(invalidation, Invalidation::Inode { ino } if self.backed.contains(&ino)),
                "{invalidation:?} is named, and no move or copy made it stale, after:\n{}",
                self.log.join("\n")
            );
        }
    }

    fn check_entry(
        &mut self,
        what: &str,
        core: Result<urd_vfs::Entry, Errno>,
        model: Result<u64, Errno>,
    ) {
        match (core, model) {
            (Ok(entry), Ok(node)) => {
                *self.lookups.entry(entry.attr.ino).or_default() += 1;
                let path = self.model.path_of(node).unwrap();
                self.check_number(&path, entry.attr.ino);
                let owner = *self.owners.entry(entry.attr.ino).or_insert(node);
                assert_eq!(
                    owner,
                    node,
                    "the number {} was given again, to {path}, after:\n{}",
                    entry.attr.ino,
                    self.log.join("\n")
                );
                self.check_attr(&entry.attr, node);
            }
            (core, model) => same(what, &core.map(|_| ()), &model.map(|_| ()), &self.log),
        }
    }

    fn model_create(
        &mut self,
        dir: u64,
        name: &str,
        perm: u16,
        exclusive: bool,
        truncate: bool,
    ) -> Result<u64, Errno> {
        match self.model.lookup(dir, name) {
            Ok((_, id)) => {
                if exclusive {
                    return Err(Errno::Exist);
                }
                match &self.model.nodes[&id] {
                    MNode::Dir { .. } => Err(Errno::IsDir),
                    MNode::Link { .. } => Err(Errno::Exist),
                    MNode::File { .. } => self.model_open(id, truncate).map(|()| id),
                }
            }
            Err(Errno::NoEnt) => {
                let node = MNode::File {
                    data: Vec::new(),
                    perm,
                    mtime: None,
                };
                let id = self.model.insert(dir, name, node);
                self.model.log("created", self.model.path_of(id));
                Ok(id)
            }
            Err(e) => Err(e),
        }
    }

    fn model_open(&mut self, node: u64, truncate: bool) -> Result<(), Errno> {
        let path = self.model.path_of(node);
        match self.model.nodes.get_mut(&node).unwrap() {
            MNode::Dir { .. } => Err(Errno::IsDir),
            MNode::Link { .. } => Err(Errno::Loop),
            MNode::File { data, mtime, .. } => {
                if truncate {
                    data.clear();
                    *mtime = None;
                    self.model.log("modified", path);
                }
                Ok(())
            }
        }
    }

    async fn setattr(&mut self, path: &str, set: SetAttr) {
        let Ok((ino, node)) = self.walk(path).await else {
            return;
        };
        let core = self.vfs().setattr(ino, None, set).await;
        let at = self.model.path_of(node);
        let model = match self.model.nodes.get_mut(&node).unwrap() {
            MNode::Dir { .. } if set.size.is_some() => Err(Errno::IsDir),
            MNode::Link { .. } if set.size.is_some() => Err(Errno::Inval),
            MNode::File { data, perm, mtime } => {
                if let Some(size) = set.size {
                    data.resize(usize::try_from(size).unwrap(), 0);
                    *mtime = None;
                }
                if let Some(p) = set.perm {
                    *perm = p & 0o7777;
                }
                if let Some(TimeSet::At(time)) = set.mtime {
                    *mtime = Some(time);
                }
                Ok(())
            }
            MNode::Dir { perm, mtime, .. } => {
                if let Some(p) = set.perm {
                    *perm = p & 0o7777;
                }
                if let Some(TimeSet::At(time)) = set.mtime {
                    *mtime = Some(time);
                }
                Ok(())
            }
            MNode::Link { mtime, .. } => {
                if let Some(TimeSet::At(time)) = set.mtime {
                    *mtime = Some(time);
                }
                Ok(())
            }
        };
        let changes = set.size.is_some()
            || set.mtime.is_some()
            || (set.perm.is_some() && !matches!(self.model.nodes[&node], MNode::Link { .. }));
        if model.is_ok() && changes {
            self.model.log("modified", at);
        }
        match (core, model) {
            (Ok(attr), Ok(())) => self.check_attr(&attr, node),
            (core, model) => same(
                &format!("setattr {path} {set:?}"),
                &core.map(|_| ()),
                &model,
                &self.log,
            ),
        }
    }

    async fn rename(&mut self, from: &str, to: &str, flags: u8) {
        let flags = RenameFlags {
            no_replace: flags & 1 != 0,
            exchange: flags & 2 != 0,
        };
        let Ok((p, mp, n)) = self.parent(from).await else {
            return;
        };
        let Ok((np, mnp, nn)) = self.parent(to).await else {
            return;
        };
        let core = self
            .vfs()
            .rename(p, n.as_bytes(), np, nn.as_bytes(), flags)
            .await;
        let model = self.model_rename(mp, n, mnp, nn, flags);
        same(
            &format!("rename {from} {to} {flags:?}"),
            &core,
            &model,
            &self.log,
        );
    }

    fn model_rename(
        &mut self,
        p: u64,
        n: &str,
        np: u64,
        nn: &str,
        flags: RenameFlags,
    ) -> Result<(), Errno> {
        if flags.no_replace && flags.exchange {
            return Err(Errno::Inval);
        }
        self.model.entries(p)?;
        self.model.entries(np)?;
        let (src_name, src) = self.model.lookup(p, n)?;
        let dst = match self.model.lookup(np, nn) {
            Ok(found) => Some(found),
            Err(Errno::NoEnt) => None,
            Err(e) => return Err(e),
        };
        let is_dir = |model: &Model, id: u64| matches!(model.nodes[&id], MNode::Dir { .. });
        if is_dir(&self.model, src) && self.model.is_under(np, src) {
            return Err(Errno::Inval);
        }
        let src_path = self.model.path_of(src).unwrap();
        if flags.exchange {
            let Some((dst_name, dst)) = dst else {
                return Err(Errno::NoEnt);
            };
            if is_dir(&self.model, dst) && self.model.is_under(p, dst) {
                return Err(Errno::Inval);
            }
            if src == dst {
                return Ok(());
            }
            let dst_path = self.model.path_of(dst).unwrap();
            self.model.remove_entry(p, &src_name);
            self.model.remove_entry(np, &dst_name);
            self.put(np, &dst_name, src);
            self.put(p, &src_name, dst);
            self.model.log("renamed", Some(dst_path.clone()));
            self.model.log("renamed-from", Some(src_path.clone()));
            self.model.log("renamed", Some(src_path.clone()));
            self.model.log("renamed-from", Some(dst_path.clone()));
            // Swap the numbers of the two subtrees.
            let parked = "\u{0}parked";
            self.move_known(&src_path, parked);
            self.move_known(&dst_path, &src_path);
            self.move_known(parked, &dst_path);
            return Ok(());
        }
        if let Some((dst_name, dst)) = &dst {
            if *dst == src {
                if p == np && src_name != nn {
                    self.model.remove_entry(p, &src_name);
                    self.put(np, nn, src);
                    let to = self.model.path_of(src).unwrap();
                    self.model.log("renamed", Some(to.clone()));
                    self.model.log("renamed-from", Some(src_path.clone()));
                    self.move_known(&src_path, &to);
                }
                return Ok(());
            }
            if flags.no_replace {
                return Err(Errno::Exist);
            }
            match (is_dir(&self.model, src), is_dir(&self.model, *dst)) {
                (true, false) => return Err(Errno::NotDir),
                (false, true) => return Err(Errno::IsDir),
                _ => {}
            }
            if let MNode::Dir { entries, .. } = &self.model.nodes[dst]
                && !entries.is_empty()
            {
                return Err(Errno::NotEmpty);
            }
            let dst_path = self.model.path_of(*dst).unwrap();
            self.model.remove_entry(np, dst_name);
            self.model.log("removed", Some(dst_path.clone()));
            self.drop_known(&dst_path);
        }
        self.model.remove_entry(p, &src_name);
        self.put(np, nn, src);
        let to = self.model.path_of(src).unwrap();
        self.model.log("renamed", Some(to.clone()));
        self.model.log("renamed-from", Some(src_path.clone()));
        self.move_known(&src_path, &to);
        Ok(())
    }

    fn put(&mut self, dir: u64, name: &str, id: u64) {
        let k = key(self.model.ci, name);
        let Some(MNode::Dir { entries, mtime, .. }) = self.model.nodes.get_mut(&dir) else {
            panic!("not a dir");
        };
        entries.insert(k, (name.to_owned(), id));
        *mtime = None;
    }

    async fn readdir(&mut self, path: &str, ino: u64, node: u64, plus: bool) {
        let opened = self.vfs().opendir(ino).await;
        let expected = self.model.entries(node).map(|_| ());
        let fh = match (opened, expected) {
            (Ok(fh), Ok(())) => fh,
            (core, model) => {
                same(
                    &format!("opendir {path}"),
                    &core.map(|_| ()),
                    &model,
                    &self.log,
                );
                return;
            }
        };
        let expected = expected_listing(&self.model, node);
        // Read in pages of three entries.
        let mut listed: Vec<(String, Kind, u64, Option<Attr>)> = Vec::new();
        let mut offset = 0;
        loop {
            let mut page = Vec::new();
            let mut add = |entry: DirEntry<'_>| {
                if page.len() == 3 {
                    return false;
                }
                page.push((
                    entry.name.to_owned(),
                    entry.kind,
                    entry.ino,
                    entry.attr,
                    entry.next,
                ));
                true
            };
            self.vfs()
                .readdir(ino, fh, offset, plus, &mut add)
                .await
                .unwrap();
            let Some(last) = page.last() else { break };
            offset = last.4;
            for (name, kind, ino, attr, _) in page {
                listed.push((name, kind, ino, attr));
            }
        }
        self.vfs().releasedir(ino, fh).await.unwrap();
        let names: BTreeMap<String, Kind> = listed
            .iter()
            .map(|(name, kind, _, _)| (name.clone(), *kind))
            .collect();
        same(&format!("readdir {path}"), &names, &expected, &self.log);
        self.kernel.listings.insert(
            ino,
            listed
                .iter()
                .map(|(name, kind, number, _)| (name.clone(), (*number, *kind)))
                .collect(),
        );
        assert_eq!(
            listed.len(),
            names.len(),
            "readdir {path} listed a name twice"
        );
        for (name, _, entry_ino, attr) in listed {
            let child = join(&self.model.path_of(node).unwrap(), &name);
            self.check_number(&child, entry_ino);
            if plus {
                let attr = attr.expect("a listing with attributes");
                *self.lookups.entry(entry_ino).or_default() += 1;
                self.kernel.attrs.insert(entry_ino, attr);
                self.kernel
                    .entries
                    .insert((ino, name.clone()), Some(entry_ino));
                let (_, id) = self.model.lookup(node, &name).unwrap();
                self.check_attr(&attr, id);
            } else {
                assert!(attr.is_none());
            }
        }
    }

    async fn check_status(&mut self) {
        let status = self.vfs().status().await.unwrap();
        let expected = diff(&self.base_files, &self.model.files());
        same("status", &status.changes, &expected, &self.log);
    }

    /// Walks the whole tree of the core and checks it against the model's.
    async fn check_tree(&mut self) {
        let mut stack = vec![(String::new(), ROOT, MROOT)];
        while let Some((path, ino, node)) = stack.pop() {
            let fh = self.vfs().opendir(ino).await.unwrap();
            let mut listed = Vec::new();
            let mut add = |entry: DirEntry<'_>| {
                listed.push((entry.name.to_owned(), entry.kind, entry.ino));
                true
            };
            self.vfs()
                .readdir(ino, fh, 0, false, &mut add)
                .await
                .unwrap();
            self.vfs().releasedir(ino, fh).await.unwrap();
            let names: BTreeMap<String, Kind> =
                listed.iter().map(|(n, k, _)| (n.clone(), *k)).collect();
            same(
                &format!("the listing of {path:?}"),
                &names,
                &expected_listing(&self.model, node),
                &self.log,
            );
            for (name, kind, _) in listed {
                let child = join(&path, &name);
                let entry = self.vfs().lookup(ino, name.as_bytes()).await.unwrap();
                let (_, id) = self.model.lookup(node, &name).unwrap();
                self.check_number(&child, entry.attr.ino);
                self.check_attr(&entry.attr, id);
                match kind {
                    Kind::Dir => stack.push((child, entry.attr.ino, id)),
                    Kind::Symlink => {
                        let target = self.vfs().readlink(entry.attr.ino).await.unwrap();
                        let MNode::Link { target: m, .. } = &self.model.nodes[&id] else {
                            panic!()
                        };
                        same(&format!("the target of {child}"), &target, m, &self.log);
                    }
                    Kind::File => {
                        let opened = self
                            .vfs()
                            .open(entry.attr.ino, OpenFlags::read_only())
                            .await
                            .unwrap();
                        self.note_backing(entry.attr.ino, &opened);
                        let mut data = Vec::new();
                        loop {
                            let piece = self
                                .vfs()
                                .read(entry.attr.ino, opened.fh, data.len() as u64, 1 << 16)
                                .await
                                .unwrap();
                            if piece.is_empty() {
                                break;
                            }
                            data.extend(piece);
                        }
                        self.vfs().release(entry.attr.ino, opened.fh).await.unwrap();
                        let MNode::File { data: m, .. } = &self.model.nodes[&id] else {
                            panic!()
                        };
                        same(&format!("the content of {child}"), &data, m, &self.log);
                    }
                }
            }
        }
    }
}

// ----- moves of the base -----

/// A side's file at a path: its kind, and its bytes (a link's target).
#[derive(Clone, Debug, PartialEq, Eq)]
struct MFile {
    kind: FileKind,
    data: Vec<u8>,
}

impl MFile {
    fn info(&self) -> FileInfo {
        info(self.kind, &self.data)
    }

    fn is_link(&self) -> bool {
        self.kind == FileKind::Symlink
    }
}

/// What a base holds at `path`: its file, and whether it is a directory.
fn base_side(items: &BTreeMap<String, BaseItem>, path: &str) -> (Option<MFile>, bool) {
    match items.get(path) {
        Some(BaseItem::File { exec, data }) => (
            Some(MFile {
                kind: if *exec {
                    FileKind::Executable
                } else {
                    FileKind::Regular
                },
                data: data.clone(),
            }),
            false,
        ),
        Some(BaseItem::Link(target)) => (
            Some(MFile {
                kind: FileKind::Symlink,
                data: target.clone(),
            }),
            false,
        ),
        Some(BaseItem::Dir) => (None, true),
        None => (None, false),
    }
}

/// The names right below the directory `dir` of a base.
fn children(items: &BTreeMap<String, BaseItem>, dir: &str) -> BTreeSet<String> {
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    items
        .range(prefix.clone()..)
        .take_while(|(path, _)| path.starts_with(&prefix))
        .filter_map(|(path, _)| {
            let rest = &path[prefix.len()..];
            (!rest.is_empty() && !rest.contains('/')).then(|| rest.to_owned())
        })
        .collect()
}

/// The items of a base at `path` and below.
fn subtree(items: &BTreeMap<String, BaseItem>, path: &str) -> Vec<(String, BaseItem)> {
    let below = format!("{path}/");
    items
        .iter()
        .filter(|(at, _)| *at == path || at.starts_with(&below))
        .map(|(at, item)| (at.clone(), item.clone()))
        .collect()
}

/// Whether `named`, a path the journal names, stands for `path`: it, or a directory above.
fn covers(named: &str, path: &str) -> bool {
    named == path || path.starts_with(&format!("{named}/"))
}

/// What a merge gives for the file part of a name.
enum FileOut {
    /// The workspace's, whatever it is (maybe none).
    Local,
    /// None.
    Absent,
    /// This file.
    New(MFile),
}

/// What the model's merge reports.
#[derive(Default)]
struct MergeOut {
    conflicts: Vec<Conflict>,
    merged: Vec<String>,
}

fn conflict(
    path: &str,
    kind: ConflictKind,
    base: Option<&MFile>,
    local: Option<&MFile>,
    other: Option<&MFile>,
) -> Conflict {
    Conflict {
        path: RepoPath::new(path.to_owned()).unwrap(),
        kind,
        base: base.map(MFile::info),
        local: local.map(MFile::info),
        other: other.map(MFile::info),
    }
}

impl Model {
    /// The file the node `id` is, if it is a file or a link.
    fn file_of(&self, id: u64) -> Option<MFile> {
        match &self.nodes[&id] {
            MNode::File { data, perm, .. } => Some(MFile {
                kind: if perm & 0o100 == 0 {
                    FileKind::Regular
                } else {
                    FileKind::Executable
                },
                data: data.clone(),
            }),
            MNode::Link { target, .. } => Some(MFile {
                kind: FileKind::Symlink,
                data: target.clone(),
            }),
            MNode::Dir { .. } => None,
        }
    }

    /// The node of every path of the tree.
    fn paths(&self) -> BTreeMap<String, u64> {
        let mut paths = BTreeMap::new();
        let mut stack = vec![(MROOT, String::new())];
        while let Some((dir, path)) = stack.pop() {
            for (name, id) in self.entries(dir).unwrap().values() {
                let child = join(&path, name);
                paths.insert(child.clone(), *id);
                if matches!(self.nodes[id], MNode::Dir { .. }) {
                    stack.push((*id, child));
                }
            }
        }
        paths
    }

    fn new_file(&mut self, dir: u64, name: &str, file: &MFile) {
        let node = match file.kind {
            FileKind::Symlink => MNode::Link {
                target: file.data.clone(),
                mtime: None,
            },
            kind => MNode::File {
                data: file.data.clone(),
                perm: if kind == FileKind::Executable {
                    0o755
                } else {
                    0o644
                },
                mtime: None,
            },
        };
        self.insert(dir, name, node);
    }

    /// Puts the base's directory at `path` as `name` of `dir`, with everything below it.
    fn new_dir(&mut self, dir: u64, name: &str, items: &BTreeMap<String, BaseItem>, path: &str) {
        let node = MNode::Dir {
            entries: BTreeMap::new(),
            perm: 0o755,
            mtime: None,
        };
        let id = self.insert(dir, name, node);
        for child in children(items, path) {
            let at = join(path, &child);
            match base_side(items, &at) {
                (Some(file), _) => self.new_file(id, &child, &file),
                (None, true) => self.new_dir(id, &child, items, &at),
                (None, false) => {}
            }
        }
    }
}

impl Harness {
    /// The model's merge of the directory `dir` at `path`: base `a`, the workspace, other
    /// `b`, each side's directory there or none.
    #[allow(clippy::too_many_arguments, reason = "the three sides of a merge")]
    fn merge_dir(
        &mut self,
        dir: u64,
        path: &str,
        a_dir: bool,
        b_dir: bool,
        a: &BTreeMap<String, BaseItem>,
        b: &BTreeMap<String, BaseItem>,
        out: &mut MergeOut,
    ) {
        let mut names = BTreeSet::new();
        if a_dir {
            names.extend(children(a, path));
        }
        if b_dir {
            names.extend(children(b, path));
        }
        for name in names {
            let at = join(path, &name);
            let (af, ad) = if a_dir {
                base_side(a, &at)
            } else {
                (None, false)
            };
            let (bf, bd) = if b_dir {
                base_side(b, &at)
            } else {
                (None, false)
            };
            let a_below = if a_dir { subtree(a, &at) } else { Vec::new() };
            let b_below = if b_dir { subtree(b, &at) } else { Vec::new() };
            if a_below == b_below {
                continue;
            }
            self.merge_name(dir, &name, &at, (af, ad), (bf, bd), a, b, out);
        }
    }

    #[allow(clippy::too_many_arguments, reason = "the three sides of a merge")]
    fn merge_name(
        &mut self,
        dir: u64,
        name: &str,
        at: &str,
        (af, ad): (Option<MFile>, bool),
        (bf, bd): (Option<MFile>, bool),
        a: &BTreeMap<String, BaseItem>,
        b: &BTreeMap<String, BaseItem>,
        out: &mut MergeOut,
    ) {
        let local = self.model.lookup(dir, name).ok().map(|(_, id)| id);
        let (wf, wd) = match local {
            Some(id) if matches!(self.model.nodes[&id], MNode::Dir { .. }) => (None, Some(id)),
            Some(id) => (self.model.file_of(id), None),
            None => (None, None),
        };
        let (mut file_out, mut clash) =
            self.file_part(at, af.as_ref(), wf.as_ref(), bf.as_ref(), out);
        // The directory part.
        let mut dir_kept = false;
        let mut dir_new = false;
        if let Some(id) = wd {
            self.merge_dir(id, at, ad, bd, a, b, out);
            let empty =
                matches!(&self.model.nodes[&id], MNode::Dir { entries, .. } if entries.is_empty());
            if ad && !bd && empty {
                self.model.remove_entry(dir, name);
            } else {
                dir_kept = true;
            }
        } else if bd && !ad {
            dir_new = true;
        } else if ad && bd {
            // Removed here, changed there: each file the other side changed or made.
            let before: BTreeMap<String, BaseItem> = subtree(a, at).into_iter().collect();
            for (path, item) in subtree(b, at) {
                if matches!(item, BaseItem::Dir) || before.get(&path) == Some(&item) {
                    continue;
                }
                let (base, _) = base_side(a, &path);
                let (other, _) = base_side(b, &path);
                out.conflicts.push(conflict(
                    &path,
                    ConflictKind::RemovedLocally,
                    base.as_ref(),
                    None,
                    other.as_ref(),
                ));
            }
        }
        let file_there = match &file_out {
            FileOut::Local => wf.is_some(),
            FileOut::Absent => false,
            FileOut::New(_) => true,
        };
        if file_there && (dir_kept || dir_new) {
            if wf.is_some() {
                dir_new = false;
                clash = Some(conflict(
                    at,
                    ConflictKind::LocalFileOtherDir,
                    af.as_ref(),
                    wf.as_ref(),
                    None,
                ));
            } else {
                file_out = FileOut::Local;
                clash = Some(conflict(
                    at,
                    ConflictKind::LocalDirOtherFile,
                    af.as_ref(),
                    None,
                    bf.as_ref(),
                ));
            }
        }
        out.conflicts.extend(clash);
        let target = match file_out {
            FileOut::Local => wf.clone(),
            FileOut::Absent => None,
            FileOut::New(file) => Some(file),
        };
        if target != wf {
            match (&wf, target) {
                (Some(_), None) => self.model.remove_entry(dir, name),
                (Some(old), Some(new)) if old.is_link() == new.is_link() => {
                    let id = local.unwrap();
                    match self.model.nodes.get_mut(&id).unwrap() {
                        MNode::File { data, perm, mtime } => {
                            if *data != new.data {
                                *mtime = None;
                            }
                            data.clone_from(&new.data);
                            if old.kind != new.kind {
                                if new.kind == FileKind::Executable {
                                    *perm |= 0o111;
                                } else {
                                    *perm &= !0o111;
                                }
                            }
                        }
                        MNode::Link { target, mtime } => {
                            *mtime = None;
                            target.clone_from(&new.data);
                        }
                        MNode::Dir { .. } => unreachable!(),
                    }
                }
                (old, Some(new)) => {
                    if old.is_some() {
                        self.model.remove_entry(dir, name);
                    }
                    self.model.new_file(dir, name, &new);
                }
                (None, None) => {}
            }
        }
        if dir_new {
            self.model.new_dir(dir, name, b, at);
        }
    }

    /// The model's merge of the file part of a name: what it gives, and its conflict.
    fn file_part(
        &self,
        at: &str,
        af: Option<&MFile>,
        wf: Option<&MFile>,
        bf: Option<&MFile>,
        out: &mut MergeOut,
    ) -> (FileOut, Option<Conflict>) {
        if wf == af {
            return match bf {
                Some(file) => (FileOut::New(file.clone()), None),
                None => (FileOut::Absent, None),
            };
        }
        if bf == af || wf == bf {
            return (FileOut::Local, None);
        }
        let clash = |kind| Some(conflict(at, kind, af, wf, bf));
        let (Some(w), Some(o)) = (wf, bf) else {
            let kind = if wf.is_none() {
                ConflictKind::RemovedLocally
            } else {
                ConflictKind::RemovedInOther
            };
            return (FileOut::Local, clash(kind));
        };
        if w.is_link() || o.is_link() || af.is_some_and(MFile::is_link) {
            return (FileOut::Local, clash(ConflictKind::Link));
        }
        let ka = af.map(|file| file.kind);
        let kind = if Some(w.kind) == ka {
            o.kind
        } else if Some(o.kind) == ka || w.kind == o.kind {
            w.kind
        } else {
            return (FileOut::Local, clash(ConflictKind::Kind));
        };
        let ca = af.map(|file| &file.data);
        let (data, conflicted) = if Some(&w.data) == ca {
            (o.data.clone(), None)
        } else if Some(&o.data) == ca || w.data == o.data {
            (w.data.clone(), None)
        } else {
            let base: &[u8] = ca.map_or(&[], Vec::as_slice);
            if [base.len(), w.data.len(), o.data.len()]
                .iter()
                .any(|len| *len as u64 > self.max_merge)
            {
                return (FileOut::Local, clash(ConflictKind::TooLarge));
            }
            // The names of the trees are never the attributes file's: the ladder takes
            // its first step alone.
            match urd_text::Ladder::default().resolve(at, base, &w.data, &o.data) {
                Err(urd_text::TextError::NotText) => {
                    return (FileOut::Local, clash(ConflictKind::Binary));
                }
                Err(_) => return (FileOut::Local, clash(ConflictKind::TooLarge)),
                Ok(merge) => {
                    if let Some(content) = merge.content() {
                        out.merged.push(at.to_owned());
                        (content, None)
                    } else {
                        let labels = MoveLabels::default();
                        let rendered = merge
                            .render(&urd_text::Labels {
                                left: &labels.local,
                                base: &labels.base,
                                right: &labels.other,
                            })
                            .unwrap();
                        (rendered, clash(ConflictKind::Markers))
                    }
                }
            }
        };
        (FileOut::New(MFile { kind, data }), conflicted)
    }

    /// Moves the base to the target `target`, in the core and in the model, and checks what
    /// each says.
    async fn move_to(&mut self, target: usize) {
        let (tree, items) = self.targets[target].clone();
        let before_files = self.model.files();
        let before_status = diff(&self.base_files, &before_files);
        let before_paths = self.model.paths();
        let a = self.base.clone();
        let mut out = MergeOut::default();
        self.merge_dir(MROOT, "", true, true, &a, &items, &mut out);

        let report = self
            .vfs()
            .move_base(tree, &MoveLabels::default())
            .await
            .unwrap();
        out.conflicts.sort_by(|x, y| {
            (x.path.as_str(), format!("{:?}", x.kind))
                .cmp(&(y.path.as_str(), format!("{:?}", y.kind)))
        });
        out.merged.sort();
        same(
            "the conflicts of the move",
            &report.conflicts,
            &out.conflicts,
            &self.log,
        );
        let merged: Vec<String> = report
            .merged
            .iter()
            .map(|path| path.as_str().to_owned())
            .collect();
        same("the files merged", &merged, &out.merged, &self.log);
        same("the base moved to", &self.vfs().base(), &tree, &self.log);

        self.base = items.clone();
        self.base_files = Model::new(&items, false).files();
        self.place.base = tree;
        // A path keeps its number while its node lives.
        let after_paths = self.model.paths();
        let gone: Vec<String> = self
            .known
            .keys()
            .filter(|path| before_paths.get(*path) != after_paths.get(*path))
            .cloned()
            .collect();
        for path in gone {
            self.known.remove(&path);
        }
        // What the journal must say.
        let after_files = self.model.files();
        // The move shows its time on what it changed, and on the directories above: the
        // model no longer knows those times.
        let mut timed = BTreeSet::new();
        for path in before_paths.keys().chain(after_paths.keys()) {
            if before_paths.get(path) != after_paths.get(path)
                || before_files.get(path) != after_files.get(path)
            {
                let mut at = path.as_str();
                timed.insert(at.to_owned());
                while let Some((up, _)) = at.rsplit_once('/') {
                    timed.insert(up.to_owned());
                    at = up;
                }
                timed.insert(String::new());
            }
        }
        for path in timed {
            let id = if path.is_empty() {
                Some(MROOT)
            } else {
                after_paths.get(&path).copied()
            };
            if let Some(node) = id.and_then(|id| self.model.nodes.get_mut(&id)) {
                match node {
                    MNode::File { mtime, .. }
                    | MNode::Dir { mtime, .. }
                    | MNode::Link { mtime, .. } => {
                        *mtime = None;
                    }
                }
            }
        }
        let after_status = diff(&self.base_files, &after_files);
        let mut changed: BTreeSet<String> = before_files
            .keys()
            .chain(after_files.keys())
            .filter(|path| before_files.get(*path) != after_files.get(*path))
            .cloned()
            .collect();
        let status_of = |status: &[Change]| -> BTreeMap<String, Change> {
            status
                .iter()
                .map(|change| (change.path.as_str().to_owned(), change.clone()))
                .collect()
        };
        let (was, now) = (status_of(&before_status), status_of(&after_status));
        changed.extend(
            was.keys()
                .chain(now.keys())
                .filter(|path| was.get(*path) != now.get(*path))
                .cloned(),
        );
        let region: BTreeSet<String> = a
            .keys()
            .chain(items.keys())
            .filter(|path| subtree(&a, path) != subtree(&items, path))
            .cloned()
            .collect();
        self.model
            .journal
            .push(("moved".to_owned(), self.moves.len().to_string()));
        self.moves.push(MoveMark { region, changed });
        self.check_kernel().await;
    }

    /// Checks what the move named to invalidate against what the kernel held: every item
    /// that changed is named (an entry, or the entry of a directory above it), and no item
    /// that didn't change is.
    async fn check_kernel(&mut self) {
        let invalidations = self.vfs().take_invalidations();
        let mut entries = BTreeSet::new();
        let mut inodes = BTreeSet::new();
        for invalidation in invalidations {
            match invalidation {
                Invalidation::Entry { parent, name } => {
                    entries.insert((parent, name.as_str().to_owned()));
                }
                Invalidation::Inode { ino } => {
                    inodes.insert(ino);
                }
            }
        }
        let cache = std::mem::take(&mut self.kernel);
        // The entry each directory was found by.
        let found_by: BTreeMap<u64, (u64, String)> = cache
            .entries
            .iter()
            .filter_map(|(key, ino)| ino.map(|ino| (ino, key.clone())))
            .collect();
        let covered = |parent: u64, name: &str| {
            let mut at = (parent, name.to_owned());
            for _ in 0..8 {
                if entries.contains(&at) {
                    return true;
                }
                match found_by.get(&at.0) {
                    Some(up) => at = up.clone(),
                    None => return false,
                }
            }
            false
        };
        let mut changed_inodes = BTreeSet::new();
        let mut unchanged_inodes = BTreeSet::new();
        // The inodes whose entries went: a directory among them shows no entries any more,
        // which the kernel may have cached, so the core may name it.
        let mut gone = BTreeSet::new();
        for ((parent, name), was) in &cache.entries {
            let now = match self.vfs().lookup(*parent, name.as_bytes()).await {
                Ok(entry) => {
                    *self.lookups.entry(entry.attr.ino).or_default() += 1;
                    Some(entry.attr.ino)
                }
                Err(_) => None,
            };
            if let Some(was) = was
                && now != Some(*was)
            {
                gone.insert(*was);
            }
            if now == *was {
                assert!(
                    !entries.contains(&(*parent, name.clone())),
                    "the entry {name} of {parent} didn't change and is named, after:\n{}",
                    self.log.join("\n")
                );
            } else {
                assert!(
                    covered(*parent, name),
                    "the entry {name} of {parent} changed ({was:?} to {now:?}) and is not named, after:\n{}",
                    self.log.join("\n")
                );
            }
        }
        for (ino, was) in &cache.attrs {
            let Ok(now) = self.vfs().getattr(*ino).await else {
                continue;
            };
            if now == *was {
                unchanged_inodes.insert(*ino);
            } else {
                changed_inodes.insert(*ino);
            }
        }
        for (ino, was) in &cache.reads {
            let Ok(attr) = self.vfs().getattr(*ino).await else {
                continue;
            };
            let Ok(opened) = self.vfs().open(*ino, OpenFlags::read_only()).await else {
                continue;
            };
            self.note_backing(*ino, &opened);
            let size = u32::try_from(attr.size).unwrap();
            let now = self.vfs().read(*ino, opened.fh, 0, size).await;
            self.vfs().release(*ino, opened.fh).await.unwrap();
            if now.as_ref() == Ok(was) {
                unchanged_inodes.insert(*ino);
            } else {
                changed_inodes.insert(*ino);
            }
        }
        for (ino, was) in &cache.links {
            match self.vfs().readlink(*ino).await {
                Ok(now) if now == *was => {
                    unchanged_inodes.insert(*ino);
                }
                Ok(_) => {
                    changed_inodes.insert(*ino);
                }
                Err(_) => {}
            }
        }
        for (ino, was) in &cache.listings {
            let Ok(fh) = self.vfs().opendir(*ino).await else {
                continue;
            };
            let mut now = BTreeMap::new();
            let mut add = |entry: DirEntry<'_>| {
                now.insert(entry.name.to_owned(), (entry.ino, entry.kind));
                true
            };
            self.vfs()
                .readdir(*ino, fh, 0, false, &mut add)
                .await
                .unwrap();
            self.vfs().releasedir(*ino, fh).await.unwrap();
            if now == *was {
                unchanged_inodes.insert(*ino);
            } else {
                changed_inodes.insert(*ino);
            }
        }
        for ino in &changed_inodes {
            assert!(
                inodes.contains(ino),
                "the inode {ino} changed and is not named, after:\n{}",
                self.log.join("\n")
            );
        }
        for ino in unchanged_inodes
            .difference(&changed_inodes)
            .filter(|ino| !gone.contains(ino))
        {
            assert!(
                !inodes.contains(ino),
                "the inode {ino} didn't change and is named, after:\n{}",
                self.log.join("\n")
            );
        }
    }
}

fn expected_listing(model: &Model, node: u64) -> BTreeMap<String, Kind> {
    model
        .entries(node)
        .unwrap()
        .values()
        .map(|(name, id)| {
            let kind = match model.nodes[id] {
                MNode::File { .. } => Kind::File,
                MNode::Dir { .. } => Kind::Dir,
                MNode::Link { .. } => Kind::Symlink,
            };
            (name.clone(), kind)
        })
        .collect()
}

/// Runs `ops` on a workspace over the base of `items`, with the other bases that `edits`
/// make from it, and checks everything.
fn check(
    items: &[(String, BaseItem)],
    edits: &[Vec<Edit>],
    ops: &[Op],
    ci: bool,
    max_clean_nodes: usize,
    max_merge: u64,
) {
    let source = MemSource::new();
    let (tree, base) = build_base(&source, items);
    let mut targets = vec![(tree, base.clone())];
    for edits in edits {
        targets.push(build_base(&source, &edited(&base, edits)));
    }
    let options = Options {
        case_insensitive: ci,
        max_clean_nodes,
        max_merge_bytes: max_merge,
        ..Options::default()
    };
    let place = Place::new("model", source, tree, options);
    runtime().block_on(async {
        let model = Model::new(&base, ci);
        let base_files = model.files();
        let mut harness = Harness {
            vfs: Some(place.open().await),
            place: place.clone(),
            model,
            base_files,
            base: base.clone(),
            targets: targets.clone(),
            max_merge,
            kernel: KernelCache::default(),
            moves: Vec::new(),
            handles: Vec::new(),
            lookups: BTreeMap::new(),
            known: BTreeMap::new(),
            owners: BTreeMap::new(),
            tokens: Vec::new(),
            backed: BTreeSet::new(),
            log: vec![
                format!("base: {base:?}"),
                format!(
                    "other bases: {:?}",
                    targets[1..]
                        .iter()
                        .map(|(_, items)| items)
                        .collect::<Vec<_>>()
                ),
            ],
        };
        for op in ops {
            harness.run(op).await;
        }
        harness.check_tree().await;
        harness.check_status().await;
        // Reopened, the workspace holds the same tree, with the same numbers.
        harness.run(&Op::Reopen).await;
        harness.check_tree().await;
        harness.check_status().await;
    });
    place.remove();
}

fn cases() -> u32 {
    std::env::var("URD_VFS_MODEL_CASES")
        .ok()
        .and_then(|cases| cases.parse().ok())
        .unwrap_or(64)
}

fn ops_len() -> usize {
    std::env::var("URD_VFS_MODEL_OPS")
        .ok()
        .and_then(|ops| ops.parse().ok())
        .unwrap_or(80)
}

/// The bound of the line merge in most runs: larger than any file the test makes.
const MERGE: u64 = 1 << 20;

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(), ..ProptestConfig::default() })]

    #[test]
    fn the_core_answers_as_the_model(items in base_items(), edits in targets(), ops in vec(op(false), 1..ops_len())) {
        check(&items, &edits, &ops, false, 1 << 20, MERGE);
    }

    #[test]
    fn the_core_answers_as_the_model_with_few_inodes_kept(items in base_items(), edits in targets(), ops in vec(op(false), 1..ops_len())) {
        check(&items, &edits, &ops, false, 2, MERGE);
    }

    #[test]
    fn the_core_answers_as_the_model_ignoring_case(items in base_items(), edits in targets(), ops in vec(op(true), 1..ops_len())) {
        check(&items, &edits, &ops, true, 1 << 20, MERGE);
    }

    #[test]
    fn the_core_merges_as_the_model_with_a_small_bound(items in base_items(), edits in targets(), ops in vec(op(false), 1..ops_len())) {
        check(&items, &edits, &ops, false, 1 << 20, 12);
    }
}

/// A file opened to read, then opened to write before a move to the same tree: the copy
/// into the overlay names the file's inode, as one a handle reads through, and the move
/// names nothing.
#[test]
fn a_copy_named_before_a_move_is_not_the_moves() {
    let empty = || BaseItem::File {
        exec: false,
        data: Vec::new(),
    };
    let items = vec![("a".to_owned(), empty()), ("c".to_owned(), empty())];
    let edits = vec![vec![Edit::Put("a".to_owned(), empty())]];
    let ops = vec![
        Op::Open {
            path: "c".to_owned(),
            read: true,
            write: false,
            truncate: false,
            append: false,
        },
        Op::Create {
            path: "c".to_owned(),
            perm: 0o644,
            exclusive: false,
            truncate: false,
        },
        Op::Read {
            h: 0,
            offset: 0,
            size: 0,
        },
        Op::Move(0),
    ];
    check(&items, &edits, &ops, false, 1 << 20, MERGE);
    check(&items, &edits, &ops, false, 2, MERGE);
}

/// A file opened to write, which a move gives the other base's content: the kernel's pages
/// of it, read again after the move, come from the cache's file, which a write then copies
/// into the overlay, naming the inode.
#[test]
fn a_copy_after_a_move_names_a_file_read_since() {
    let empty = || BaseItem::File {
        exec: false,
        data: Vec::new(),
    };
    let items = vec![("a".to_owned(), empty()), ("c/c".to_owned(), empty())];
    let edits = vec![vec![Edit::Line {
        file: 1,
        index: 0,
        line: b"one\n".to_vec(),
    }]];
    let ops = vec![
        Op::Create {
            path: "c/c".to_owned(),
            perm: 0o644,
            exclusive: false,
            truncate: false,
        },
        Op::Read {
            h: 0,
            offset: 0,
            size: 0,
        },
        Op::Move(1),
        Op::Write {
            h: 0,
            offset: 0,
            data: vec![0],
        },
    ];
    check(&items, &edits, &ops, false, 1 << 20, MERGE);
}

/// A fixed long run, the same every time.
#[test]
fn a_long_fixed_run_answers_as_the_model() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
    let rng = TestRng::from_seed(RngAlgorithm::ChaCha, &[7; 32]);
    let mut runner = TestRunner::new_with_rng(Config::default(), rng);
    let items = base_items().new_tree(&mut runner).unwrap().current();
    let edits = targets().new_tree(&mut runner).unwrap().current();
    let ops = vec(op(false), 2000)
        .new_tree(&mut runner)
        .unwrap()
        .current();
    check(&items, &edits, &ops, false, 16, MERGE);
}
