//! Where the base comes from: [`Source`], which gives objects by id, as the node daemon's
//! cache does, and [`MemSource`], which holds them in memory.

use std::collections::BTreeMap;
use std::future::{self, Future};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use urd_types::Hash;
use urd_types::conflict::Conflict;
use urd_types::id::{ConflictId, ContentId};
use urd_types::object::Object as _;
use urd_types::shard::{Checked, CheckedNodes, Fetch, NewObject};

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

    /// The bytes of the conflict object `id`, which a tree of a workspace's changeset may
    /// name, or `None` if the source lacks it: the conflict is then not shown. The default
    /// lacks every one.
    ///
    /// # Errors
    ///
    /// If the source fails.
    fn conflict(&self, id: ConflictId) -> impl Future<Output = io::Result<Option<Vec<u8>>>> + Send {
        let _ = id;
        future::ready(Ok(None))
    }
}

/// The most nodes of trees a workspace remembers having checked: 16,384, which take 528 KiB
/// (see [`CheckedNodes`]). A node it remembers, read again, is checked against its id and
/// its place in its tree, not alone again; one it forgot is checked in full again.
pub(crate) const CHECKED_NODES: usize = 1 << 14;

/// The reader of trees over a [`Source`], which remembers in `checked` the nodes it checked
/// in full (see [`Fetch::checked`]): what the source gives for a node it remembers is still
/// checked against the node's id, before anything else.
pub(crate) struct Nodes<'a, S> {
    source: &'a S,
    checked: &'a Mutex<CheckedNodes>,
}

impl<'a, S> Nodes<'a, S> {
    /// The reader of the trees of `source`, remembering the nodes checked in `checked`.
    pub(crate) fn new(source: &'a S, checked: &'a Mutex<CheckedNodes>) -> Self {
        Self { source, checked }
    }
}

impl<S: Source> Fetch for Nodes<'_, S> {
    type Error = io::Error;

    fn fetch(&mut self, hash: Hash) -> impl Future<Output = io::Result<Option<Vec<u8>>>> + Send {
        self.source.tree_node(hash)
    }

    fn checked(&mut self, hash: Hash) -> Option<Checked> {
        let checked = self.checked.lock().unwrap_or_else(PoisonError::into_inner);
        checked.get(hash)
    }

    fn note_checked(&mut self, hash: Hash, checked: Checked) {
        let mut memory = self.checked.lock().unwrap_or_else(PoisonError::into_inner);
        memory.insert(hash, checked);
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
    conflicts: Mutex<BTreeMap<ConflictId, Arc<[u8]>>>,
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

    /// Keeps `conflict`, by its id.
    pub fn put_conflict(&self, conflict: &Conflict) {
        let mut conflicts = self
            .shared
            .conflicts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        conflicts.insert(conflict.id(), conflict.to_bytes().into());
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

    fn conflict(&self, id: ConflictId) -> impl Future<Output = io::Result<Option<Vec<u8>>>> + Send {
        let conflicts = self
            .shared
            .conflicts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        future::ready(Ok(conflicts.get(&id).map(|bytes| bytes.to_vec())))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, PoisonError};

    use futures_util::FutureExt;
    use urd_types::id::TreeId;
    use urd_types::object::ObjectType;
    use urd_types::path::Name;
    use urd_types::shard::{CheckedNodes, FetchError, NewObject, ReadError};
    use urd_types::tree::{Entry, Tree};

    use super::{MemSource, Nodes};

    /// A directory of 1,000 files, sharded, built into `source`: its id and its entries.
    fn directory(source: &MemSource) -> (TreeId, Tree) {
        let tree = Tree {
            entries: (0..1_000_u32)
                .map(|i| {
                    let name = Name::new(format!("file{i:04}")).unwrap();
                    let entry = Entry::File {
                        content: urd_types::id::ContentId::of(&i.to_le_bytes()),
                        size: 10,
                        kind: urd_types::changeset::FileKind::Regular,
                    };
                    (name, entry)
                })
                .collect(),
        };
        let id = tree.build(|object| source.put_node(object));
        (id, tree)
    }

    fn read(
        id: TreeId,
        source: &MemSource,
        checked: &Mutex<CheckedNodes>,
    ) -> Result<Tree, FetchError<std::io::Error>> {
        Tree::read_async(id, Nodes::new(source, checked))
            .now_or_never()
            .unwrap()
    }

    #[test]
    fn the_reader_of_trees_remembers_the_nodes_it_checked_and_refuses_one_whose_bytes_change() {
        let source = MemSource::new();
        let (id, tree) = directory(&source);
        let checked = Mutex::new(CheckedNodes::new(64));
        assert_eq!(read(id, &source, &checked).unwrap(), tree);
        let remembered = |hash| {
            checked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(hash)
                .is_some()
        };
        assert!(remembered(id.hash()), "the root is remembered");
        assert_eq!(read(id, &source, &checked).unwrap(), tree, "read again");

        // The root, remembered, given other bytes: those of an empty tree.
        let empty = Tree::default();
        let mut bytes = Vec::new();
        empty.build(|object| bytes = object.bytes);
        source.put_node(NewObject {
            ty: ObjectType::Tree,
            hash: id.hash(),
            bytes,
        });
        match read(id, &source, &checked) {
            Err(FetchError::Read(ReadError::WrongHash(hash))) => assert_eq!(hash, id.hash()),
            other => panic!("the root's other bytes are refused, not {other:?}"),
        }
    }

    #[test]
    fn a_source_in_memory_counts_each_node_it_is_asked_for() {
        let source = MemSource::new();
        let (id, tree) = directory(&source);
        assert_eq!(source.node_reads(), 0);
        let checked = Mutex::new(CheckedNodes::new(64));
        assert_eq!(read(id, &source, &checked).unwrap(), tree);
        let once = source.node_reads();
        assert!(once > 1, "a sharded tree is more than one node: {once}");
        read(id, &source, &checked).unwrap();
        assert_eq!(source.node_reads(), 2 * once);
    }
}
