//! What a changeset imported from git stands for, kept whole, commit after commit: Urd's
//! files, the entries kept outside Urd's tree and the modes git wrote otherwise. Git's tree
//! is built from it with `urd-git`, so that its id can be compared with the commit's.
//!
//! This is the tests' own reading of what a changeset says, written from the layout of
//! `extra`, not from the code that writes it.

use std::cell::RefCell;
use std::collections::BTreeMap;

use urd_git::oid::{Kind, Oid, oid};
use urd_git::tree::{self, Entry};
use urd_types::cbor::{self, Value};
use urd_types::changeset::{Changeset, FileChange, FileKind};
use urd_types::id::ContentId;
use urd_types::path::RepoPath;
use urd_types::shard::NewObject;
use urd_types::{Domain, Hash};

use urd_import::convert::{MODES, OUTSIDE};
use urd_import::memory::MemoryRepository;
use urd_import::source::{Object, ObjectReader};

/// The content id the tests give a blob: a hash of its id, so that each blob has its own.
pub fn content_id(blob: Oid) -> ContentId {
    ContentId::from_hash(Hash::of(Domain::Content, blob.as_bytes()))
}

/// The contents asked for, by content id, and the nodes of sharded lists made.
#[derive(Default)]
pub struct Store {
    /// The blob of each content id given.
    pub blobs: RefCell<BTreeMap<ContentId, Oid>>,
    /// Every node given to a sink.
    pub nodes: RefCell<BTreeMap<Hash, Vec<u8>>>,
}

impl Store {
    /// The content id and size of the blob `id`, whose size is `size`, noted.
    pub fn content(&self, id: Oid, size: u64) -> (ContentId, u64) {
        let content = content_id(id);
        self.blobs.borrow_mut().insert(content, id);
        (content, size)
    }

    /// Keeps a node.
    pub fn sink(&self, node: NewObject) {
        assert_eq!(
            node.hash,
            node.ty.hash(&node.bytes),
            "a node with its own id"
        );
        self.nodes.borrow_mut().insert(node.hash, node.bytes);
    }

    /// The file changes of `changeset`, read from the nodes kept if they are sharded.
    pub fn file_changes(&self, changeset: &Changeset) -> BTreeMap<RepoPath, FileChange> {
        let nodes = self.nodes.borrow();
        changeset
            .file_changes
            .read(|hash| nodes.get(&hash).cloned())
            .unwrap()
    }
}

/// What a changeset imported from git stands for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Model {
    /// Urd's files: kind and blob.
    pub files: BTreeMap<RepoPath, (FileKind, Oid)>,
    /// The entries kept outside Urd's tree: mode and id.
    pub outside: BTreeMap<Vec<u8>, (String, Oid)>,
    /// The modes git wrote otherwise.
    pub modes: BTreeMap<String, String>,
}

/// One change of `outside` or `modes`: the path's bytes and, if it is put, the mode and the
/// id (none for a mode).
pub type Put = (Vec<u8>, Option<(String, Option<Oid>)>);

/// The changes of the array under `key` in `changeset`'s `extra`, in order, checked
/// against the layout: maps of `{0: path, 1: mode, 2: id}` or `{0: path}`, the path a byte
/// string for `outside`, a text for `modes`.
pub fn puts(changeset: &Changeset, key: &str) -> Vec<Put> {
    let Some(bytes) = changeset.extra.get(key) else {
        return Vec::new();
    };
    let Value::Array(items) = cbor::decode(bytes).unwrap() else {
        panic!("{key} is not an array")
    };
    assert!(
        !items.is_empty(),
        "{key} is present only when it holds a change"
    );
    let mut changes = Vec::new();
    for item in items {
        let Value::Map(fields) = item else {
            panic!("an item of {key} is not a map")
        };
        let mut fields = fields.into_iter();
        let path = match (key, fields.next()) {
            (OUTSIDE, Some((0, Value::Bytes(path)))) => path,
            (MODES, Some((0, Value::Text(path)))) => path.into_bytes(),
            other => panic!("the path of an item of {key}: {other:?}"),
        };
        let put = match fields.next() {
            None => None,
            Some((1, Value::Text(mode))) => {
                let id = match (key, fields.next()) {
                    (OUTSIDE, Some((2, Value::Bytes(id)))) => {
                        Some(Oid::from_sha1(id.try_into().unwrap()))
                    }
                    (MODES, None) => None,
                    other => panic!("the id of an item of {key}: {other:?}"),
                };
                Some((mode, id))
            }
            other => panic!("the mode of an item of {key}: {other:?}"),
        };
        assert!(fields.next().is_none(), "an item of {key} with more fields");
        changes.push((path, put));
    }
    // In Urd's order of paths, each once.
    let key_of = |path: &[u8]| -> Vec<u8> {
        path.iter()
            .map(|&b| if b == b'/' { 0 } else { b })
            .collect()
    };
    for pair in changes.windows(2) {
        assert!(
            key_of(&pair[0].0) < key_of(&pair[1].0),
            "{key} out of order: {changes:?}"
        );
    }
    changes
}

impl Model {
    /// The state after `changeset`, from this one, the state of its first parent.
    pub fn apply(&self, changeset: &Changeset, store: &Store) -> Self {
        let mut next = self.clone();
        let blobs = store.blobs.borrow();
        for (path, change) in store.file_changes(changeset) {
            match change {
                FileChange::Delete => {
                    assert!(
                        next.files.remove(&path).is_some(),
                        "{path} removed, and not a file"
                    );
                }
                FileChange::Change { content, kind, .. } => {
                    // Writing a path removes what was below it.
                    next.files.retain(|p, _| !path.is_ancestor_of(p));
                    next.files.insert(path, (kind, blobs[&content]));
                }
                FileChange::Conflict { .. } => panic!("a conflict at {path}"),
            }
        }
        for (path, put) in puts(changeset, OUTSIDE) {
            match put {
                Some((mode, id)) => {
                    next.outside.insert(path, (mode, id.unwrap()));
                }
                None => assert!(
                    next.outside.remove(&path).is_some(),
                    "{} removed from outside, and not there",
                    path.escape_ascii()
                ),
            }
        }
        for (path, put) in puts(changeset, MODES) {
            let path = String::from_utf8(path).unwrap();
            match put {
                Some((mode, _)) => {
                    next.modes.insert(path, mode);
                }
                None => assert!(
                    next.modes.remove(&path).is_some(),
                    "the mode of {path} removed, and not there"
                ),
            }
        }
        next
    }

    /// Git's tree of this state: its id, and every tree, as `(kind, bytes)`.
    pub fn git_tree(&self) -> (Oid, Vec<(Kind, Vec<u8>)>) {
        let mut root = Dir::default();
        for (path, (kind, blob)) in &self.files {
            let mode = self.modes.get(path.as_str()).map_or_else(
                || {
                    String::from_utf8(
                        match kind {
                            FileKind::Regular => tree::EntryKind::File,
                            FileKind::Executable => tree::EntryKind::Executable,
                            FileKind::Symlink => tree::EntryKind::Symlink,
                        }
                        .mode()
                        .to_vec(),
                    )
                    .unwrap()
                },
                Clone::clone,
            );
            root.put(path.as_str().as_bytes(), mode, *blob);
        }
        for (path, (mode, id)) in &self.outside {
            root.put(path, mode.clone(), *id);
        }
        let mut trees = Vec::new();
        let id = root.write(b"", &self.modes, &mut trees);
        (id, trees)
    }
}

/// A reader that notes every answer it gives: the id, and the kind of what it found.
pub struct Counting<R> {
    /// The reader read through.
    pub inner: R,
    /// Every answer given, in order.
    pub reads: Vec<(Oid, Option<Kind>)>,
}

impl<R> Counting<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            reads: Vec::new(),
        }
    }

    /// How many answers were of the kind `kind`.
    pub fn of(&self, kind: Kind) -> usize {
        self.reads.iter().filter(|(_, k)| *k == Some(kind)).count()
    }
}

impl<R: ObjectReader> ObjectReader for Counting<R> {
    fn read_many<'a, I>(
        &'a mut self,
        ids: I,
        limit: u64,
    ) -> impl Iterator<Item = Result<(Oid, Option<Object>), urd_import::error::Error>> + 'a
    where
        I: IntoIterator<Item = Oid>,
        I::IntoIter: 'a,
    {
        let reads = &mut self.reads;
        self.inner.read_many(ids, limit).inspect(move |answer| {
            if let Ok((id, object)) = answer {
                reads.push((*id, object.as_ref().map(|object| object.kind)));
            }
        })
    }
}

/// Puts the trees of `model` in `repository`; gives the id of its root.
pub fn put_model(repository: &mut MemoryRepository, model: &Model) -> Oid {
    let (id, trees) = model.git_tree();
    for (kind, bytes) in trees {
        repository.insert(kind, bytes).unwrap();
    }
    id
}

/// A directory of git's tree being built: its entries by name.
#[derive(Default)]
struct Dir {
    entries: BTreeMap<Vec<u8>, Node>,
}

enum Node {
    Leaf(String, Oid),
    Dir(Dir),
}

impl Dir {
    fn put(&mut self, path: &[u8], mode: String, id: Oid) {
        match path.iter().position(|&b| b == b'/') {
            None => {
                let old = self.entries.insert(path.to_vec(), Node::Leaf(mode, id));
                assert!(old.is_none(), "{} put twice", path.escape_ascii());
            }
            Some(at) => {
                let node = self
                    .entries
                    .entry(path[..at].to_vec())
                    .or_insert_with(|| Node::Dir(Dir::default()));
                let Node::Dir(dir) = node else {
                    panic!("{} is below a file", path.escape_ascii())
                };
                dir.put(&path[at + 1..], mode, id);
            }
        }
    }

    /// Writes this directory, whose path is `path`, and those below it; gives its id.
    fn write(
        &self,
        path: &[u8],
        modes: &BTreeMap<String, String>,
        trees: &mut Vec<(Kind, Vec<u8>)>,
    ) -> Oid {
        let mut listed: Vec<(Vec<u8>, Vec<u8>, Oid)> = Vec::new();
        for (name, node) in &self.entries {
            let mut full = path.to_vec();
            if !full.is_empty() {
                full.push(b'/');
            }
            full.extend_from_slice(name);
            match node {
                Node::Leaf(mode, id) => listed.push((mode.clone().into_bytes(), name.clone(), *id)),
                Node::Dir(dir) => {
                    let id = dir.write(&full, modes, trees);
                    let mode = std::str::from_utf8(&full)
                        .ok()
                        .and_then(|full| modes.get(full))
                        .map_or_else(|| b"40000".to_vec(), |mode| mode.clone().into_bytes());
                    listed.push((mode, name.clone(), id));
                }
            }
        }
        let mut entries: Vec<Entry<'_>> = listed
            .iter()
            .map(|(mode, name, id)| Entry::new(mode, name, *id).unwrap())
            .collect();
        entries.sort_by(tree::order);
        let bytes = tree::write(&entries);
        let id = oid(Kind::Tree, &bytes).unwrap();
        trees.push((Kind::Tree, bytes));
        id
    }
}
