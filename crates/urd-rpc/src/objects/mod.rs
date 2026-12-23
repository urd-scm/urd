//! Objects by their ids, as their frames: the service `urd.objects.v1.Objects`, served
//! beside the repository's ([`serve`]), its client ([`ObjectsClient`]), and the fetch of a
//! tree into a store ([`ObjectsClient::fetch`]).
//!
//! The service is want-only: the client names what it wants, and the server gives it. An
//! object travels as the frame its store holds it in, compressed or not: the server reads it
//! and sends it, and never encodes it again. So serving costs the server a read, and a
//! check of a checksum, an object.
//!
//! Neither side trusts the other. The client checks every frame it is given: that it
//! decodes, that its payload unpacks, that its bytes hash to the id asked, and that it was
//! asked for, once. A frame that fails is refused, naming the object, and is never stored.
//! The server checks every frame it is given in the same way, before storing any of them,
//! and takes only what the client may make: contents, the chunks of large contents, and
//! the nodes of lists of file changes. Trees and changesets are the repository's to make,
//! from what it checks.
//!
//! # Bounds
//!
//! A call names at most [`MAX_OBJECT_IDS`] ids, or stores at most
//! [`MAX_ITEMS`](urd_engine::MAX_ITEMS) objects of at most
//! [`MAX_CALL_BYTES`](urd_engine::MAX_CALL_BYTES) in all. The frames come in parts of about
//! [`PART_BYTES`], or one larger object alone. The server reads a few objects ahead of the
//! part it sends, and no further: a client that reads slowly holds the server's stream at
//! HTTP/2's flow control, which stops the server's reads in turn, so a slow client costs
//! the server a part and those few objects, not the call.
//!
//! An expansion gives at most [`MAX_EXPANDED`] objects, past which it fails with
//! `resource_exhausted`; a fetch then reads the trees level by level.

mod client;
mod fetch;
mod serve;

pub use serve::expanded;

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use urd_store::{ObjectBackend, Put, StoreError};
use urd_types::Hash;
use urd_types::object::{Object as _, ObjectType};
use urd_types::tree::{Entry, TreeRoot, TreeShard};

pub use client::{Answer, BadAnswer, Object, ObjectsClient, ObjectsError, Part, Wrong};
pub use fetch::{FetchProgress, Fetched, Trees};

/// The most ids a call of `Get` or `Has` names.
pub const MAX_OBJECT_IDS: usize = 4096;

/// About how many bytes of frames a part of an answer carries: a part ends once it holds
/// this many, so it is at most this much and one object more.
pub const PART_BYTES: usize = 1 << 20;

/// The most objects an expansion gives.
pub const MAX_EXPANDED: usize = 1 << 18;

/// How many objects the server reads ahead of the part it sends.
const READS_AHEAD: usize = 4;

/// What a future of a store gives, boxed, so that a store of any type serves.
type Boxed<T> = Pin<Box<dyn Future<Output = Result<T, StoreError>> + Send + 'static>>;

/// The store of objects of a repository, as the service of objects reads and writes it:
/// any [`ObjectBackend`], behind one type.
///
/// A [`Resolve`](crate::Resolve) gives one for each repository whose objects it serves.
#[derive(Clone)]
pub struct ObjectStore(Arc<dyn Erased>);

impl ObjectStore {
    /// The store `store`.
    pub fn new<B: ObjectBackend>(store: B) -> Self {
        Self(Arc::new(store))
    }

    /// The frame of the object `id`, as the store holds it; see [`ObjectBackend::frame`].
    pub(crate) fn frame(&self, id: Hash) -> Boxed<Option<Vec<u8>>> {
        self.0.frame(id)
    }

    /// Whether the store holds the object `id`.
    pub(crate) fn has(&self, id: Hash) -> Boxed<bool> {
        self.0.has(id)
    }

    /// Stores the object `id`, of type `ty`, whose bytes are `bytes`.
    pub(crate) fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Boxed<Put> {
        self.0.put(ty, id, bytes)
    }
}

impl fmt::Debug for ObjectStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ObjectStore")
    }
}

/// An [`ObjectBackend`] whose futures are boxed and own what they need.
trait Erased: Send + Sync + 'static {
    fn frame(&self, id: Hash) -> Boxed<Option<Vec<u8>>>;
    fn has(&self, id: Hash) -> Boxed<bool>;
    fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Boxed<Put>;
}

impl<B: ObjectBackend> Erased for B {
    fn frame(&self, id: Hash) -> Boxed<Option<Vec<u8>>> {
        let store = self.clone();
        Box::pin(async move { store.frame(id).await })
    }

    fn has(&self, id: Hash) -> Boxed<bool> {
        let store = self.clone();
        Box::pin(async move { store.has(id).await })
    }

    fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Boxed<Put> {
        let store = self.clone();
        Box::pin(async move { store.put(ty, id, bytes).await })
    }
}

/// What a node of a tree names.
#[derive(Debug, Default)]
pub(crate) struct Node {
    /// The nodes below it of the same directory: the shards of a large one.
    pub(crate) shards: Vec<Hash>,
    /// The roots of its subdirectories.
    pub(crate) dirs: Vec<Hash>,
    /// The contents of its files, with their sizes.
    pub(crate) files: Vec<(Hash, u64)>,
}

/// What the node of type `ty` whose bytes are `bytes` names: a tree, or a shard of one.
pub(crate) fn node(ty: ObjectType, bytes: &[u8]) -> Result<Node, String> {
    let (entries, pointers) = match ty {
        ObjectType::Tree => match TreeRoot::from_bytes(bytes).map_err(|error| error.to_string())? {
            TreeRoot::Flat(tree) => (tree.entries, Vec::new()),
            TreeRoot::Sharded { pointers, .. } => (BTreeMap::new(), pointers),
        },
        ObjectType::TreeShard => {
            match TreeShard::from_bytes(bytes).map_err(|error| error.to_string())? {
                TreeShard::Entries(entries) => (entries, Vec::new()),
                TreeShard::Pointers { pointers, .. } => (BTreeMap::new(), pointers),
            }
        }
        other => return Err(format!("an object of type {other:?}, not a node of a tree")),
    };
    let mut node = Node {
        shards: pointers
            .iter()
            .map(|pointer| pointer.shard.hash())
            .collect(),
        ..Node::default()
    };
    for entry in entries.into_values() {
        match entry {
            Entry::Dir { tree, .. } => node.dirs.push(tree.hash()),
            Entry::File { content, size, .. } => node.files.push((content.hash(), size)),
        }
    }
    Ok(node)
}
