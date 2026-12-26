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
//! so that operations meet the base's entries as often as their own.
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

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;
use support::{BaseItem, MemVfs, Place, build_base, runtime};
use urd_types::changeset::FileKind;
use urd_types::id::ContentId;
use urd_types::path::RepoPath;
use urd_vfs::{
    Attr, Change, DirEntry, Errno, FileInfo, JournalKind, JournalToken, Kind, MemSource, OpenFlags,
    Options, ROOT, RenameFlags, RequestFs, SetAttr, TimeSet,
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

fn op(ci: bool) -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (path(ci), perm(), any::<bool>(), any::<bool>()).prop_map(|(path, perm, exclusive, truncate)| Op::Create { path, perm, exclusive, truncate }),
        4 => (path(ci), any::<bool>(), any::<bool>(), any::<bool>(), any::<bool>()).prop_map(|(path, read, write, truncate, append)| Op::Open { path, read: read || !write, write, truncate, append }),
        6 => (0..8_usize, offset(), vec(any::<u8>(), 1..24)).prop_map(|(h, offset, data)| Op::Write { h, offset, data }),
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
    prop_oneof![
        4 => (any::<bool>(), vec(any::<u8>(), 0..40)).prop_map(|(exec, data)| BaseItem::File { exec, data }),
        1 => path(false).prop_map(|target| BaseItem::Link(target.into_bytes())),
        2 => Just(BaseItem::Dir),
    ]
}

fn base_items() -> impl Strategy<Value = Vec<(String, BaseItem)>> {
    vec((path(false), base_item()), 0..12)
}

// ----- the harness: the kernel -----

struct Harness {
    place: Place,
    vfs: Option<MemVfs>,
    model: Model,
    base_files: BTreeMap<String, FileInfo>,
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
                    at = join(&at, &real);
                    self.check_number(&at, entry.attr.ino);
                    self.check_attr(&entry.attr, id);
                    ino = entry.attr.ino;
                    node = id;
                }
                (Err(e), Err(m)) => {
                    same(&format!("lookup {path}"), &e, &m, &self.log);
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
                let core: BTreeSet<(String, String)> = since
                    .entries
                    .iter()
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
                let model: BTreeSet<(String, String)> =
                    self.model.journal[mark..].iter().cloned().collect();
                same(&format!("since {token}"), &core, &model, &self.log);
                let touched: Vec<String> = model.iter().map(|(_, path)| path.clone()).collect();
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
                // The model's handles are gone with the core's: their files too, if unlinked.
            }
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

/// Runs `ops` on a workspace over the base of `items`, and checks everything.
fn check(items: &[(String, BaseItem)], ops: &[Op], ci: bool, max_clean_nodes: usize) {
    let source = MemSource::new();
    let (tree, base) = build_base(&source, items);
    let options = Options {
        case_insensitive: ci,
        max_clean_nodes,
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
            handles: Vec::new(),
            lookups: BTreeMap::new(),
            known: BTreeMap::new(),
            owners: BTreeMap::new(),
            tokens: Vec::new(),
            log: vec![format!("base: {base:?}")],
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

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(), ..ProptestConfig::default() })]

    #[test]
    fn the_core_answers_as_the_model(items in base_items(), ops in vec(op(false), 1..ops_len())) {
        check(&items, &ops, false, 1 << 20);
    }

    #[test]
    fn the_core_answers_as_the_model_with_few_inodes_kept(items in base_items(), ops in vec(op(false), 1..ops_len())) {
        check(&items, &ops, false, 2);
    }

    #[test]
    fn the_core_answers_as_the_model_ignoring_case(items in base_items(), ops in vec(op(true), 1..ops_len())) {
        check(&items, &ops, true, 1 << 20);
    }
}

/// A fixed long run, the same every time.
#[test]
fn a_long_fixed_run_answers_as_the_model() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
    let rng = TestRng::from_seed(RngAlgorithm::ChaCha, &[7; 32]);
    let mut runner = TestRunner::new_with_rng(Config::default(), rng);
    let items = base_items().new_tree(&mut runner).unwrap().current();
    let ops = vec(op(false), 2000)
        .new_tree(&mut runner)
        .unwrap()
        .current();
    check(&items, &ops, false, 16);
}
