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
//!
//! # Namespaces
//!
//! Contents and their chunks live in a namespace ([`Namespace`]): the public one, or a
//! region's. A call names the region it works in, and the server serves an object of a
//! namespace only from that namespace: an id held in a region alone is missing from the
//! public namespace and from every other region. The regions a server knows are those of
//! the repository, read at each call that needs them ([`RepoApi::regions`]); a call
//! naming another region is refused with `not_found`, naming it. A part of an answer holds
//! frames of one namespace, and says which ([`Part::namespace`]). An expansion reads the
//! contents of each file from the namespace of its path, and only those of the public
//! namespace and of the regions the call lists: the others are named missing.
//!
//! A call in a region's namespace needs its caller (the user its token names) among the
//! readers of the region and of every region around it, or among their writers for a put:
//! `Get`, `Has` and each region an `Expand` lists are refused with `permission_denied`
//! otherwise, and so is `Put`. A server that checks no token checks no region either.
//!
//! [`RepoApi::regions`]: urd_engine::RepoApi::regions

mod client;
mod fetch;
mod serve;

pub use serve::{expanded, expanded_in};

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use connectrpc::ConnectError;
use urd_engine::{Error, Refusal, RegionMap};
use urd_store::{Namespace, ObjectBackend, Put, RegionId, StoreError};
use urd_types::Hash;
use urd_types::object::{Object as _, ObjectType};
use urd_types::path::Name;
use urd_types::tree::{Entry, TreeRoot, TreeShard};

use crate::errors::to_connect;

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
/// any [`ObjectBackend`], behind one type, with the regions of the repository, none by
/// default.
///
/// A [`Resolve`](crate::Resolve) gives one for each repository whose objects it serves.
#[derive(Clone)]
pub struct ObjectStore {
    store: Arc<dyn Erased>,
    regions: RegionMap,
}

impl ObjectStore {
    /// The store `store`, of a repository without regions: a call that names one is
    /// refused.
    pub fn new<B: ObjectBackend>(store: B) -> Self {
        Self {
            store: Arc::new(store),
            regions: RegionMap::new(),
        }
    }

    /// The same store, of a repository whose regions are `regions`: the calls that name one
    /// of them are served from its namespace, and an expansion reads the contents of each
    /// file from the namespace of its path. The service of objects reads the regions of the
    /// repository at each call that needs them, and serves with the store so made.
    #[must_use]
    pub fn with_regions(mut self, regions: RegionMap) -> Self {
        self.regions = regions;
        self
    }

    /// The regions of the repository.
    pub fn regions(&self) -> &RegionMap {
        &self.regions
    }

    /// The region a call names with `region`, which the repository must have.
    ///
    /// # Errors
    ///
    /// `invalid_argument` for a region whose id breaks the rule of region ids, and
    /// `not_found`, naming it, for one the repository does not have.
    pub(crate) fn region(&self, region: &str) -> Result<RegionId, ConnectError> {
        let region = region_id(region)?;
        if self.regions.contains(&region) {
            Ok(region)
        } else {
            Err(to_connect(&Error::Refused(Refusal::UnknownRegion {
                region,
            })))
        }
    }

    /// The frame of the object `id` in the namespace `ns`, as the store holds it; see
    /// [`ObjectBackend::frame_in`].
    pub(crate) fn frame_in(&self, ns: &Namespace, id: Hash) -> Boxed<Option<Vec<u8>>> {
        self.store.frame(ns.clone(), id)
    }

    /// Whether the store holds the object `id` in the namespace `ns`.
    pub(crate) fn has_in(&self, ns: &Namespace, id: Hash) -> Boxed<bool> {
        self.store.has(ns.clone(), id)
    }

    /// Stores the object `id`, of type `ty`, whose bytes are `bytes`, in the namespace `ns`.
    pub(crate) fn put_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> Boxed<Put> {
        self.store.put(ns.clone(), ty, id, bytes)
    }
}

impl fmt::Debug for ObjectStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObjectStore")
            .field("regions", &self.regions)
            .finish_non_exhaustive()
    }
}

/// The id of the region `region` names, as a call gives it.
///
/// # Errors
///
/// `invalid_argument` if it breaks the rule of region ids.
pub(crate) fn region_id(region: &str) -> Result<RegionId, ConnectError> {
    crate::wire::region(region).map_err(ConnectError::from)
}

/// An [`ObjectBackend`] whose futures are boxed and own what they need.
trait Erased: Send + Sync + 'static {
    fn frame(&self, ns: Namespace, id: Hash) -> Boxed<Option<Vec<u8>>>;
    fn has(&self, ns: Namespace, id: Hash) -> Boxed<bool>;
    fn put(&self, ns: Namespace, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Boxed<Put>;
}

impl<B: ObjectBackend> Erased for B {
    fn frame(&self, ns: Namespace, id: Hash) -> Boxed<Option<Vec<u8>>> {
        let store = self.clone();
        Box::pin(async move { store.frame_in(&ns, id).await })
    }

    fn has(&self, ns: Namespace, id: Hash) -> Boxed<bool> {
        let store = self.clone();
        Box::pin(async move { store.has_in(&ns, id).await })
    }

    fn put(&self, ns: Namespace, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Boxed<Put> {
        let store = self.clone();
        Box::pin(async move { store.put_in(&ns, ty, id, bytes).await })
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

/// What a node of a tree names, with the names of its entries: for an expansion that
/// follows the paths of the files.
#[derive(Debug, Default)]
pub(crate) struct NamedNode {
    /// The nodes below it of the same directory: the shards of a large one.
    pub(crate) shards: Vec<Hash>,
    /// The roots of its subdirectories, with their names.
    pub(crate) dirs: Vec<(Name, Hash)>,
    /// The contents of its files, with their names and sizes.
    pub(crate) files: Vec<(Name, Hash, u64)>,
}

/// What the node of type `ty` whose bytes are `bytes` names: a tree, or a shard of one.
pub(crate) fn node(ty: ObjectType, bytes: &[u8]) -> Result<Node, String> {
    let (entries, shards) = entries(ty, bytes)?;
    let mut node = Node {
        shards,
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

/// What the node of type `ty` whose bytes are `bytes` names, with the names of its entries.
pub(crate) fn named_node(ty: ObjectType, bytes: &[u8]) -> Result<NamedNode, String> {
    let (entries, shards) = entries(ty, bytes)?;
    let mut node = NamedNode {
        shards,
        ..NamedNode::default()
    };
    for (name, entry) in entries {
        match entry {
            Entry::Dir { tree, .. } => node.dirs.push((name, tree.hash())),
            Entry::File { content, size, .. } => node.files.push((name, content.hash(), size)),
        }
    }
    Ok(node)
}

/// The entries of the node of type `ty` whose bytes are `bytes`, and the shards it points
/// to.
fn entries(ty: ObjectType, bytes: &[u8]) -> Result<(BTreeMap<Name, Entry>, Vec<Hash>), String> {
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
    let shards = pointers
        .iter()
        .map(|pointer| pointer.shard.hash())
        .collect();
    Ok((entries, shards))
}
