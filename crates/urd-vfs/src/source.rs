//! Where the base comes from: [`Source`], which gives objects by id, as the node daemon's
//! cache does, and [`MemSource`], which holds them in memory.

use std::collections::BTreeMap;
use std::future::{self, Future};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use urd_types::Hash;
use urd_types::id::ContentId;
use urd_types::shard::{Fetch, NewObject};

/// The objects of the base: the nodes of its trees, and the contents of its files.
///
/// The core checks what it is given: a tree's nodes against their ids as it reads them, a
/// content against its id before it keeps it.
pub trait Source: Send + Sync + 'static {
    /// The bytes of the node of a tree whose hash is `hash` (the root of a directory, or a
    /// shard of a large one), or `None` if the source lacks it.
    ///
    /// # Errors
    ///
    /// If the source fails.
    fn tree_node(&self, hash: Hash) -> impl Future<Output = io::Result<Option<Vec<u8>>>> + Send;

    /// The bytes of the content `id`, or `None` if the source lacks it.
    ///
    /// # Errors
    ///
    /// If the source fails.
    fn content(&self, id: ContentId) -> impl Future<Output = io::Result<Option<Vec<u8>>>> + Send;
}

/// The reader of trees over a [`Source`].
pub(crate) struct Nodes<'a, S>(pub(crate) &'a S);

impl<S: Source> Fetch for Nodes<'_, S> {
    type Error = io::Error;

    fn fetch(&mut self, hash: Hash) -> impl Future<Output = io::Result<Option<Vec<u8>>>> + Send {
        self.0.tree_node(hash)
    }
}

/// A source in memory, which answers at once: for tests, and for a base built in memory.
///
/// It counts what it was asked, so that a test can see what a call fetched. Clones share
/// the objects and the counts.
#[derive(Clone, Debug, Default)]
pub struct MemSource {
    shared: Arc<Shared>,
}

#[derive(Debug, Default)]
struct Shared {
    nodes: Mutex<BTreeMap<Hash, Arc<[u8]>>>,
    contents: Mutex<BTreeMap<ContentId, Arc<[u8]>>>,
    node_reads: AtomicU64,
    content_reads: AtomicU64,
}

impl MemSource {
    /// An empty source.
    pub fn new() -> Self {
        Self::default()
    }

    /// Keeps the node of a tree, as [`Tree::build`](urd_types::tree::Tree::build) gives
    /// it.
    pub fn put_node(&self, object: NewObject) {
        let mut nodes = self
            .shared
            .nodes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        nodes.insert(object.hash, object.bytes.into());
    }

    /// Keeps `bytes` as a content, and gives its id.
    pub fn put_content(&self, bytes: &[u8]) -> ContentId {
        let id = ContentId::of(bytes);
        let mut contents = self
            .shared
            .contents
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        contents.insert(id, bytes.into());
        id
    }

    /// The number of reads of nodes of trees so far.
    pub fn node_reads(&self) -> u64 {
        self.shared.node_reads.load(Ordering::SeqCst)
    }

    /// The number of reads of contents so far.
    pub fn content_reads(&self) -> u64 {
        self.shared.content_reads.load(Ordering::SeqCst)
    }
}

impl Source for MemSource {
    fn tree_node(&self, hash: Hash) -> impl Future<Output = io::Result<Option<Vec<u8>>>> + Send {
        self.shared.node_reads.fetch_add(1, Ordering::SeqCst);
        let nodes = self
            .shared
            .nodes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        future::ready(Ok(nodes.get(&hash).map(|bytes| bytes.to_vec())))
    }

    fn content(&self, id: ContentId) -> impl Future<Output = io::Result<Option<Vec<u8>>>> + Send {
        self.shared.content_reads.fetch_add(1, Ordering::SeqCst);
        let contents = self
            .shared
            .contents
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        future::ready(Ok(contents.get(&id).map(|bytes| bytes.to_vec())))
    }
}
