//! The fetch of a tree, and of the contents of its files, into a store.
//!
//! The trees come first, through one expansion, or level by level with one round of calls
//! a level; then the contents their files name that the store lacks, in calls of at most
//! [`MAX_OBJECT_IDS`] ids and about [`CALL_BYTES`] bytes, a few at once, each answer read
//! in a task of its own so that the checks of several run side by side. Each part of an
//! answer is written while the next is read and checked, so that the network and the disk
//! work side by side too. A call holds at most two parts, each of at most about 8 MiB of
//! objects, or one larger object, with the frames they came in, which a part of the
//! server's bounds to about [`PART_BYTES`](super::PART_BYTES): a fetch holds some 150 MiB
//! at most, and much less when its objects compress less than eight times.
//!
//! Every object is written to the store as soon as its part of an answer is checked, and
//! the store keeps it: a fetch cut anywhere keeps what it wrote, and the next one asks only
//! for the rest. It is written with the frame it came in ([`ObjectBackend::put_frame`]), so
//! that a store that keeps frames keeps the server's as they came, compressed once, rather
//! than compress every object again. A node is written before the nodes it names, so a
//! store that holds a node may lack what is under it; a fetch level by level reads such a
//! node from the store and goes on below it, so it never takes a node held for a tree held
//! whole.
//!
//! **Regions.** The contents of a file are in the namespace of its path
//! ([`RegionMap::namespace_of`]): a fetch given the regions of the repository and those the
//! caller reads ([`ObjectsClient::fetch_with_regions`]) follows each file's path down the
//! trees, asks each content in its namespace, and leaves out, withheld, the contents of the
//! regions the caller does not read: they are neither asked nor missing. Nodes of trees are
//! public, and fetched as without regions. Without regions, a fetch reads no path: each node
//! is read once, whatever names it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::future;
use futures_util::stream::{self, StreamExt};
use tokio::task::JoinSet;
use urd_engine::{RegionAccess, TransportKind};
use urd_store::{Namespace, ObjectBackend};
use urd_types::Hash;
use urd_types::id::TreeId;
use urd_types::object::ObjectType;
use urd_types::path::RepoPath;

use super::client::{BadAnswer, Object, ObjectsClient, ObjectsError, Part, Wrong};
use super::{MAX_OBJECT_IDS, NamedNode, Node, named_node, node};
use crate::errors::transport;

/// About how many bytes of contents a call of a fetch asks for: a call ends once its
/// contents reach this many, by the sizes their trees give.
const CALL_BYTES: u64 = 16 << 20;

/// How many calls a fetch has under way at once.
const CALLS: usize = 8;

/// How many objects a fetch looks for in its store at once.
const LOOKUPS: usize = 64;

/// How a fetch reads the trees.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Trees {
    /// Through one expansion if the store lacks the root, level by level if it holds it:
    /// a store that holds the root may hold much of what is under it.
    #[default]
    Auto,
    /// Through one expansion, which gives every node in one call.
    Expand,
    /// Level by level: the nodes of a level the store lacks, in one round of calls.
    Levels,
}

/// What a fetch did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Fetched {
    /// The nodes of trees fetched.
    pub trees: u64,
    /// The contents fetched.
    pub contents: u64,
    /// The bytes of the objects fetched.
    pub bytes: u64,
    /// The objects the store held already, which were not fetched.
    pub held: u64,
    /// The contents left out as in regions the caller does not read: neither asked nor
    /// missing.
    pub withheld: u64,
    /// The rounds of calls, each waiting on the answers of the one before: one for the
    /// trees through an expansion, or one a level of nodes the store lacks; and one for the
    /// contents.
    pub round_trips: u32,
}

impl ObjectsClient {
    /// Fetches the tree `root`, every node under it and the contents of its files, into
    /// `store`, which then holds them all; `trees` says how the trees are read.
    ///
    /// What the store holds is not fetched again. Every object is checked, and written to
    /// the store as its part of an answer comes: a fetch that fails, or is dropped, keeps
    /// what it wrote, and the next fetch completes it.
    ///
    /// # Errors
    ///
    /// - [`ObjectsError::Missing`] if the repository lacks objects of the tree: the rest is
    ///   fetched, and the error names them;
    /// - [`ObjectsError::BadAnswer`] if the server gives anything other than what was
    ///   asked: nothing of it is written;
    /// - [`ObjectsError::Remote`] if a call fails;
    /// - [`ObjectsError::Store`] if the store fails.
    pub async fn fetch<B: ObjectBackend>(
        &self,
        root: TreeId,
        store: &B,
        trees: Trees,
    ) -> Result<Fetched, ObjectsError> {
        self.fetch_with_progress(root, store, trees, &FetchProgress::default())
            .await
    }

    /// Fetches as [`fetch`](Self::fetch) does, and counts in `progress` the objects and
    /// their bytes as each part of an answer is written, for a caller that shows how far
    /// the fetch has come while it runs.
    ///
    /// # Errors
    ///
    /// As [`fetch`](Self::fetch).
    pub async fn fetch_with_progress<B: ObjectBackend>(
        &self,
        root: TreeId,
        store: &B,
        trees: Trees,
        progress: &FetchProgress,
    ) -> Result<Fetched, ObjectsError> {
        self.fetch_with_regions(root, store, trees, &RegionAccess::default(), progress)
            .await
    }

    /// Fetches as [`fetch_with_progress`](Self::fetch_with_progress) does, in a repository
    /// whose regions are `regions`: each content in the namespace of its path, into the
    /// store's namespace of the same; and none of a region `regions` does not read
    /// ([`Fetched::withheld`]). The store then holds every node, and every content the
    /// caller reads.
    ///
    /// # Errors
    ///
    /// As [`fetch`](Self::fetch); [`ObjectsError::Remote`] with the server's refusal if it
    /// refuses a region `regions` says the caller reads.
    pub async fn fetch_with_regions<B: ObjectBackend>(
        &self,
        root: TreeId,
        store: &B,
        trees: Trees,
        regions: &RegionAccess,
        progress: &FetchProgress,
    ) -> Result<Fetched, ObjectsError> {
        let mut fetch = Fetch {
            client: self.clone(),
            store: store.clone(),
            fetched: Fetched::default(),
            contents: BTreeMap::new(),
            missing: Vec::new(),
            progress: progress.clone(),
            regions: regions.clone(),
            nodes: BTreeMap::new(),
        };
        let expand = match trees {
            Trees::Expand => true,
            Trees::Levels => false,
            Trees::Auto => !store.has(root.hash()).await.map_err(ObjectsError::Store)?,
        };
        let expanded = expand && fetch.expand(root).await?;
        if !expanded {
            fetch.levels(root).await?;
        }
        if fetch.regions.is_empty() {
            let named = std::mem::take(&mut fetch.contents);
            fetch.contents(&Namespace::Public, named).await?;
        } else {
            let (by_namespace, withheld) = fetch.paths(root)?;
            fetch.fetched.withheld = withheld;
            for (ns, named) in by_namespace {
                fetch.contents(&ns, named).await?;
            }
        }
        if fetch.missing.is_empty() {
            Ok(fetch.fetched)
        } else {
            fetch.missing.sort_unstable();
            fetch.missing.dedup();
            Err(ObjectsError::Missing(fetch.missing))
        }
    }
}

/// A fetch under way.
struct Fetch<B> {
    client: ObjectsClient,
    store: B,
    fetched: Fetched,
    /// The contents the trees name, with their sizes.
    contents: BTreeMap<Hash, u64>,
    /// The objects the repository lacks.
    missing: Vec<Hash>,
    /// What it counts as it writes.
    progress: FetchProgress,
    /// The regions of the repository, and those the caller reads.
    regions: RegionAccess,
    /// Each node read, with the names of its entries, by its id: kept where the repository
    /// has regions, to follow the paths of the files once every node is there.
    nodes: BTreeMap<Hash, NamedNode>,
}

/// How far a fetch has come: the objects it wrote, and their bytes, counted as each part of
/// an answer is written. Clones share the counts, so that a caller reads them while the
/// fetch runs.
#[derive(Clone, Debug, Default)]
pub struct FetchProgress(Arc<(AtomicU64, AtomicU64)>);

impl FetchProgress {
    /// The objects written so far.
    pub fn objects(&self) -> u64 {
        self.0.0.load(Ordering::Relaxed)
    }

    /// The bytes of the objects written so far.
    pub fn bytes(&self) -> u64 {
        self.0.1.load(Ordering::Relaxed)
    }

    /// Counts `objects` more objects, of `bytes` bytes.
    fn add(&self, objects: u64, bytes: u64) {
        self.0.0.fetch_add(objects, Ordering::Relaxed);
        self.0.1.fetch_add(bytes, Ordering::Relaxed);
    }
}

impl<B: ObjectBackend> Fetch<B> {
    /// Fetches every node under `root` through one expansion; `false` if the server
    /// refused it for its size, so that the trees are to be read level by level.
    async fn expand(&mut self, root: TreeId) -> Result<bool, ObjectsError> {
        let mut answer = self.client.expand(root, None, None).await?;
        self.fetched.round_trips += 1;
        loop {
            match answer.next().await {
                Ok(Some(part)) => {
                    let written = write(&self.store, part, &self.progress).await?;
                    for object in &written.objects {
                        self.read(object)?;
                    }
                    self.note(&written);
                }
                Ok(None) => return Ok(true),
                Err(_) if answer.exhausted() => return Ok(false),
                Err(error) => return Err(error),
            }
        }
    }

    /// Fetches every node under `root` the store lacks, level by level.
    async fn levels(&mut self, root: TreeId) -> Result<(), ObjectsError> {
        let mut seen = BTreeSet::from([root.hash()]);
        let mut level = vec![(root.hash(), ObjectType::Tree)];
        while !level.is_empty() {
            let held = held(
                &self.store,
                &Namespace::Public,
                level.iter().map(|(id, _)| *id),
            )
            .await?;
            let mut wanted = BTreeMap::new();
            let mut nodes = Vec::new();
            for ((id, ty), held) in level.into_iter().zip(held) {
                let stored = if held {
                    self.store.get(id).await.map_err(ObjectsError::Store)?
                } else {
                    None
                };
                match stored {
                    Some(stored) => {
                        self.fetched.held += 1;
                        nodes.push(Object {
                            id,
                            ty: stored.ty,
                            bytes: stored.bytes,
                            frame: Vec::new(),
                        });
                    }
                    None => {
                        wanted.insert(id, ty);
                    }
                }
            }
            if !wanted.is_empty() {
                self.fetched.round_trips += 1;
                let ids: Vec<Hash> = wanted.keys().copied().collect();
                let batches = ids.chunks(MAX_OBJECT_IDS).map(<[Hash]>::to_vec).collect();
                for written in self.calls(&Namespace::Public, batches).await? {
                    // A node of the type its namer gives: a tree is named as a tree.
                    if let Some(object) = written
                        .objects
                        .iter()
                        .find(|object| wanted.get(&object.id) != Some(&object.ty))
                    {
                        return Err(bad(object.id, Wrong::Type));
                    }
                    self.note(&written);
                    nodes.extend(written.objects);
                }
            }
            let mut next = Vec::new();
            for object in &nodes {
                let node = self.read(object)?;
                let shards = node
                    .shards
                    .into_iter()
                    .map(|id| (id, ObjectType::TreeShard));
                let dirs = node.dirs.into_iter().map(|id| (id, ObjectType::Tree));
                next.extend(shards.chain(dirs).filter(|(id, _)| seen.insert(*id)));
            }
            level = next;
        }
        Ok(())
    }

    /// Reads the node `object`: what it names below it, and, without regions, the contents
    /// of its files, to fetch; with regions, the node with its names, kept to follow the
    /// paths later.
    fn read(&mut self, object: &Object) -> Result<Node, ObjectsError> {
        if self.regions.is_empty() {
            let node = read_node(object)?;
            self.contents.extend(node.files.iter().copied());
            return Ok(node);
        }
        let named =
            named_node(object.ty, &object.bytes).map_err(|why| bad(object.id, Wrong::Node(why)))?;
        let below = Node {
            shards: named.shards.clone(),
            dirs: named.dirs.iter().map(|(_, id)| *id).collect(),
            files: Vec::new(),
        };
        self.nodes.insert(object.id, named);
        Ok(below)
    }

    /// The contents the files under `root` name, by the namespace of each file's path, with
    /// their sizes; and how many are withheld, as in a region the caller does not read.
    /// Walks by path only the directories whose files' namespaces depend on where they are
    /// (a region's folder, one inside one, or one that holds one); below any other, every
    /// file is in one namespace, and each node is read once for it.
    #[expect(
        clippy::type_complexity,
        reason = "contents by namespace, each with its size, and a count"
    )]
    fn paths(
        &self,
        root: TreeId,
    ) -> Result<(BTreeMap<Namespace, BTreeMap<Hash, u64>>, u64), ObjectsError> {
        /// How the files under a node are placed.
        enum Under {
            /// By their paths, under the directory of this path (`""` for the top).
            Path(String),
            /// All in this namespace.
            All(Namespace),
        }
        let map = &self.regions.map;
        let mut found: BTreeMap<Namespace, BTreeMap<Hash, u64>> = BTreeMap::new();
        let mut withheld: BTreeSet<(Namespace, Hash)> = BTreeSet::new();
        let mut seen: BTreeSet<(Namespace, Hash)> = BTreeSet::new();
        let mut stack = vec![(root.hash(), Under::Path(String::new()))];
        let path_of = |dir: &str, name: &str| {
            let text = if dir.is_empty() {
                name.to_owned()
            } else {
                format!("{dir}/{name}")
            };
            RepoPath::new(&text)
                .map(|path| (text, path))
                .map_err(|error| bad(root.hash(), Wrong::Node(error.to_string())))
        };
        let mut place = |ns: Namespace, id: Hash, size: u64| {
            if self.regions.may_read_namespace(&ns) {
                found.entry(ns).or_default().insert(id, size);
            } else {
                withheld.insert((ns, id));
            }
        };
        while let Some((id, under)) = stack.pop() {
            // A node the repository lacks is named missing already.
            let Some(node) = self.nodes.get(&id) else {
                continue;
            };
            match under {
                Under::All(ns) => {
                    if !seen.insert((ns.clone(), id)) {
                        continue;
                    }
                    for (_, content, size) in &node.files {
                        place(ns.clone(), *content, *size);
                    }
                    for below in node.shards.iter().chain(node.dirs.iter().map(|(_, id)| id)) {
                        stack.push((*below, Under::All(ns.clone())));
                    }
                }
                Under::Path(dir) => {
                    for (name, content, size) in &node.files {
                        let (_, path) = path_of(&dir, name.as_str())?;
                        place(map.namespace_of(&path), *content, *size);
                    }
                    for (name, below) in &node.dirs {
                        let (text, path) = path_of(&dir, name.as_str())?;
                        let under = if !map.touches(&text) {
                            Under::All(Namespace::Public)
                        } else if !map.has_inside(&path) {
                            Under::All(map.namespace_of(&path))
                        } else {
                            Under::Path(text)
                        };
                        stack.push((*below, under));
                    }
                    for shard in &node.shards {
                        stack.push((*shard, Under::Path(dir.clone())));
                    }
                }
            }
        }
        Ok((found, withheld.len() as u64))
    }

    /// Fetches the contents `named`, with their sizes, of the namespace `ns`, that the store
    /// lacks there.
    async fn contents(
        &mut self,
        ns: &Namespace,
        named: BTreeMap<Hash, u64>,
    ) -> Result<(), ObjectsError> {
        let held = held(&self.store, ns, named.keys().copied()).await?;
        let mut batches = Vec::new();
        let (mut batch, mut bytes) = (Vec::new(), 0_u64);
        for ((id, size), held) in named.into_iter().zip(held) {
            if held {
                self.fetched.held += 1;
                continue;
            }
            if batch.len() == MAX_OBJECT_IDS || bytes >= CALL_BYTES {
                batches.push(std::mem::take(&mut batch));
                bytes = 0;
            }
            batch.push(id);
            bytes = bytes.saturating_add(size);
        }
        if !batch.is_empty() {
            batches.push(batch);
        }
        if batches.is_empty() {
            return Ok(());
        }
        self.fetched.round_trips += 1;
        for written in self.calls(ns, batches).await? {
            self.note(&written);
        }
        Ok(())
    }

    /// Runs the calls of `batches`, of the namespace `ns`, [`CALLS`] at once, each in a task
    /// of its own that checks its answer and writes it; gives what each wrote.
    async fn calls(
        &self,
        ns: &Namespace,
        batches: Vec<Vec<Hash>>,
    ) -> Result<Vec<Written>, ObjectsError> {
        let mut batches = batches.into_iter();
        let mut running = JoinSet::new();
        let mut done = Vec::new();
        loop {
            while running.len() < CALLS
                && let Some(batch) = batches.next()
            {
                let (client, store) = (self.client.clone(), self.store.clone());
                let (ns, progress) = (ns.clone(), self.progress.clone());
                running.spawn(async move { call(&client, &store, &ns, &batch, &progress).await });
            }
            let Some(ended) = running.join_next().await else {
                return Ok(done);
            };
            match ended {
                Ok(written) => done.push(written?),
                Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
                Err(error) => {
                    return Err(ObjectsError::Remote(transport(
                        TransportKind::Broken,
                        format!("a call of the fetch was cut: {error}"),
                    )));
                }
            }
        }
    }

    /// Notes what was written: the counts, and what is missing.
    fn note(&mut self, written: &Written) {
        self.fetched.trees += written.nodes;
        self.fetched.contents += written.others;
        self.fetched.bytes += written.bytes;
        self.missing.extend_from_slice(&written.missing);
    }
}

/// What a call of a fetch wrote.
#[derive(Default)]
struct Written {
    /// The nodes of trees it wrote.
    objects: Vec<Object>,
    /// How many nodes of trees it wrote.
    nodes: u64,
    /// How many other objects it wrote.
    others: u64,
    /// The bytes of all the objects it wrote.
    bytes: u64,
    /// The ids the repository lacks.
    missing: Vec<Hash>,
}

/// Fetches the objects `ids` of the namespace `ns` into `store`.
async fn call<B: ObjectBackend>(
    client: &ObjectsClient,
    store: &B,
    ns: &Namespace,
    ids: &[Hash],
    progress: &FetchProgress,
) -> Result<Written, ObjectsError> {
    let mut answer = client.get_in(ns, ids).await?;
    let mut all = Written::default();
    let mut part = answer.next().await?;
    while let Some(current) = part {
        let (written, next) = future::join(write(store, current, progress), answer.next()).await;
        let written = written?;
        all.objects.extend(written.objects);
        all.nodes += written.nodes;
        all.others += written.others;
        all.bytes += written.bytes;
        all.missing.extend(written.missing);
        part = next?;
    }
    Ok(all)
}

/// Writes the objects of `part` into `store`, each with its frame in the namespace of the
/// part, all at once, and counts them in `progress`; keeps the nodes of trees, without their
/// frames.
async fn write<B: ObjectBackend>(
    store: &B,
    part: Part,
    progress: &FetchProgress,
) -> Result<Written, ObjectsError> {
    let ns = part.namespace;
    let mut written = Written {
        missing: part.missing,
        ..Written::default()
    };
    let mut puts = Vec::with_capacity(part.objects.len());
    for object in part.objects {
        let Object {
            id,
            ty,
            bytes,
            frame,
        } = object;
        written.bytes += bytes.len() as u64;
        if matches!(ty, ObjectType::Tree | ObjectType::TreeShard) {
            written.nodes += 1;
            puts.push(store.put_frame_in(&ns, ty, id, bytes.clone(), frame));
            written.objects.push(Object {
                id,
                ty,
                bytes,
                frame: Vec::new(),
            });
        } else {
            written.others += 1;
            puts.push(store.put_frame_in(&ns, ty, id, bytes, frame));
        }
    }
    for put in future::join_all(puts).await {
        put.map_err(ObjectsError::Store)?;
    }
    progress.add(written.nodes + written.others, written.bytes);
    Ok(written)
}

/// What the node `object` names.
fn read_node(object: &Object) -> Result<Node, ObjectsError> {
    node(object.ty, &object.bytes).map_err(|why| bad(object.id, Wrong::Node(why)))
}

/// A wrong answer about the object `id`.
fn bad(id: Hash, wrong: Wrong) -> ObjectsError {
    ObjectsError::BadAnswer(BadAnswer {
        id: Some(id),
        wrong,
    })
}

/// Whether `store` holds each object of `ids` in the namespace `ns`, in their order.
async fn held<B: ObjectBackend>(
    store: &B,
    ns: &Namespace,
    ids: impl Iterator<Item = Hash>,
) -> Result<Vec<bool>, ObjectsError> {
    stream::iter(ids)
        .map(|id| store.has_in(ns, id))
        .buffered(LOOKUPS)
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(|held| held.map_err(ObjectsError::Store))
        .collect()
}
