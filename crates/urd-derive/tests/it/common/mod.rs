//! What the tests of this crate share: a model of the tree of a changeset, trees built from
//! nothing, histories in a store with their dense graph, and stores that count or wait.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers, each test file uses a part of them, and they may panic on bad fixtures"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use urd_derive::Refusal;
use urd_graph::Graph;
use urd_graph::stored::{Record, Records};
use urd_store::{ObjectBackend, ObjectBackendExt, Put, SetOnce, StoreError, StoreFetch, Stored};
use urd_types::Hash;
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind, Person, Timestamp};
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::object::ObjectType;
use urd_types::path::{Name, RepoPath};
use urd_types::shard::NewObject;
use urd_types::tree::{Entry, Tree};

/// A file: what a path of a tree holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct File {
    pub content: ContentId,
    pub size: u64,
    pub kind: FileKind,
}

/// The files of a tree, by path.
pub type Files = BTreeMap<RepoPath, File>;

/// File changes, by path.
pub type Changes = BTreeMap<RepoPath, FileChange>;

/// The file numbered `n`: contents, size and kind all follow from it.
pub fn file(n: u64) -> File {
    let kinds = [FileKind::Regular, FileKind::Executable, FileKind::Symlink];
    File {
        content: ContentId::of(&n.to_le_bytes()),
        size: n % 1_000,
        kind: kinds[usize::try_from(n % 3).unwrap()],
    }
}

/// The change that writes `file`.
pub fn put(file: File) -> FileChange {
    FileChange::Change {
        content: file.content,
        size: file.size,
        kind: file.kind,
        copy_from: None,
    }
}

pub fn path(text: &str) -> RepoPath {
    RepoPath::new(text).unwrap()
}

/// Changes from `(path, change)` pairs.
pub fn changes<'a>(changes: impl IntoIterator<Item = (&'a str, FileChange)>) -> Changes {
    changes
        .into_iter()
        .map(|(text, change)| (path(text), change))
        .collect()
}

/// Files from `(path, file)` pairs.
pub fn files<'a>(files: impl IntoIterator<Item = (&'a str, File)>) -> Files {
    files
        .into_iter()
        .map(|(text, file)| (path(text), file))
        .collect()
}

/// The changes that write `files` on nothing.
pub fn writes(files: &Files) -> Changes {
    files
        .iter()
        .map(|(path, file)| (path.clone(), put(*file)))
        .collect()
}

/// The ancestors of `path`, from the top.
pub fn ancestors(path: &RepoPath) -> Vec<RepoPath> {
    let mut ancestors = Vec::new();
    let mut next = path.parent();
    while let Some(ancestor) = next {
        next = ancestor.parent();
        ancestors.push(ancestor);
    }
    ancestors.reverse();
    ancestors
}

/// The model: the files that `changes` make of `base`, as the definition of the tree of a
/// changeset says, change by change, or the first change refused.
pub fn model(base: &Files, changes: &Changes) -> Result<Files, Refusal> {
    let mut files = base.clone();
    let mut previous: Option<(&RepoPath, bool)> = None;
    for (path, change) in changes {
        if let Some((outer, false)) = previous
            && outer.is_ancestor_of(path)
        {
            return Err(Refusal::Nested {
                path: outer.clone(),
                descendant: path.clone(),
            });
        }
        previous = Some((path, *change == FileChange::Delete));
        match change {
            FileChange::Delete => {
                if base.contains_key(path) {
                    files.remove(path);
                } else if base.keys().any(|file| path.is_ancestor_of(file)) {
                    return Err(Refusal::DeleteDirectory { path: path.clone() });
                } else {
                    return Err(Refusal::DeleteMissing { path: path.clone() });
                }
            }
            FileChange::Conflict { .. } => panic!("the model of files holds no conflict"),
            FileChange::Change {
                content,
                size,
                kind,
                ..
            } => {
                for ancestor in ancestors(path) {
                    if base.contains_key(&ancestor)
                        && changes.get(&ancestor) != Some(&FileChange::Delete)
                    {
                        return Err(Refusal::BelowFile {
                            path: path.clone(),
                            file: ancestor,
                        });
                    }
                }
                // A directory there is gone, with every file in it.
                files.retain(|file, _| !path.is_ancestor_of(file));
                files.insert(
                    path.clone(),
                    File {
                        content: *content,
                        size: *size,
                        kind: *kind,
                    },
                );
            }
        }
    }
    Ok(files)
}

/// A directory of the model, as nested maps.
enum Node {
    File(File),
    Dir(BTreeMap<String, Node>),
}

/// The tree of `files` built from nothing, each directory with `Tree::build`: its id, and
/// every object it is made of.
pub fn build(files: &Files) -> (TreeId, Vec<NewObject>) {
    let mut root: BTreeMap<String, Node> = BTreeMap::new();
    for (path, file) in files {
        let components: Vec<&str> = path.components().collect();
        let (last, dirs) = components.split_last().unwrap();
        let mut dir = &mut root;
        for component in dirs {
            let node = dir
                .entry((*component).to_owned())
                .or_insert_with(|| Node::Dir(BTreeMap::new()));
            let Node::Dir(inner) = node else {
                panic!("a file above another one in the model");
            };
            dir = inner;
        }
        dir.insert((*last).to_owned(), Node::File(*file));
    }
    let mut objects = Vec::new();
    let tree = build_dir(&root, &mut objects);
    let id = tree.build(|object| objects.push(object));
    (id, objects)
}

fn build_dir(dir: &BTreeMap<String, Node>, objects: &mut Vec<NewObject>) -> Tree {
    let mut tree = Tree::default();
    for (name, node) in dir {
        let entry = match node {
            Node::File(file) => Entry::File {
                content: file.content,
                size: file.size,
                kind: file.kind,
            },
            Node::Dir(inner) => {
                let inner = build_dir(inner, objects);
                Entry::Dir {
                    tree: inner.build(|object| objects.push(object)),
                    rollup: inner.rollup(),
                }
            }
        };
        tree.entries
            .insert(Name::new(name.as_str()).unwrap(), entry);
    }
    tree
}

/// The id of the tree of `files` built from nothing.
pub fn tree_id(files: &Files) -> TreeId {
    build(files).0
}

/// Puts `objects` in `store`.
pub async fn put_all<B: ObjectBackend>(store: &B, objects: Vec<NewObject>) {
    for object in objects {
        store
            .put(object.ty, object.hash, object.bytes)
            .await
            .unwrap();
    }
}

/// The files of the stored tree `id`, read whole from `store`. Checks on the way that every
/// directory below the root holds a file, and that its entry carries its totals.
pub async fn walk<B: ObjectBackend>(store: &B, id: TreeId) -> Files {
    let mut files = Files::new();
    let mut stack: Vec<(Option<RepoPath>, TreeId)> = vec![(None, id)];
    while let Some((dir, id)) = stack.pop() {
        let tree = Tree::read_async(id, StoreFetch::new(store)).await.unwrap();
        if dir.is_some() {
            assert!(!tree.entries.is_empty(), "an empty directory at {dir:?}");
        }
        for (name, entry) in tree.entries {
            let path = match &dir {
                Some(dir) => dir.join(&name).unwrap(),
                None => RepoPath::from(name),
            };
            match entry {
                Entry::File {
                    content,
                    size,
                    kind,
                } => {
                    files.insert(
                        path,
                        File {
                            content,
                            size,
                            kind,
                        },
                    );
                }
                Entry::Conflict { .. } => panic!("a conflict at {path}"),
                Entry::Dir { tree, rollup } => {
                    let inner = Tree::read_async(tree, StoreFetch::new(store))
                        .await
                        .unwrap();
                    assert_eq!(inner.rollup(), rollup, "the totals of {path}");
                    stack.push((Some(path), tree));
                }
            }
        }
    }
    files
}

/// Runs `future` to its end on a runtime of its own.
pub fn run<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(future)
}

/// Changesets made in a store, each different from the others.
pub struct History<B> {
    pub store: B,
    made: i64,
}

impl<B: ObjectBackend> History<B> {
    pub fn new(store: B) -> Self {
        Self { store, made: 0 }
    }

    /// Makes and stores the changeset with `parents` and `changes`: inline if they fit,
    /// else as a sharded list whose nodes go to the store too.
    pub async fn commit(&mut self, parents: &[ChangesetId], changes: &Changes) -> ChangesetId {
        self.commit_with(parents, changes, BTreeMap::new()).await
    }

    /// As [`commit`](Self::commit), with `extra`.
    pub async fn commit_with(
        &mut self,
        parents: &[ChangesetId],
        changes: &Changes,
        extra: BTreeMap<String, Vec<u8>>,
    ) -> ChangesetId {
        let mut nodes = Vec::new();
        let built = FileChanges::build(parents, changes, |node| nodes.push(node)).unwrap();
        put_all(&self.store, nodes).await;
        self.made += 1;
        let author = Person {
            name: "Ada".into(),
            email: "ada@example.com".into(),
        };
        let mut changeset = Changeset::new(
            author,
            Timestamp {
                millis: self.made,
                offset_minutes: 0,
            },
        );
        changeset.parents = parents.to_vec();
        changeset.file_changes = built.file_changes;
        changeset.extra = extra;
        self.store.put_object(&changeset).await.unwrap()
    }
}

/// A change of an entry kept outside Urd's tree: its path's bytes, and its mode and id, or
/// none for a removal.
pub type OutsideChange<'a> = (&'a [u8], Option<(&'a str, urd_git::oid::Oid)>);

/// A change of a mode: its path, and the mode, or none for a removal.
pub type ModeChange<'a> = (&'a str, Option<&'a str>);

/// The `extra` of a changeset that changes what is kept outside Urd's tree by `outside`
/// then `modes`, each written as given (in the order given), the key left out when it has
/// no change: canonical CBOR arrays of `{0: path, 1: mode, 2: id}`, `{0: path}`, and `{0:
/// path, 1: mode}`, `{0: path}`.
pub fn kept_extra(
    outside: &[OutsideChange<'_>],
    modes: &[ModeChange<'_>],
) -> BTreeMap<String, Vec<u8>> {
    use urd_types::cbor::{self, Value};
    let mut extra = BTreeMap::new();
    if !outside.is_empty() {
        let items = outside
            .iter()
            .map(|(path, put)| {
                let mut fields = vec![(0, Value::Bytes(path.to_vec()))];
                if let Some((mode, id)) = put {
                    fields.push((1, Value::Text((*mode).to_owned())));
                    fields.push((2, Value::Bytes(id.as_bytes().to_vec())));
                }
                Value::Map(fields)
            })
            .collect();
        extra.insert(
            "import.git.outside".to_owned(),
            cbor::encode(&Value::Array(items)).unwrap(),
        );
    }
    if !modes.is_empty() {
        let items = modes
            .iter()
            .map(|(path, put)| {
                let mut fields = vec![(0, Value::Text((*path).to_owned()))];
                if let Some(mode) = put {
                    fields.push((1, Value::Text((*mode).to_owned())));
                }
                Value::Map(fields)
            })
            .collect();
        extra.insert(
            "import.git.modes".to_owned(),
            cbor::encode(&Value::Array(items)).unwrap(),
        );
    }
    extra
}

/// Puts `bytes` with their info and alias, and gives the change that writes them as a file
/// of `kind`, and their git blob id.
pub async fn stored<B: ObjectBackend>(
    store: &B,
    bytes: &[u8],
    kind: FileKind,
) -> (FileChange, urd_git::oid::Oid) {
    let content = urd_derive::put_content(store, bytes.to_vec())
        .await
        .unwrap();
    let git = urd_derive::ContentInfo::of(bytes).1.git.unwrap();
    let change = FileChange::Change {
        content,
        size: bytes.len() as u64,
        kind,
        copy_from: None,
    };
    (change, git)
}

/// The id of git's empty tree.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// The git id written in hex.
pub fn oid(hex: &str) -> urd_git::oid::Oid {
    urd_git::oid::Oid::from_hex(hex.as_bytes()).unwrap()
}

/// Makes in `history` changesets with no file changes, whose parents are given by their
/// places in `parents`, each after its parents; and the dense graph of the same history.
pub async fn make_graph<B: ObjectBackend>(
    history: &mut History<B>,
    parents: &[Vec<usize>],
) -> (Vec<ChangesetId>, Graph) {
    let mut ids = Vec::with_capacity(parents.len());
    let mut graph = Graph::new();
    for places in parents {
        let parents: Vec<ChangesetId> = places.iter().map(|&place| ids[place]).collect();
        let id = history.commit(&parents, &Changes::new()).await;
        graph.add(id, &parents).unwrap();
        ids.push(id);
    }
    (ids, graph)
}

/// The record that `graph` gives for `id`, as it is stored.
pub async fn graph_record(graph: &Graph, id: ChangesetId) -> Record {
    let mut source = graph;
    let Ok(record) = Records::record(&mut source, id).await;
    record.unwrap()
}

/// Bytes as lowercase hex.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut hex, byte| {
        write!(hex, "{byte:02x}").unwrap();
        hex
    })
}

/// What a [`Counting`] store saw.
#[derive(Clone, Debug, Default)]
pub struct Log {
    /// The objects read, in order.
    pub gets: Vec<Hash>,
    /// The objects written, in order.
    pub puts: Vec<Hash>,
    /// The calls to `has`.
    pub has: usize,
    /// The records read.
    pub records: usize,
    /// The calls that read records: a read of one, or a read of many.
    pub record_calls: usize,
    /// The records written.
    pub set_records: usize,
    /// The keys of the records read, in order.
    pub record_keys: Vec<Vec<u8>>,
    /// The keys of the records written, in order.
    pub set_record_keys: Vec<Vec<u8>>,
}

impl Log {
    /// The keys of the records read that start with `prefix`.
    pub fn read_under(&self, prefix: &[u8]) -> Vec<&[u8]> {
        under(&self.record_keys, prefix)
    }

    /// The keys of the records written that start with `prefix`.
    pub fn written_under(&self, prefix: &[u8]) -> Vec<&[u8]> {
        under(&self.set_record_keys, prefix)
    }
}

fn under<'a>(keys: &'a [Vec<u8>], prefix: &[u8]) -> Vec<&'a [u8]> {
    keys.iter()
        .filter(|key| key.starts_with(prefix))
        .map(Vec::as_slice)
        .collect()
}

/// A leaf of git's tree, by the bytes of its path: its mode and its id.
pub type GitLeaves = BTreeMap<Vec<u8>, (String, urd_git::oid::Oid)>;

/// Git's id of the tree whose leaves are `leaves`, and whose directories at the paths of
/// `dir_modes` are written with those modes (`40000` for the others): built here with
/// `urd-git`, each directory sorted in git's order, as the tests' own reading of what git
/// writes.
pub fn git_model(leaves: &GitLeaves, dir_modes: &BTreeMap<Vec<u8>, String>) -> urd_git::oid::Oid {
    use urd_git::oid::{Kind, oid};
    use urd_git::tree::{self, Entry as GitEntry};

    #[derive(Default)]
    struct Dir {
        entries: BTreeMap<Vec<u8>, Node>,
    }
    enum Node {
        Leaf(String, urd_git::oid::Oid),
        Dir(Dir),
    }
    fn put(dir: &mut Dir, path: &[u8], mode: &str, id: urd_git::oid::Oid) {
        match path.iter().position(|&b| b == b'/') {
            None => {
                let old = dir
                    .entries
                    .insert(path.to_vec(), Node::Leaf(mode.to_owned(), id));
                assert!(old.is_none(), "{} twice", path.escape_ascii());
            }
            Some(at) => {
                let node = dir
                    .entries
                    .entry(path[..at].to_vec())
                    .or_insert_with(|| Node::Dir(Dir::default()));
                let Node::Dir(inner) = node else {
                    panic!("{} is below a leaf", path.escape_ascii())
                };
                put(inner, &path[at + 1..], mode, id);
            }
        }
    }
    fn write(dir: &Dir, path: &[u8], modes: &BTreeMap<Vec<u8>, String>) -> urd_git::oid::Oid {
        let mut listed: Vec<(Vec<u8>, Vec<u8>, urd_git::oid::Oid)> = Vec::new();
        for (name, node) in &dir.entries {
            let mut full = path.to_vec();
            if !full.is_empty() {
                full.push(b'/');
            }
            full.extend_from_slice(name);
            match node {
                Node::Leaf(mode, id) => listed.push((mode.as_bytes().to_vec(), name.clone(), *id)),
                Node::Dir(inner) => {
                    let id = write(inner, &full, modes);
                    let mode = modes.get(&full).map_or("40000", String::as_str);
                    listed.push((mode.as_bytes().to_vec(), name.clone(), id));
                }
            }
        }
        let mut entries: Vec<GitEntry<'_>> = listed
            .iter()
            .map(|(mode, name, id)| GitEntry::new(mode, name, *id).unwrap())
            .collect();
        entries.sort_by(tree::order);
        oid(Kind::Tree, &tree::write(&entries)).unwrap()
    }
    let mut root = Dir::default();
    for (path, (mode, id)) in leaves {
        put(&mut root, path, mode, *id);
    }
    write(&root, b"", dir_modes)
}

/// The mode git writes for a file of `kind`.
pub fn git_mode(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Regular => "100644",
        FileKind::Executable => "100755",
        FileKind::Symlink => "120000",
    }
}

/// A store that keeps a log of the calls made to it.
#[derive(Clone)]
pub struct Counting<B> {
    pub inner: B,
    log: Arc<Mutex<Log>>,
}

impl<B> Counting<B> {
    pub fn new(inner: B) -> Self {
        Self {
            inner,
            log: Arc::default(),
        }
    }

    /// What it saw since the last call.
    pub fn take(&self) -> Log {
        std::mem::take(&mut *self.log.lock().unwrap())
    }
}

impl<B: ObjectBackend> ObjectBackend for Counting<B> {
    fn put(
        &self,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        self.log.lock().unwrap().puts.push(id);
        self.inner.put(ty, id, bytes)
    }

    fn get(&self, id: Hash) -> impl Future<Output = Result<Option<Stored>, StoreError>> + Send {
        self.log.lock().unwrap().gets.push(id);
        self.inner.get(id)
    }

    fn has(&self, id: Hash) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.log.lock().unwrap().has += 1;
        self.inner.has(id)
    }

    fn set_record(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> impl Future<Output = Result<SetOnce, StoreError>> + Send {
        {
            let mut log = self.log.lock().unwrap();
            log.set_records += 1;
            log.set_record_keys.push(key.clone());
        }
        self.inner.set_record(key, value)
    }

    fn record(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
        {
            let mut log = self.log.lock().unwrap();
            log.records += 1;
            log.record_calls += 1;
            log.record_keys.push(key.to_vec());
        }
        self.inner.record(key)
    }

    /// Each key read is logged as `record` logs it; the call is one call.
    fn records(
        &self,
        keys: &[Vec<u8>],
    ) -> impl Future<Output = Result<Vec<Option<Vec<u8>>>, StoreError>> + Send {
        {
            let mut log = self.log.lock().unwrap();
            log.records += keys.len();
            log.record_calls += 1;
            log.record_keys.extend(keys.iter().cloned());
        }
        self.inner.records(keys)
    }
}

/// A future that is not ready at its first poll, and is at its second.
struct Once(bool);

impl Future for Once {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            Poll::Ready(())
        } else {
            self.0 = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

/// A store whose every call waits once before it reaches the store below: futures polled
/// by hand interleave at every call.
#[derive(Clone)]
pub struct Waiting<B>(pub B);

impl<B: ObjectBackend> ObjectBackend for Waiting<B> {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        Once(false).await;
        self.0.put(ty, id, bytes).await
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        Once(false).await;
        self.0.get(id).await
    }

    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        Once(false).await;
        self.0.has(id).await
    }

    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        Once(false).await;
        self.0.set_record(key, value).await
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Once(false).await;
        self.0.record(key).await
    }
}
