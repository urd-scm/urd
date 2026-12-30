//! Trees of random directories and files, the objects they are made of, and stores that
//! watch or spoil what a server reads of them.

#![allow(
    clippy::cast_possible_truncation,
    reason = "small numbers drawn at random, cut to the size they are used at"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use urd_store::{ObjectBackend, Put, SetOnce, StoreError, Stored};
use urd_types::Hash;
use urd_types::changeset::FileKind;
use urd_types::frame::{self, Codec, Frame};
use urd_types::id::{ContentId, TreeId};
use urd_types::object::{Object as _, ObjectType};
use urd_types::path::Name;
use urd_types::tree::{Entry, Rollup, Tree, TreeRoot, TreeShard};

/// A small generator of numbers, so that a seed gives one tree.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A number below `n`.
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// The shape of a random tree.
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    /// How deep directories go below the root.
    pub depth: u32,
    /// The most entries of a directory, before one in four is made large.
    pub width: u64,
    /// The largest file.
    pub file: u64,
}

impl Default for Shape {
    fn default() -> Self {
        Self {
            depth: 3,
            width: 8,
            file: 3_000,
        }
    }
}

/// A tree, and every object it is made of.
#[derive(Clone, Debug)]
pub struct Made {
    pub root: TreeId,
    /// Every object, by id: its type and its bytes.
    pub objects: BTreeMap<Hash, (ObjectType, Vec<u8>)>,
    /// The nodes of its trees.
    pub trees: BTreeSet<Hash>,
    /// The contents of its files, with their sizes.
    pub contents: BTreeMap<Hash, u64>,
    /// The directories made so far, to be used again elsewhere in the tree.
    dirs: Vec<(TreeId, Rollup)>,
}

impl Default for Made {
    /// No tree: an empty root, and no object.
    fn default() -> Self {
        Self {
            root: Tree::default().id(),
            objects: BTreeMap::new(),
            trees: BTreeSet::new(),
            contents: BTreeMap::new(),
            dirs: Vec::new(),
        }
    }
}

impl Made {
    /// The bytes of the files: some text, some noise, some repeated, each of a size below
    /// `max`.
    fn content(&mut self, rng: &mut Rng, max: u64) -> (ContentId, u64) {
        // One file in eight repeats a content already made.
        if rng.below(8) == 0 && !self.contents.is_empty() {
            let n = rng.below(self.contents.len() as u64);
            let (id, size) = self.contents.iter().nth(n as usize).unwrap();
            return (ContentId::from_hash(*id), *size);
        }
        let len = rng.below(max + 1) as usize;
        let bytes: Vec<u8> = if rng.below(2) == 0 {
            let mut text = Vec::with_capacity(len);
            while text.len() < len {
                text.extend_from_slice(format!("line {} of {}\n", rng.below(50), len).as_bytes());
            }
            text.truncate(len);
            text
        } else {
            (0..len).map(|_| rng.next() as u8).collect()
        };
        let id = ContentId::of(&bytes);
        let size = bytes.len() as u64;
        self.contents.insert(id.hash(), size);
        self.objects.insert(id.hash(), (ObjectType::Content, bytes));
        (id, size)
    }

    /// A directory `depth` levels below the root, its subdirectories made first.
    fn dir(&mut self, rng: &mut Rng, shape: Shape, depth: u32) -> Tree {
        let mut width = 2 + rng.below(shape.width);
        // One directory in five is large: cut into shards.
        if rng.below(5) == 0 {
            width += 60 + rng.below(120);
        }
        let mut tree = Tree::default();
        for n in 0..width {
            // Subdirectories are few in a large directory.
            let odds = if width > shape.width + 2 { 40 } else { 3 };
            // The root has a few at least.
            let subdir = depth < shape.depth && ((depth == 0 && n < 3) || rng.below(odds) == 0);
            let name = Name::new(format!(
                "{}{n}-{:x}",
                if subdir { "d" } else { "f" },
                rng.below(1 << 20)
            ))
            .unwrap();
            let entry = if subdir && rng.below(5) == 0 && !self.dirs.is_empty() {
                // A directory found elsewhere in the tree, maybe at another depth.
                let n = rng.below(self.dirs.len() as u64) as usize;
                let (tree, rollup) = self.dirs[n];
                Entry::Dir { tree, rollup }
            } else if subdir {
                let below = self.dir(rng, shape, depth + 1);
                let tree = self.store_tree(&below);
                self.dirs.push((tree, below.rollup()));
                Entry::Dir {
                    tree,
                    rollup: below.rollup(),
                }
            } else {
                let (content, size) = self.content(rng, shape.file);
                let kind = match rng.below(10) {
                    0 => FileKind::Executable,
                    1 => FileKind::Symlink,
                    _ => FileKind::Regular,
                };
                Entry::File {
                    content,
                    size,
                    kind,
                }
            };
            tree.entries.insert(name, entry);
        }
        tree
    }

    /// Keeps the objects of `tree`, and gives its id.
    fn store_tree(&mut self, tree: &Tree) -> TreeId {
        tree.build(|object| {
            self.trees.insert(object.hash);
            self.objects.insert(object.hash, (object.ty, object.bytes));
        })
    }

    /// The ids of the objects under `root` down to `depth` levels of directories, with the
    /// contents up to `contents_up_to` bytes: what an expansion gives. A directory found at
    /// several depths is taken at its smallest.
    pub fn closure(&self, depth: Option<u32>, contents_up_to: Option<u64>) -> BTreeSet<Hash> {
        let mut best: BTreeMap<Hash, u32> = BTreeMap::new();
        let mut contents = BTreeSet::new();
        let mut nodes = vec![(self.root.hash(), ObjectType::Tree, 0_u32)];
        while let Some((id, ty, level)) = nodes.pop() {
            if best.get(&id).is_some_and(|best| *best <= level) {
                continue;
            }
            best.insert(id, level);
            let bytes = &self.objects[&id].1;
            let (entries, pointers) = match ty {
                ObjectType::Tree => match TreeRoot::from_bytes(bytes).unwrap() {
                    TreeRoot::Flat(tree) => (tree.entries.into_iter().collect(), Vec::new()),
                    TreeRoot::Sharded { pointers, .. } => (Vec::new(), pointers),
                },
                _ => match TreeShard::from_bytes(bytes).unwrap() {
                    TreeShard::Entries(entries) => (entries.into_iter().collect(), Vec::new()),
                    TreeShard::Pointers { pointers, .. } => (Vec::new(), pointers),
                },
            };
            for pointer in pointers {
                nodes.push((pointer.shard.hash(), ObjectType::TreeShard, level));
            }
            for (_, entry) in entries {
                match entry {
                    Entry::Dir { tree, .. } if depth.is_none_or(|depth| level < depth) => {
                        nodes.push((tree.hash(), ObjectType::Tree, level + 1));
                    }
                    Entry::File { content, size, .. }
                        if contents_up_to.is_some_and(|most| size <= most) =>
                    {
                        contents.insert(content.hash());
                    }
                    _ => {}
                }
            }
        }
        best.into_keys().chain(contents).collect()
    }

    /// Every object the node `id` names: its shards, its directories and its contents.
    pub fn names(&self, id: Hash) -> Vec<Hash> {
        let (ty, bytes) = &self.objects[&id];
        let (entries, pointers): (Vec<(Name, Entry)>, _) = match ty {
            ObjectType::Tree => match TreeRoot::from_bytes(bytes).unwrap() {
                TreeRoot::Flat(tree) => (tree.entries.into_iter().collect(), Vec::new()),
                TreeRoot::Sharded { pointers, .. } => (Vec::new(), pointers),
            },
            _ => match TreeShard::from_bytes(bytes).unwrap() {
                TreeShard::Entries(entries) => (entries.into_iter().collect(), Vec::new()),
                TreeShard::Pointers { pointers, .. } => (Vec::new(), pointers),
            },
        };
        let shards = pointers.into_iter().map(|pointer| pointer.shard.hash());
        let entries = entries.into_iter().map(|(_, entry)| match entry {
            Entry::Dir { tree, .. } => tree.hash(),
            Entry::File { content, .. } => content.hash(),
            Entry::Conflict { conflict } => conflict.hash(),
        });
        shards.chain(entries).collect()
    }

    /// How many levels of nodes the trees have: a sharded directory counts each level of
    /// its shards.
    pub fn node_depth(&self) -> u32 {
        fn below(made: &Made, id: Hash, ty: ObjectType) -> u32 {
            let bytes = &made.objects[&id].1;
            let (entries, pointers) = match ty {
                ObjectType::Tree => match TreeRoot::from_bytes(bytes).unwrap() {
                    TreeRoot::Flat(tree) => (tree.entries.into_iter().collect(), Vec::new()),
                    TreeRoot::Sharded { pointers, .. } => (Vec::<(Name, Entry)>::new(), pointers),
                },
                _ => match TreeShard::from_bytes(bytes).unwrap() {
                    TreeShard::Entries(entries) => (entries.into_iter().collect(), Vec::new()),
                    TreeShard::Pointers { pointers, .. } => (Vec::new(), pointers),
                },
            };
            let shards = pointers
                .iter()
                .map(|pointer| below(made, pointer.shard.hash(), ObjectType::TreeShard));
            let dirs = entries.iter().filter_map(|(_, entry)| match entry {
                Entry::Dir { tree, .. } => Some(below(made, tree.hash(), ObjectType::Tree)),
                Entry::File { .. } | Entry::Conflict { .. } => None,
            });
            1 + shards.chain(dirs).max().unwrap_or(0)
        }
        below(self, self.root.hash(), ObjectType::Tree)
    }

    /// How many levels of nodes a walk from the root meets, each node at the level it is
    /// first met: a sharded directory counts each level of its shards. A fetch level by
    /// level reads the trees in as many rounds of calls.
    pub fn node_levels(&self) -> u32 {
        let mut seen = BTreeSet::from([self.root.hash()]);
        let mut level = vec![self.root.hash()];
        let mut levels = 0;
        while !level.is_empty() {
            levels += 1;
            level = level
                .iter()
                .flat_map(|id| self.names(*id))
                .filter(|id| self.trees.contains(id) && seen.insert(*id))
                .collect();
        }
        levels
    }

    /// Puts every object into `store`, all at once.
    pub async fn put_into<B: ObjectBackend>(&self, store: &B) {
        let puts = self
            .objects
            .iter()
            .map(|(id, (ty, bytes))| store.put(*ty, *id, bytes.clone()));
        for put in futures_util::future::join_all(puts).await {
            put.unwrap();
        }
    }

    /// The frame of the object `id`, whole.
    pub fn frame(&self, id: Hash) -> Vec<u8> {
        let (ty, bytes) = &self.objects[&id];
        whole(id, *ty, bytes)
    }
}

/// The frame of the object `id` of type `ty`, whole.
pub fn whole(id: Hash, ty: ObjectType, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    frame::encode(
        &Frame {
            id,
            tag: ty.tag(),
            codec: Codec::None,
            raw_len: u32::try_from(bytes.len()).unwrap(),
            payload: bytes,
        },
        &mut out,
    )
    .unwrap();
    out
}

/// A random tree of `shape`, from `seed`.
pub fn random_tree(seed: u64, shape: Shape) -> Made {
    let mut rng = Rng::new(seed);
    let mut made = Made::default();
    let root = made.dir(&mut rng, shape, 0);
    made.root = made.store_tree(&root);
    made
}

/// A store that counts what is read of it as frames: the ids, and the bytes.
#[derive(Clone)]
pub struct Counting<B> {
    pub inner: B,
    pub read: Arc<Mutex<Vec<Hash>>>,
    pub bytes: Arc<std::sync::atomic::AtomicU64>,
}

impl<B> Counting<B> {
    pub fn new(inner: B) -> Self {
        Self {
            inner,
            read: Arc::default(),
            bytes: Arc::default(),
        }
    }

    /// The ids whose frames were read, and forgets them.
    pub fn take(&self) -> Vec<Hash> {
        std::mem::take(&mut *self.read.lock().unwrap())
    }

    /// The bytes of frames read so far.
    pub fn bytes(&self) -> u64 {
        self.bytes.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl<B: ObjectBackend> ObjectBackend for Counting<B> {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        self.inner.put(ty, id, bytes).await
    }
    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        self.inner.get(id).await
    }
    async fn frame(&self, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let frame = self.inner.frame(id).await?;
        if let Some(frame) = &frame {
            self.read.lock().unwrap().push(id);
            self.bytes
                .fetch_add(frame.len() as u64, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(frame)
    }
    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        self.inner.has(id).await
    }
    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        self.inner.set_record(key, value).await
    }
    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.record(key).await
    }
}

/// How a store spoils the frame of an object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spoil {
    /// Other bytes, its checksum made good: they don't hash to its id. A tree is given the
    /// bytes of another tree.
    Hash,
    /// The frame of another object.
    OtherId,
    /// Bytes that are no frame.
    Garbage,
}

/// A store that gives a spoilt frame for some objects.
#[derive(Clone)]
pub struct Tampered<B> {
    pub inner: B,
    pub spoilt: Arc<BTreeMap<Hash, Spoil>>,
}

impl<B: ObjectBackend> ObjectBackend for Tampered<B> {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        self.inner.put(ty, id, bytes).await
    }
    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        self.inner.get(id).await
    }
    async fn frame(&self, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(frame) = self.inner.frame(id).await? else {
            return Ok(None);
        };
        Ok(Some(match self.spoilt.get(&id) {
            None => frame,
            Some(Spoil::Hash) => {
                let stored = self.inner.get(id).await?.unwrap();
                let bytes = if stored.ty == ObjectType::Tree {
                    // A tree still, the empty one, so that it reads as one.
                    let mut empty = Vec::new();
                    Tree::default().build(|object| empty = object.bytes);
                    empty
                } else {
                    let mut bytes = stored.bytes;
                    bytes.push(b'!');
                    bytes
                };
                whole(id, stored.ty, &bytes)
            }
            Some(Spoil::OtherId) => {
                let bytes = b"another object".to_vec();
                whole(
                    ObjectType::Content.hash(&bytes),
                    ObjectType::Content,
                    &bytes,
                )
            }
            Some(Spoil::Garbage) => b"no frame at all".to_vec(),
        }))
    }
    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        self.inner.has(id).await
    }
    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        self.inner.set_record(key, value).await
    }
    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.record(key).await
    }
}

/// A store that gives each object in a frame compressed at zstd's highest level, as no
/// store of Urd writes them, when that saves bytes; else in a frame of it whole.
#[derive(Clone)]
pub struct Compressed<B> {
    pub inner: B,
}

/// The frame `Compressed` gives of the object `bytes` of type `ty`.
pub fn compressed(id: Hash, ty: ObjectType, bytes: &[u8]) -> Vec<u8> {
    let Some(payload) = frame::compress(bytes, 22, bytes.len().saturating_sub(1)) else {
        return whole(id, ty, bytes);
    };
    let mut out = Vec::new();
    frame::encode(
        &Frame {
            id,
            tag: ty.tag(),
            codec: Codec::Zstd,
            raw_len: u32::try_from(bytes.len()).unwrap(),
            payload: &payload,
        },
        &mut out,
    )
    .unwrap();
    out
}

impl<B: ObjectBackend> ObjectBackend for Compressed<B> {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        self.inner.put(ty, id, bytes).await
    }
    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        self.inner.get(id).await
    }
    async fn frame(&self, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let stored = self.inner.get(id).await?;
        Ok(stored.map(|stored| compressed(id, stored.ty, &stored.bytes)))
    }
    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        self.inner.has(id).await
    }
    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        self.inner.set_record(key, value).await
    }
    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.record(key).await
    }
}
