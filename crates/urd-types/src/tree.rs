//! Trees: the contents of a directory.
//!
//! Trees are derived from changesets, never part of them, but they are objects clients fetch,
//! so their format is fixed here. A tree is **history-independent**: the same directory
//! contents always give the same [`TreeId`], however they were reached.
//! That is what makes equal subtrees cheap to skip in diffs and status, and lets caches share
//! them.
//!
//! Entries carry what a virtual filesystem needs to answer `stat` and plan fetches without
//! loading anything else: a file's size, and a directory's [`Rollup`].
//!
//! # Large directories
//!
//! A directory whose entries take more than the
//! [flat limit](crate::shard::MapKind::flat_limit) of trees, 2,048 bytes, is cut into shards by
//! the rule of [`shard`], unless the rule makes one node of them. A [`TreeId`] always names the
//! object at the top, a [`TreeRoot`]: the whole directory when it is small, or one node
//! ([`TreeRoot::Flat`]), its root when it is large ([`TreeRoot::Sharded`]). The nodes below the
//! root are [`TreeShard`]s.
//!
//! [`Tree`] is a whole directory in memory, of any size. [`Tree::id`] and [`Tree::build`] give
//! its id and its objects through a [`TreeBuilder`], which also builds directories too large
//! to hold in memory, from their entries in order. [`entries_async`], [`lookup_async`] and
//! [`Tree::read_async`] read a stored tree back from a store that may wait ([`Fetch`]);
//! [`check_layout_async`] checks that a stored tree is laid out as the rule says;
//! [`entries_after_async`] reads the entries after a name, reading one node per level to
//! find its place, for a listing in pages. Each has a form that takes a function returning
//! the bytes at once: [`entries`], [`lookup`], [`Tree::read`], [`check_layout`],
//! [`entries_after`].
//!
//! [`diff_async`] tells what differs between two stored directories, reading only the nodes
//! of each layout that the other does not hold, and [`diff_files_async`] what differs between
//! two stored trees file by file, to any depth, going only into the directories that differ.
//! [`diff_after_async`] starts after a name, finding its place on each side as a lookup does,
//! and [`diff_files_after_async`] after a path, in the directories of each of its names.
//! [`diff`], [`diff_files`], [`diff_after`] and [`diff_files_after`] are their forms with a
//! function.
//!
//! # Encoding
//!
//! A map {0: list of items, 1: level}, the list omitted when empty, the level when 0.
//!
//! | Object | Tag | Level | Items |
//! |---|---|---|---|
//! | [`TreeRoot::Flat`] | `0x20` | 0 | entries, sorted by name |
//! | [`TreeRoot::Sharded`] | `0x20` | 1 and up | at least two pointers, sorted by first name, which carry more than the [flat limit](crate::shard::MapKind::flat_limit) of entries |
//! | [`TreeShard::Entries`] | `0x21` | 0 | entries, sorted by name |
//! | [`TreeShard::Pointers`] | `0x21` | 1 and up | pointers, sorted by first name |
//!
//! An item is a list:
//!
//! | Item                | Encoding                                                     |
//! |---------------------|--------------------------------------------------------------|
//! | regular file        | `[name, 0, content id, size]`                                |
//! | executable file     | `[name, 1, content id, size]`                                |
//! | symlink             | `[name, 2, content id, size]`                                |
//! | directory           | `[name, 3, tree id, files, dirs, bytes]`                     |
//! | pointer to a shard  | `[first name, 4, shard id, files, dirs, bytes, count, size]` |
//! | conflict            | `[name, 5, conflict id]`                                     |
//!
//! A conflict ([`Entry::Conflict`]) counts as a file of no bytes in the totals of its
//! directory: what it holds is in its sides (see [`conflict`](crate::conflict)).
//!
//! A pointer's `files`, `dirs` and `bytes` are the totals of the entries below it, summed as
//! [`Tree::rollup`] sums them; `count` is their number, and `size` the sum of their sizes
//! ([`entry_size`]). So the totals of a sharded directory are the sums over its root's
//! pointers ([`TreeRoot::rollup`]).

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::num::NonZeroU8;
use std::ops::Range;

use crate::Hash;
#[cfg(test)]
use crate::cbor::Value;
use crate::cbor::{self, DecodeError, Reader};
use crate::changeset::FileKind;
use crate::id::{ConflictId, ContentId, TreeId, TreeKind, TreeShardId, TreeShardKind};
use crate::object::{Object, ObjectError, ObjectType};
use crate::path::{self, Name, PathError, RepoPath};
use crate::schema;
use crate::shard::{
    self, AsyncWalk, BuildError, Builder, Built, Change, Compare, DiffError, Fetch, FetchError,
    Item, LayoutError, Map, MapKind, NewObject, Node, Params, ReadError, Ready, Skim, Start, Top,
    UpdateError, Walk,
};

/// The contents of a directory, by name. See the [module documentation](self).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tree {
    /// The entries, sorted by name (bytewise).
    pub entries: BTreeMap<Name, Entry>,
}

/// An entry of a tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Entry {
    /// A file.
    File {
        /// The file's contents.
        content: ContentId,
        /// The size of the contents in bytes.
        size: u64,
        /// What kind of file it is.
        kind: FileKind,
    },
    /// A subdirectory.
    Dir {
        /// Its tree.
        tree: TreeId,
        /// Totals over everything inside it.
        rollup: Rollup,
    },
    /// A conflict: where a file would be, the sides of a merge disagree, and the conflict
    /// names what each holds. Only the tree of a changeset of a workspace holds one.
    Conflict {
        /// The conflict.
        conflict: ConflictId,
    },
}

/// Totals over everything inside a directory, at any depth.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rollup {
    /// The number of files.
    pub files: u64,
    /// The number of directories, not counting the directory itself.
    pub dirs: u64,
    /// The total size of the files, in bytes.
    pub bytes: u64,
}

impl Rollup {
    /// What one entry adds to the totals of its directory.
    fn of(entry: &Entry) -> Self {
        match *entry {
            Entry::File { size, .. } => Self {
                files: 1,
                dirs: 0,
                bytes: size,
            },
            Entry::Dir { rollup, .. } => Self {
                files: rollup.files,
                dirs: rollup.dirs.saturating_add(1),
                bytes: rollup.bytes,
            },
            Entry::Conflict { .. } => Self {
                files: 1,
                dirs: 0,
                bytes: 0,
            },
        }
    }

    /// The sum, saturating. All the terms are counts, so saturating at each step gives the
    /// same result in any order: the true sum, or `u64::MAX`.
    fn add(self, other: Self) -> Self {
        Self {
            files: self.files.saturating_add(other.files),
            dirs: self.dirs.saturating_add(other.dirs),
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }
}

impl Tree {
    /// The entry called `name`, if any.
    pub fn get(&self, name: &str) -> Option<&Entry> {
        self.entries.get(name)
    }

    /// The totals over this tree, computed from its entries: what a directory entry
    /// pointing to it must carry.
    ///
    /// The sums saturate at `u64::MAX` rather than overflow, since entries come from
    /// untrusted objects.
    pub fn rollup(&self) -> Rollup {
        self.entries
            .values()
            .fold(Rollup::default(), |total, entry| match *entry {
                Entry::File { size, .. } => Rollup {
                    files: total.files.saturating_add(1),
                    dirs: total.dirs,
                    bytes: total.bytes.saturating_add(size),
                },
                Entry::Dir { rollup, .. } => Rollup {
                    files: total.files.saturating_add(rollup.files),
                    dirs: total.dirs.saturating_add(1).saturating_add(rollup.dirs),
                    bytes: total.bytes.saturating_add(rollup.bytes),
                },
                Entry::Conflict { .. } => Rollup {
                    files: total.files.saturating_add(1),
                    dirs: total.dirs,
                    bytes: total.bytes,
                },
            })
    }

    /// The identifier of this tree: of its one object if it is small, of its root if it is
    /// sharded. See [`build`](Self::build).
    pub fn id(&self) -> TreeId {
        self.build(|_| {})
    }

    /// Builds this tree: gives every object it is made of to `sink`, the root last, and
    /// returns its identifier.
    pub fn build(&self, sink: impl FnMut(NewObject)) -> TreeId {
        build_with(Params::of(MapKind::Tree), &self.entries, sink)
    }

    /// Reads the whole tree whose id is `root`, with `read`, which gives the bytes of an
    /// object from its hash. See [`entries`].
    ///
    /// # Errors
    ///
    /// A [`ReadError`] if an object is missing, or the objects are not a valid layout.
    pub fn read<R: FnMut(Hash) -> Option<Vec<u8>>>(
        root: TreeId,
        read: R,
    ) -> Result<Self, ReadError> {
        shard::now(Self::read_async(root, Ready(read))).map_err(shard::infallible)
    }

    /// Reads the whole tree whose id is `root` from a store that may wait. See
    /// [`entries_async`]; [`read`](Self::read) is the same with a function that has the
    /// bytes at hand.
    ///
    /// # Errors
    ///
    /// [`FetchError::Fetch`] if the store fails, [`FetchError::Read`] if an object is
    /// missing or the objects are not a valid layout.
    pub async fn read_async<F: Fetch>(
        root: TreeId,
        fetch: F,
    ) -> Result<Self, FetchError<F::Error>> {
        let mut walk = entries_async(root, fetch);
        let mut entries = BTreeMap::new();
        while let Some(entry) = walk.next().await {
            let (name, entry) = entry?;
            entries.insert(name, entry);
        }
        Ok(Self { entries })
    }
}

/// The object a [`TreeId`] names (tag `0x20`): a whole small directory, or the root of a
/// large one. See the [module documentation](self).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeRoot {
    /// A directory whose entries fit in the flat limit, or that the cut rule makes one node
    /// of: its encoding is the one trees have always had.
    Flat(Tree),
    /// The root of a sharded directory: pointers to the shards of the level below.
    Sharded {
        /// The level of the root: 1 above the shards it points to.
        level: NonZeroU8,
        /// At least two pointers, sorted by first name, which carry more than the
        /// [flat limit](crate::shard::MapKind::flat_limit) of entries: a smaller directory is
        /// flat.
        pointers: Vec<TreePointer>,
    },
}

impl TreeRoot {
    /// The level of the root: 0 when it is flat.
    pub fn level(&self) -> u8 {
        match self {
            Self::Flat(_) => 0,
            Self::Sharded { level, .. } => level.get(),
        }
    }

    /// The totals over the whole directory: its entries' if it is flat, its pointers' if it
    /// is sharded.
    pub fn rollup(&self) -> Rollup {
        match self {
            Self::Flat(tree) => tree.rollup(),
            Self::Sharded { pointers, .. } => pointers
                .iter()
                .fold(Rollup::default(), |sum, pointer| sum.add(pointer.rollup)),
        }
    }

    /// Decodes and checks with the constants `params`.
    pub(crate) fn decode_with(bytes: &[u8], params: Params) -> Result<Self, ObjectError> {
        Ok(match TreeMap::decode_root(bytes, params)?.node {
            // The entries come sorted, each name once: the map is built from them in order.
            Node::Entries(entries) => Self::Flat(Tree {
                entries: entries.into_iter().collect(),
            }),
            Node::Pointers(level, pointers) => Self::Sharded { level, pointers },
        })
    }
}

impl Object for TreeRoot {
    const TYPE: ObjectType = ObjectType::Tree;
    type Kind = TreeKind;

    fn to_bytes(&self) -> Vec<u8> {
        match self {
            Self::Flat(tree) => shard::entries_node::<TreeMap>(Self::TYPE, tree.entries.iter()),
            Self::Sharded { level, pointers } => {
                shard::pointers_node::<TreeMap>(Self::TYPE, level.get(), pointers)
            }
        }
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, ObjectError> {
        Self::decode_with(bytes, Params::of(MapKind::Tree))
    }
}

/// A node of a large directory below its root (tag `0x21`). See the
/// [module documentation](self).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeShard {
    /// A shard of level 0: entries, at least one.
    Entries(BTreeMap<Name, Entry>),
    /// A shard above level 0: pointers to the shards of the level below, at least one.
    Pointers {
        /// The level of the shard.
        level: NonZeroU8,
        /// The pointers, sorted by first name.
        pointers: Vec<TreePointer>,
    },
}

impl TreeShard {
    /// The level of the shard.
    pub fn level(&self) -> u8 {
        match self {
            Self::Entries(_) => 0,
            Self::Pointers { level, .. } => level.get(),
        }
    }

    /// Decodes and checks with the constants `params`.
    pub(crate) fn decode_with(bytes: &[u8], params: Params) -> Result<Self, ObjectError> {
        Ok(match TreeMap::decode_shard(bytes, params)?.node {
            Node::Entries(entries) => Self::Entries(entries.into_iter().collect()),
            Node::Pointers(level, pointers) => Self::Pointers { level, pointers },
        })
    }
}

impl Object for TreeShard {
    const TYPE: ObjectType = ObjectType::TreeShard;
    type Kind = TreeShardKind;

    fn to_bytes(&self) -> Vec<u8> {
        match self {
            Self::Entries(entries) => shard::entries_node::<TreeMap>(Self::TYPE, entries.iter()),
            Self::Pointers { level, pointers } => {
                shard::pointers_node::<TreeMap>(Self::TYPE, level.get(), pointers)
            }
        }
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, ObjectError> {
        Self::decode_with(bytes, Params::of(MapKind::Tree))
    }
}

/// A pointer to a shard of the level below, in a root or a shard above level 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreePointer {
    /// The first name in the shard.
    pub first: Name,
    /// The shard.
    pub shard: TreeShardId,
    /// The totals of the entries below, summed as [`Tree::rollup`] sums them.
    pub rollup: Rollup,
    /// The number of entries below.
    pub count: u64,
    /// The sum of the sizes of the entries below: the lengths of their encodings, as
    /// [`entry_size`] gives them, saturating.
    pub entries_size: u64,
}

impl TreePointer {
    /// The size of the pointer as an item: the length of its encoding.
    pub fn size(&self) -> usize {
        pointer_size(self)
    }
}

/// The size of an entry as an item: the length of its encoding.
pub fn entry_size(name: &Name, entry: &Entry) -> usize {
    TreeMap::entry_size(name, entry)
}

/// Builds the tree whose entries are `entries` with the constants `params`: gives every
/// object it is made of to `sink`, the root last, and returns its identifier.
///
/// The entries are not copied: a flat tree is written whole from them, and a builder of a
/// sharded one takes them by reference, and keeps the first name of each node only.
pub(crate) fn build_with(
    params: Params,
    entries: &BTreeMap<Name, Entry>,
    mut sink: impl FnMut(NewObject),
) -> TreeId {
    let size: usize = entries
        .iter()
        .map(|(name, entry)| entry_size(name, entry))
        .sum();
    let bytes = if size <= params.flat {
        shard::write_node(ObjectType::Tree, 0, entries.len(), size, |out| {
            for (name, entry) in entries {
                write_entry(out, name, entry);
            }
        })
    } else {
        // Past the flat limit: the builder cuts from the first entry, as it does once past it,
        // and gives the flat root if the rule makes one node of them.
        let mut builder = Builder::<TreeMap, _>::sharded(params, &mut sink);
        for (name, entry) in entries {
            // The entries of a map come in order, and a valid name gives an entry the rule
            // bounds.
            if let Err(error) = builder.push_ref(name, entry) {
                unreachable!("the builder refused an entry of a tree: {error}");
            }
        }
        match builder.finish_top() {
            Ok((Some(Top::Made(root)), _)) => root,
            Ok((Some(Top::Kept(never)), _)) => match never {},
            // Past the flat limit, the entries fill one node of level 0 at least.
            Ok((None, _)) => unreachable!("the builder made no root of a large tree"),
            // Only a map with more than 2^254 entries would need 256 levels.
            Err(error) => unreachable!("the builder refused a tree: {error}"),
        }
    };
    let hash = ObjectType::Tree.hash(&bytes);
    sink(NewObject {
        ty: ObjectType::Tree,
        hash,
        bytes,
    });
    TreeId::from_hash(hash)
}

/// Builds a tree from its entries, given in order, and gives the objects it makes to a sink.
///
/// Whatever the size of the directory, it holds at most two nodes per level in memory. Its
/// result is the layout of the [`shard`] rule: the same entries always give the
/// same objects and the same id.
///
/// ```
/// use urd_types::Hash;
/// use urd_types::changeset::FileKind;
/// use urd_types::id::ContentId;
/// use urd_types::path::Name;
/// use urd_types::tree::{Entry, TreeBuilder};
///
/// let mut objects = Vec::new();
/// let mut builder = TreeBuilder::new(|object| objects.push(object));
/// let file = Entry::File {
///     content: ContentId::from_hash(Hash::from_bytes([1; 32])),
///     size: 3,
///     kind: FileKind::Regular,
/// };
/// builder.push(Name::new("a.txt")?, file)?;
/// builder.push(Name::new("b.txt")?, file)?;
/// let id = builder.finish()?;
/// // A small directory is one object.
/// assert_eq!(objects.len(), 1);
/// assert_eq!(objects[0].hash, id.hash());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct TreeBuilder<S> {
    inner: Builder<TreeMap, S>,
}

impl<S: FnMut(NewObject)> TreeBuilder<S> {
    /// A builder of an empty directory, that gives the objects it makes to `sink`.
    pub fn new(sink: S) -> Self {
        Self::with_params(Params::of(MapKind::Tree), sink)
    }

    /// A builder that applies the rule with other constants (in tests).
    pub(crate) fn with_params(params: Params, sink: S) -> Self {
        Self {
            inner: Builder::new(params, sink),
        }
    }

    /// Adds the next entry. Shards finished on the way go to the sink.
    ///
    /// # Errors
    ///
    /// [`BuildError::OutOfOrder`] if `name` does not come after the previous name. The
    /// builder is then unchanged.
    pub fn push(&mut self, name: Name, entry: Entry) -> Result<(), BuildError> {
        self.inner.push(name, entry)
    }

    /// The totals of the entries added so far.
    pub fn rollup(&self) -> Rollup {
        self.inner.totals().rollup
    }

    /// The number of entries added so far.
    pub fn count(&self) -> u64 {
        self.inner.totals().count
    }

    /// Ends the build: gives the last objects to the sink, the root last, and returns the
    /// tree's id.
    ///
    /// # Errors
    ///
    /// [`BuildError::TooDeep`], for a map no memory can hold.
    pub fn finish(self) -> Result<TreeId, BuildError> {
        let (built, mut sink) = self.inner.finish()?;
        let bytes = match built {
            Built::Flat { entries, bytes } => {
                shard::write_node(ObjectType::Tree, 0, entries.len(), bytes.len(), |out| {
                    out.extend_from_slice(&bytes);
                })
            }
            Built::Sharded(root) => root,
        };
        let hash = ObjectType::Tree.hash(&bytes);
        sink(NewObject {
            ty: ObjectType::Tree,
            hash,
            bytes,
        });
        Ok(TreeId::from_hash(hash))
    }
}

/// The entries of the tree whose id is `root`, in order, read with `read`, which gives the
/// bytes of an object from its hash.
///
/// It reads one node at a time, and holds one per level. On the way, it checks each object
/// against its hash, each node alone, and each node against the pointer to it and its place
/// in the layout (see [`shard`]). Having read everything, it has checked the
/// whole layout. After an error, it gives nothing more.
pub fn entries<R: FnMut(Hash) -> Option<Vec<u8>>>(root: TreeId, read: R) -> TreeEntries<R> {
    TreeEntries {
        walk: Walk::new(Params::of(MapKind::Tree), root.hash(), read),
    }
}

/// The iterator of [`entries`] and [`entries_after`].
pub struct TreeEntries<R> {
    walk: Walk<TreeMap, R>,
}

impl<R: FnMut(Hash) -> Option<Vec<u8>>> Iterator for TreeEntries<R> {
    type Item = Result<(Name, Entry), ReadError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.walk.next()
    }
}

/// The entries of the tree whose id is `root`, in order, read from a store that may wait: as
/// [`entries`], one node at a time and checked on the way. An iterator can't wait, so the
/// walk is a type with an `async` [`next`](AsyncTreeEntries::next).
pub fn entries_async<F: Fetch>(root: TreeId, fetch: F) -> AsyncTreeEntries<F> {
    AsyncTreeEntries {
        walk: AsyncWalk::new(Params::of(MapKind::Tree), root.hash(), fetch),
    }
}

/// The entries of the tree whose id is `root` whose names come after `name`, in order, read
/// with `read`: what [`entries`] gives past `name`, which need not be in the tree.
///
/// It finds its place as [`lookup`] does, reading one node per level, the one that holds the
/// place, and none of the nodes before it; then it goes on as [`entries`] does, reading what
/// [`entries`] reads for the same entries. Each node it reads is checked as [`entries`]
/// checks it, against the pointer to it and its place in the layout. What is before the
/// place it does not read, so it can't see what is wrong there, as a lookup can't. After an
/// error, it gives nothing more.
///
/// This is how to list a directory a page at a time: each page starts after the last name of
/// the page before.
pub fn entries_after<R: FnMut(Hash) -> Option<Vec<u8>>>(
    root: TreeId,
    name: &Name,
    read: R,
) -> TreeEntries<R> {
    TreeEntries {
        walk: Walk::starting(
            Params::of(MapKind::Tree),
            root.hash(),
            Some(Start::After(name.clone())),
            read,
        ),
    }
}

/// The entries of the tree whose id is `root` whose names come after `name`, read from a
/// store that may wait: as [`entries_after`], the same entries, reading the same objects.
pub fn entries_after_async<F: Fetch>(root: TreeId, name: &Name, fetch: F) -> AsyncTreeEntries<F> {
    AsyncTreeEntries {
        walk: AsyncWalk::starting(
            Params::of(MapKind::Tree),
            root.hash(),
            Some(Start::After(name.clone())),
            fetch,
        ),
    }
}

/// The walk of [`entries_async`] and [`entries_after_async`].
pub struct AsyncTreeEntries<F> {
    walk: AsyncWalk<TreeMap, F>,
}

impl<F: Fetch> AsyncTreeEntries<F> {
    /// The next entry, or `None` at the end. After an error, `None`.
    ///
    /// # Errors
    ///
    /// [`FetchError::Fetch`] if the store fails, [`FetchError::Read`] if an object is
    /// missing or the objects are not a valid layout.
    pub async fn next(&mut self) -> Option<Result<(Name, Entry), FetchError<F::Error>>> {
        self.walk.next().await
    }
}

/// The entry `name` of the tree whose id is `root`, read with `read`: one object per level.
///
/// Each node on the way is checked as [`entries`] checks it. A lookup does not read the rest
/// of the tree, so it can't see what is wrong elsewhere.
///
/// # Errors
///
/// A [`ReadError`] if an object on the way is missing or wrong.
pub fn lookup<R: FnMut(Hash) -> Option<Vec<u8>>>(
    root: TreeId,
    name: &str,
    read: R,
) -> Result<Option<Entry>, ReadError> {
    shard::lookup::<TreeMap, R>(
        Params::of(MapKind::Tree),
        root.hash(),
        name.as_bytes(),
        read,
    )
}

/// The entry `name` of the tree whose id is `root`, read from a store that may wait: as
/// [`lookup`], one object per level.
///
/// # Errors
///
/// [`FetchError::Fetch`] if the store fails, [`FetchError::Read`] if an object on the way is
/// missing or wrong.
pub async fn lookup_async<F: Fetch>(
    root: TreeId,
    name: &str,
    fetch: F,
) -> Result<Option<Entry>, FetchError<F::Error>> {
    shard::lookup_async::<TreeMap, F>(
        Params::of(MapKind::Tree),
        root.hash(),
        name.as_bytes(),
        fetch,
    )
    .await
}

/// Checks that the tree whose id is `root` is laid out as the rule says: that building it
/// again from its entries gives the same root. This is the definition of a right layout, and
/// the check to run on a tree received from elsewhere.
///
/// # Errors
///
/// A [`ReadError`]: whatever reading the entries finds, or [`LayoutError::Rebuilt`].
pub fn check_layout<R: FnMut(Hash) -> Option<Vec<u8>>>(
    root: TreeId,
    read: R,
) -> Result<(), ReadError> {
    check_layout_with(Params::of(MapKind::Tree), root, read)
}

/// [`check_layout`] with a store that may wait.
///
/// # Errors
///
/// [`FetchError::Fetch`] if the store fails, else as [`check_layout`] in a
/// [`FetchError::Read`].
pub async fn check_layout_async<F: Fetch>(
    root: TreeId,
    fetch: F,
) -> Result<(), FetchError<F::Error>> {
    check_layout_async_with(Params::of(MapKind::Tree), root, fetch).await
}

/// [`check_layout`] with the constants `params`.
pub(crate) fn check_layout_with<R: FnMut(Hash) -> Option<Vec<u8>>>(
    params: Params,
    root: TreeId,
    read: R,
) -> Result<(), ReadError> {
    shard::now(check_layout_async_with(params, root, Ready(read))).map_err(shard::infallible)
}

/// [`check_layout_async`] with the constants `params`.
pub(crate) async fn check_layout_async_with<F: Fetch>(
    params: Params,
    root: TreeId,
    fetch: F,
) -> Result<(), FetchError<F::Error>> {
    let mut builder = TreeBuilder::with_params(params, |_| {});
    let mut walk = AsyncWalk::<TreeMap, F>::new(params, root.hash(), fetch);
    while let Some(entry) = walk.next().await {
        let (name, entry) = entry?;
        builder.push(name, entry).map_err(ReadError::Rebuild)?;
    }
    if builder.finish().map_err(ReadError::Rebuild)? == root {
        Ok(())
    } else {
        Err(ReadError::Layout {
            hash: root.hash(),
            error: LayoutError::Rebuilt,
        }
        .into())
    }
}

/// Applies `edits` to the tree whose id is `root`, read from a store that may wait, and
/// returns the id of the result: the id that [`Tree::build`] gives for the new entries,
/// whatever the old tree was and whatever edits led to it.
///
/// An edit `(name, Some(entry))` puts `entry` at `name`, new or in place of the entry there;
/// `(name, None)` removes `name`. Edits come sorted by name, each name once.
///
/// Every object of the new layout that the update makes goes to `sink`, the root last, and
/// no other. A node of the old layout that the new one keeps whole is not given again, and
/// is not read unless an edit falls in its range of names. See "Updating" in [`shard`] for
/// what an update reads and makes: for a sharded tree of depth `d`, about `d` objects of
/// each per edit. With no edits, it reads the root only, and returns `root`.
///
/// The old layout is checked on the way down as a reader checks it; what the update does
/// not read, it does not check.
///
/// # Errors
///
/// Before reading anything: [`UpdateError::OutOfOrder`] for edits out of order or a name
/// twice, [`UpdateError::Item`] for an entry the rule does not bound. Then
/// [`UpdateError::Fetch`] if the store fails, [`UpdateError::Read`] if an object read is
/// missing or wrong, [`UpdateError::Absent`] for a name to remove that the tree does not
/// have. Nothing reaches the sink when an update fails.
pub fn update<F: Fetch, S: FnMut(NewObject)>(
    root: TreeId,
    edits: impl IntoIterator<Item = (Name, Option<Entry>)>,
    fetch: F,
    sink: S,
) -> impl Future<Output = Result<TreeId, UpdateError<F::Error>>> {
    let edits = edits.into_iter().collect();
    update_with(Params::of(MapKind::Tree), root, edits, fetch, sink)
}

/// What differs between the directories `before` and `after`, read with `read`, which gives
/// the bytes of an object from its hash: one item per name whose entry differs, in the order
/// of names. `None` is the directory with no entry.
///
/// The items are exactly what comparing the two lists of entries gives. An entry that is a
/// directory on both sides, with two trees, is one item, [`Change::Changed`]: this does not
/// go into it ([`diff_files`] does).
///
/// It reads only the nodes of each layout that the other does not hold: nothing if the two
/// ids are equal, and for two versions of one directory about one node per level and side
/// for each difference (see "Comparing" in [`shard`]). It checks what it reads as
/// [`entries`] does; what it does not read, it does not check. After an error, it gives
/// nothing more.
///
/// The errors are [`DiffError::Read`], which says on which side an object is missing or
/// wrong.
pub fn diff<R: FnMut(Hash) -> Option<Vec<u8>>>(
    before: Option<TreeId>,
    after: Option<TreeId>,
    read: R,
) -> TreeDiff<R> {
    TreeDiff {
        diff: diff_async(before, after, Ready(read)),
    }
}

/// The iterator of [`diff`] and [`diff_after`].
pub struct TreeDiff<R> {
    diff: AsyncTreeDiff<Ready<R>>,
}

impl<R: FnMut(Hash) -> Option<Vec<u8>>> Iterator for TreeDiff<R> {
    type Item = Result<(Name, Change<Entry>), DiffError<Infallible>>;

    fn next(&mut self) -> Option<Self::Item> {
        shard::now(self.diff.next())
    }
}

/// What differs between the directories `before` and `after`, read from a store that may
/// wait: as [`diff`], the same items, reading the same objects. An iterator can't wait, so
/// the comparison is a type with an `async` [`next`](AsyncTreeDiff::next).
pub fn diff_async<F: Fetch>(
    before: Option<TreeId>,
    after: Option<TreeId>,
    fetch: F,
) -> AsyncTreeDiff<F> {
    diff_with(Params::of(MapKind::Tree), before, after, fetch)
}

/// [`diff_async`] with the constants `params`.
pub(crate) fn diff_with<F: Fetch>(
    params: Params,
    before: Option<TreeId>,
    after: Option<TreeId>,
    fetch: F,
) -> AsyncTreeDiff<F> {
    diff_starting(params, before, after, None, fetch)
}

/// What differs between the directories `before` and `after` after the name `name`, read
/// with `read`: the items of [`diff`] whose name comes after `name`, which need not be in
/// either directory. A comparison read in pages starts each page after the last name of the
/// page before.
///
/// Each side finds its place as a [`lookup`] does, reading one node per level, and none of
/// the nodes that hold only names before it; two nodes on the way that are the same on both
/// sides are passed over unread, as [`diff`] passes them over, and so is everything when the
/// two ids are equal. From there it reads what [`diff`] reads for the same items. The nodes
/// it reads are checked as [`diff`] checks them, with their place: a comparison that starts
/// in the middle can't see what is wrong before its place, as a lookup can't.
///
/// The errors are those of [`diff`].
pub fn diff_after<R: FnMut(Hash) -> Option<Vec<u8>>>(
    before: Option<TreeId>,
    after: Option<TreeId>,
    name: &Name,
    read: R,
) -> TreeDiff<R> {
    TreeDiff {
        diff: diff_after_async(before, after, name, Ready(read)),
    }
}

/// What differs between the directories `before` and `after` after the name `name`, read
/// from a store that may wait: as [`diff_after`], the same items, reading the same objects.
pub fn diff_after_async<F: Fetch>(
    before: Option<TreeId>,
    after: Option<TreeId>,
    name: &Name,
    fetch: F,
) -> AsyncTreeDiff<F> {
    let start = Some(Start::After(name.clone()));
    diff_starting(Params::of(MapKind::Tree), before, after, start, fetch)
}

/// [`diff_async`] with the constants `params`, from `start` if any.
pub(crate) fn diff_starting<F: Fetch>(
    params: Params,
    before: Option<TreeId>,
    after: Option<TreeId>,
    start: Option<Start<Name>>,
    fetch: F,
) -> AsyncTreeDiff<F> {
    AsyncTreeDiff {
        compare: Compare::starting(
            params,
            before.map(|id| id.hash()),
            after.map(|id| id.hash()),
            start,
        ),
        fetch,
    }
}

/// The comparison of [`diff_async`] and [`diff_after_async`].
pub struct AsyncTreeDiff<F> {
    compare: Compare<TreeMap>,
    fetch: F,
}

impl<F: Fetch> AsyncTreeDiff<F> {
    /// The next name whose entry differs, and what each side holds there; `None` at the end.
    /// After an error, `None`.
    ///
    /// # Errors
    ///
    /// [`DiffError::Fetch`] if the store fails, [`DiffError::Read`] if an object is missing
    /// or the objects are not a valid layout, with the side of that object.
    pub async fn next(&mut self) -> Option<Result<(Name, Change<Entry>), DiffError<F::Error>>> {
        self.compare.next(&mut self.fetch).await
    }
}

/// A file of a tree: what an entry that is a file holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct File {
    /// The file's contents.
    pub content: ContentId,
    /// The size of the contents in bytes.
    pub size: u64,
    /// What kind of file it is.
    pub kind: FileKind,
}

/// What a tree holds at a path that is not a directory: a file, or a conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Leaf {
    /// A file.
    File(File),
    /// A conflict: the sides of a merge disagree there (see [`Entry::Conflict`]).
    Conflict(ConflictId),
}

impl Leaf {
    /// The file it is, if it is one.
    pub const fn file(&self) -> Option<File> {
        match *self {
            Self::File(file) => Some(file),
            Self::Conflict(_) => None,
        }
    }

    /// The conflict it is, if it is one.
    pub const fn conflict(&self) -> Option<ConflictId> {
        match *self {
            Self::Conflict(conflict) => Some(conflict),
            Self::File(_) => None,
        }
    }
}

/// What differs between the trees `before` and `after`, to any depth, read with `read`: one
/// item per path whose file differs or is on one side only, in the order of paths. `None` is
/// the tree with no entry.
///
/// Seeing each tree as its set of files, from path to [`File`], the items are exactly the
/// paths whose file is not the same on both sides. Directories are never items. Where a file
/// on one side has the name of a directory on the other, the file comes first, then the
/// directory's files, as their paths sort.
///
/// It goes into a directory only where [`diff`] says its entry differs, and there reads what
/// [`diff`] reads, or the whole directory on the side that has it alone: two directory entries
/// with the same tree are the same, whatever their totals say. It holds one comparison of
/// directories per level of the path it is at, so its memory is in proportion to the depth of
/// the trees. After an error, it gives nothing more.
///
/// The errors are [`DiffError::Read`], with the side of the object missing or wrong, and
/// [`DiffError::Path`] for a file whose path would be longer than a path can be.
pub fn diff_files<R: FnMut(Hash) -> Option<Vec<u8>>>(
    before: Option<TreeId>,
    after: Option<TreeId>,
    read: R,
) -> FileDiff<R> {
    FileDiff {
        diff: diff_files_async(before, after, Ready(read)),
    }
}

/// The iterator of [`diff_files`] and [`diff_files_after`].
pub struct FileDiff<R> {
    diff: AsyncFileDiff<Ready<R>>,
}

impl<R> FileDiff<R> {
    /// Gives no more files of the directory that holds the last file given. See
    /// [`AsyncFileDiff::skip_directory`].
    pub fn skip_directory(&mut self) {
        self.diff.skip_directory();
    }
}

impl<R: FnMut(Hash) -> Option<Vec<u8>>> Iterator for FileDiff<R> {
    type Item = Result<(RepoPath, Change<File>), DiffError<Infallible>>;

    fn next(&mut self) -> Option<Self::Item> {
        shard::now(self.diff.next())
    }
}

/// What differs between the trees `before` and `after`, to any depth, read from a store that
/// may wait: as [`diff_files`], the same items, reading the same objects. An iterator can't
/// wait, so the comparison is a type with an `async` [`next`](AsyncFileDiff::next).
pub fn diff_files_async<F: Fetch>(
    before: Option<TreeId>,
    after: Option<TreeId>,
    fetch: F,
) -> AsyncFileDiff<F> {
    diff_files_with(Params::of(MapKind::Tree), before, after, fetch)
}

/// [`diff_files_async`] with the constants `params`.
pub(crate) fn diff_files_with<F: Fetch>(
    params: Params,
    before: Option<TreeId>,
    after: Option<TreeId>,
    fetch: F,
) -> AsyncFileDiff<F> {
    diff_files_starting(params, before, after, None, fetch)
}

/// What differs between the trees `before` and `after` after the path `path`, to any depth,
/// read with `read`: the items of [`diff_files`] whose path comes after `path` in the order of
/// paths, which need not be in either tree. After `d`, the files below a directory `d` are
/// still to come, since their paths come after it; after `d/x`, a file `d` is not given
/// again. A comparison read in pages starts each page after the last path of the page before.
///
/// In the two directories of each name of `path`, from the top down, it finds the place of
/// that name as [`diff_after`] does, reading at most one node per level of each, and goes on
/// into the two directories at that name only if they differ. From there it reads what
/// [`diff_files`] reads for the same items. The nodes it reads are checked as [`diff_files`]
/// checks them, with their place: a comparison that starts in the middle can't see what is
/// wrong before its place, as a lookup can't. [`FileDiff::skip_directory`] before any item
/// skips the rest of the trees.
///
/// The errors are those of [`diff_files`].
pub fn diff_files_after<R: FnMut(Hash) -> Option<Vec<u8>>>(
    before: Option<TreeId>,
    after: Option<TreeId>,
    path: &RepoPath,
    read: R,
) -> FileDiff<R> {
    FileDiff {
        diff: diff_files_after_async(before, after, path, Ready(read)),
    }
}

/// What differs between the trees `before` and `after` after the path `path`, to any depth,
/// read from a store that may wait: as [`diff_files_after`], the same items, reading the same
/// objects.
pub fn diff_files_after_async<F: Fetch>(
    before: Option<TreeId>,
    after: Option<TreeId>,
    path: &RepoPath,
    fetch: F,
) -> AsyncFileDiff<F> {
    diff_files_starting(Params::of(MapKind::Tree), before, after, Some(path), fetch)
}

/// [`diff_files_async`] with the constants `params`, after `start` if any.
pub(crate) fn diff_files_starting<F: Fetch>(
    params: Params,
    before: Option<TreeId>,
    after: Option<TreeId>,
    start: Option<&RepoPath>,
    fetch: F,
) -> AsyncFileDiff<F> {
    AsyncFileDiff {
        leaves: diff_leaves_starting(params, before, after, start, fetch),
    }
}

/// What differs between the trees `before` and `after`, to any depth, leaf by leaf, read
/// from a store that may wait: as [`diff_files_async`], with the conflicts too. One item
/// per path whose [`Leaf`] differs or is on one side only, in the order of paths: a file
/// replaced by a conflict, or a conflict by a file, is a leaf changed; a conflict added or
/// removed is a leaf added or removed. It reads the objects [`diff_files_async`] reads.
pub fn diff_leaves_async<F: Fetch>(
    before: Option<TreeId>,
    after: Option<TreeId>,
    fetch: F,
) -> AsyncLeafDiff<F> {
    diff_leaves_starting(Params::of(MapKind::Tree), before, after, None, fetch)
}

/// What differs between the trees `before` and `after` after the path `path`, leaf by
/// leaf: the items of [`diff_leaves_async`] whose path comes after `path`, as
/// [`diff_files_after_async`] finds them.
pub fn diff_leaves_after_async<F: Fetch>(
    before: Option<TreeId>,
    after: Option<TreeId>,
    path: &RepoPath,
    fetch: F,
) -> AsyncLeafDiff<F> {
    diff_leaves_starting(Params::of(MapKind::Tree), before, after, Some(path), fetch)
}

/// [`diff_leaves_async`] with the constants `params`, after `start` if any.
fn diff_leaves_starting<F: Fetch>(
    params: Params,
    before: Option<TreeId>,
    after: Option<TreeId>,
    start: Option<&RepoPath>,
    fetch: F,
) -> AsyncLeafDiff<F> {
    let place: Vec<Name> = start.map_or_else(Vec::new, |path| {
        path.components().map(component_name).collect()
    });
    let at = place.first().map(|name| (0, name));
    let top = Directory::new(params, Ok(None), before, after, at);
    AsyncLeafDiff {
        params,
        fetch,
        place,
        stack: vec![top],
        below: None,
        done: false,
    }
}

/// A component of a path as a name, which it always is.
fn component_name(component: &str) -> Name {
    match Name::new(component) {
        Ok(name) => name,
        Err(error) => unreachable!("a component of a path is not a name: {error}"),
    }
}

/// The comparison of [`diff_files_async`] and [`diff_files_after_async`]: that of the
/// leaves, with the conflicts left out.
pub struct AsyncFileDiff<F> {
    leaves: AsyncLeafDiff<F>,
}

/// The comparison of [`diff_leaves_async`] and [`diff_leaves_after_async`].
pub struct AsyncLeafDiff<F> {
    params: Params,
    fetch: F,
    /// The names of the path the comparison starts after, from the top; none if it starts at
    /// the first file.
    place: Vec<Name>,
    /// The directories on the path to the next file, from the top, each with the comparison
    /// of its two trees.
    stack: Vec<Directory>,
    /// A directory to go into next: the one at the name of the last file given.
    below: Option<Directory>,
    /// Set after the last item or the first error.
    done: bool,
}

/// A directory being compared.
struct Directory {
    /// Its path: `None` at the top, an error if no path can be that long.
    path: Result<Option<RepoPath>, PathError>,
    compare: Compare<TreeMap>,
    /// For a directory on the path of the place, until its comparison gives its first item:
    /// the position in the place of the name the comparison starts at.
    on_place: Option<usize>,
}

impl Directory {
    /// The comparison of the trees `before` and `after`, from the name `at` of the place if
    /// any, with its position in the place.
    fn new(
        params: Params,
        path: Result<Option<RepoPath>, PathError>,
        before: Option<TreeId>,
        after: Option<TreeId>,
        at: Option<(usize, &Name)>,
    ) -> Self {
        Self {
            path,
            compare: Compare::starting(
                params,
                before.map(|id| id.hash()),
                after.map(|id| id.hash()),
                at.map(|(_, name)| Start::At(name.clone())),
            ),
            on_place: at.map(|(depth, _)| depth),
        }
    }

    /// The path of the entry `name` of this directory.
    fn child(&self, name: Name) -> Result<RepoPath, PathError> {
        match &self.path {
            Ok(None) => Ok(RepoPath::from(name)),
            Ok(Some(path)) => path.join(&name),
            Err(error) => Err(*error),
        }
    }
}

/// What an entry holds: a leaf (a file or a conflict), or a directory's tree.
fn split(entry: Option<&Entry>) -> (Option<Leaf>, Option<TreeId>) {
    match entry {
        None => (None, None),
        Some(&Entry::Conflict { conflict }) => (Some(Leaf::Conflict(conflict)), None),
        Some(&Entry::File {
            content,
            size,
            kind,
        }) => (
            Some(Leaf::File(File {
                content,
                size,
                kind,
            })),
            None,
        ),
        Some(&Entry::Dir { tree, .. }) => (None, Some(tree)),
    }
}

/// A change of leaves as a change of files: a conflict holds no file, so a comparison file
/// by file passes it by. `None` if no side holds a file.
pub fn file_change(change: &Change<Leaf>) -> Option<Change<File>> {
    let (before, after) = match change {
        Change::Added(after) => (None, after.file()),
        Change::Removed(before) => (before.file(), None),
        Change::Changed { before, after } => (before.file(), after.file()),
    };
    match (before, after) {
        (Some(before), Some(after)) => Some(Change::Changed { before, after }),
        (Some(before), None) => Some(Change::Removed(before)),
        (None, Some(after)) => Some(Change::Added(after)),
        (None, None) => None,
    }
}

impl<F> AsyncFileDiff<F> {
    /// Gives no more files of the directory that holds the last file given: the next item is
    /// the first after that directory, in the order of paths. Called again, it skips the
    /// directory above, and so on; before any item, the whole tree, or all of it after the
    /// place of a comparison that starts after a path. What is skipped is not read.
    pub fn skip_directory(&mut self) {
        self.leaves.skip_directory();
    }
}

impl<F: Fetch> AsyncFileDiff<F> {
    /// The next path whose file differs, and what each side holds there; `None` at the end.
    /// After an error, `None`.
    ///
    /// # Errors
    ///
    /// [`DiffError::Fetch`] if the store fails, [`DiffError::Read`] if an object is missing
    /// or the objects are not a valid layout, with the side of that object, and
    /// [`DiffError::Path`] for a file whose path is longer than
    /// [`MAX_PATH_LEN`](crate::path::MAX_PATH_LEN).
    pub async fn next(&mut self) -> Option<Result<(RepoPath, Change<File>), DiffError<F::Error>>> {
        loop {
            match self.leaves.next().await? {
                Ok((path, change)) => {
                    if let Some(change) = file_change(&change) {
                        return Some(Ok((path, change)));
                    }
                }
                Err(error) => return Some(Err(error)),
            }
        }
    }
}

impl<F> AsyncLeafDiff<F> {
    /// Gives no more leaves of the directory that holds the last leaf given, as
    /// [`AsyncFileDiff::skip_directory`] gives no more files.
    pub fn skip_directory(&mut self) {
        self.below = None;
        self.stack.pop();
    }
}

impl<F: Fetch> AsyncLeafDiff<F> {
    /// The next path whose leaf differs, and what each side holds there; `None` at the end.
    /// After an error, `None`.
    ///
    /// # Errors
    ///
    /// Those of [`AsyncFileDiff::next`].
    pub async fn next(&mut self) -> Option<Result<(RepoPath, Change<Leaf>), DiffError<F::Error>>> {
        if self.done {
            return None;
        }
        let step = self.step().await;
        if !matches!(step, Ok(Some(_))) {
            self.done = true;
        }
        step.transpose()
    }

    async fn step(&mut self) -> Result<Option<(RepoPath, Change<Leaf>)>, DiffError<F::Error>> {
        loop {
            if let Some(directory) = self.below.take() {
                self.stack.push(directory);
            }
            let Some(directory) = self.stack.last_mut() else {
                return Ok(None);
            };
            let Some(item) = directory.compare.next(&mut self.fetch).await else {
                self.stack.pop();
                continue;
            };
            let (name, change) = item?;
            // A comparison on the path of the place starts at its name there: what it gives
            // first may be at that name, the rest is after it.
            let on_place = directory
                .on_place
                .take()
                .filter(|&depth| self.place.get(depth) == Some(&name));
            let path = directory.child(name);
            let (before_file, before_dir) = split(change.before());
            let (after_file, after_dir) = split(change.after());
            // The two entries differ, so two leaves differ.
            let file = match (before_file, after_file) {
                (Some(before), Some(after)) => Some(Change::Changed { before, after }),
                (Some(before), None) => Some(Change::Removed(before)),
                (None, Some(after)) => Some(Change::Added(after)),
                (None, None) => None,
            };
            // A directory on one side, or two trees: gone into after the file at its name,
            // whose path comes before every path below it. Two directories with one tree are
            // the same.
            let dirs = (before_dir != after_dir).then_some((before_dir, after_dir));
            // At a name of the place, a file is at the place or at a directory above it, not
            // after it, and is not given. The directory there is gone into from the next name
            // of the place, or whole below its last.
            if let Some(depth) = on_place {
                if let Some((before, after)) = dirs {
                    let at = self.place.get(depth + 1).map(|name| (depth + 1, name));
                    let below = Directory::new(self.params, path.map(Some), before, after, at);
                    self.stack.push(below);
                }
                continue;
            }
            let Some(file) = file else {
                if let Some((before, after)) = dirs {
                    let below = Directory::new(self.params, path.map(Some), before, after, None);
                    self.stack.push(below);
                }
                continue;
            };
            let path = path.map_err(DiffError::Path)?;
            if let Some((before, after)) = dirs {
                let below =
                    Directory::new(self.params, Ok(Some(path.clone())), before, after, None);
                self.below = Some(below);
            }
            return Ok(Some((path, file)));
        }
    }
}

/// [`update`] with the constants `params`.
pub(crate) async fn update_with<F: Fetch, S: FnMut(NewObject)>(
    params: Params,
    root: TreeId,
    edits: Vec<(Name, Option<Entry>)>,
    mut fetch: F,
    mut sink: S,
) -> Result<TreeId, UpdateError<F::Error>> {
    let updated = shard::update::<TreeMap, F>(params, root.hash(), edits, &mut fetch).await?;
    for object in updated.objects {
        sink(object);
    }
    Ok(TreeId::from_hash(updated.root))
}

/// Trees, as the code shared by sharded maps sees them.
pub(crate) enum TreeMap {}

/// What a pointer of a tree counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Totals {
    rollup: Rollup,
    count: u64,
}

impl Map for TreeMap {
    const ROOT_TYPE: ObjectType = ObjectType::Tree;
    const ROOT_WHAT: &'static str = "tree";
    const SHARD_TYPE: ObjectType = ObjectType::TreeShard;
    const SHARD_WHAT: &'static str = "tree shard";
    const FLAT_ROOT: bool = true;
    /// A conflict with a name of one byte: `[name, 5, id]`.
    const SMALLEST_ITEM: usize = 1 + 2 + 1 + 34;

    type Key = Name;
    type Value = Entry;
    type Totals = Totals;
    type Pointer = TreePointer;

    fn key_bytes(key: &Name) -> &[u8] {
        key.as_str().as_bytes()
    }

    fn write_entry(out: &mut Vec<u8>, key: &Name, value: &Entry) {
        write_entry(out, key, value);
    }

    fn entry_size(key: &Name, value: &Entry) -> usize {
        let name_and_id = cbor::text_len(key.as_str().len()) + schema::HASH_LEN;
        match *value {
            Entry::File { size, kind, .. } => {
                cbor::head_len(4)
                    + name_and_id
                    + cbor::unsigned_len(kind.code())
                    + cbor::unsigned_len(size)
            }
            Entry::Dir { rollup, .. } => {
                cbor::head_len(6) + name_and_id + cbor::unsigned_len(DIR) + rollup_len(rollup)
            }
            Entry::Conflict { .. } => {
                cbor::head_len(3) + name_and_id + cbor::unsigned_len(CONFLICT)
            }
        }
    }

    #[cfg(test)]
    fn entry_value(key: &Name, value: &Entry) -> Value {
        entry_value(key, value)
    }

    fn entry_totals(value: &Entry) -> Totals {
        Totals {
            rollup: Rollup::of(value),
            count: 1,
        }
    }

    fn add(a: Totals, b: Totals) -> Totals {
        Totals {
            rollup: a.rollup.add(b.rollup),
            count: a.count.saturating_add(b.count),
        }
    }

    fn count(totals: Totals) -> u64 {
        totals.count
    }

    fn pointer(first: Name, id: Hash, totals: Totals, size: u64) -> TreePointer {
        TreePointer {
            first,
            shard: TreeShardId::from_hash(id),
            rollup: totals.rollup,
            count: totals.count,
            entries_size: size,
        }
    }

    fn first(pointer: &TreePointer) -> &Name {
        &pointer.first
    }

    fn id(pointer: &TreePointer) -> Hash {
        pointer.shard.hash()
    }

    fn totals(pointer: &TreePointer) -> Totals {
        Totals {
            rollup: pointer.rollup,
            count: pointer.count,
        }
    }

    fn entries_size(pointer: &TreePointer) -> u64 {
        pointer.entries_size
    }

    fn write_pointer(out: &mut Vec<u8>, pointer: &TreePointer) {
        cbor::write_array(out, 8);
        cbor::write_text(out, pointer.first.as_str());
        cbor::write_unsigned(out, POINTER);
        schema::write_hash(out, &pointer.shard.hash());
        write_rollup(out, pointer.rollup);
        cbor::write_unsigned(out, pointer.count);
        cbor::write_unsigned(out, pointer.entries_size);
    }

    fn pointer_size(pointer: &TreePointer) -> usize {
        pointer_size(pointer)
    }

    #[cfg(test)]
    fn pointer_value(pointer: &TreePointer) -> Value {
        pointer_value(pointer)
    }

    fn read_item(reader: &mut Reader<'_>) -> Result<(Skim<Self>, Item<Self>), ObjectError> {
        let (key, name, parts) = read_parts(reader)?;
        let skim = skim(key, &parts);
        let name = std::str::from_utf8(name).map_err(|_| DecodeError::InvalidUtf8)?;
        let name = Name::checked(name.to_owned());
        let item = match parts {
            Parts::Entry(entry) => Item::Entry(name, entry),
            Parts::Pointer {
                id,
                totals,
                entries_size,
            } => Item::Pointer(TreePointer {
                first: name,
                shard: TreeShardId::from_hash(id),
                rollup: totals.rollup,
                count: totals.count,
                entries_size,
            }),
        };
        Ok((skim, item))
    }

    fn skim_item(reader: &mut Reader<'_>) -> Result<Skim<Self>, ObjectError> {
        let (key, _, parts) = read_parts(reader)?;
        Ok(skim(key, &parts))
    }
}

/// What an item of a tree whose key is at `key` says, read as `parts`.
fn skim(key: Range<usize>, parts: &Parts) -> Skim<TreeMap> {
    match *parts {
        Parts::Entry(entry) => Skim {
            key,
            totals: TreeMap::entry_totals(&entry),
            pointer: None,
        },
        Parts::Pointer {
            id,
            totals,
            entries_size,
        } => Skim {
            key,
            totals,
            pointer: Some((id, entries_size)),
        },
    }
}

/// The entry type of a directory; file kinds use their own codes, 0 to 2.
const DIR: u64 = 3;

/// The entry type of a pointer to a shard.
const POINTER: u64 = 4;

/// The entry type of a conflict.
const CONFLICT: u64 = 5;

/// Writes an entry: `[name, kind, content id, size]` for a file, `[name, 3, tree id, files,
/// dirs, bytes]` for a directory, `[name, 5, conflict id]` for a conflict.
fn write_entry(out: &mut Vec<u8>, name: &Name, entry: &Entry) {
    match *entry {
        Entry::File {
            content,
            size,
            kind,
        } => {
            cbor::write_array(out, 4);
            cbor::write_text(out, name.as_str());
            cbor::write_unsigned(out, kind.code());
            schema::write_hash(out, &content.hash());
            cbor::write_unsigned(out, size);
        }
        Entry::Dir { tree, rollup } => {
            cbor::write_array(out, 6);
            cbor::write_text(out, name.as_str());
            cbor::write_unsigned(out, DIR);
            schema::write_hash(out, &tree.hash());
            write_rollup(out, rollup);
        }
        Entry::Conflict { conflict } => {
            cbor::write_array(out, 3);
            cbor::write_text(out, name.as_str());
            cbor::write_unsigned(out, CONFLICT);
            schema::write_hash(out, &conflict.hash());
        }
    }
}

/// Writes the totals of a directory: `files, dirs, bytes`.
fn write_rollup(out: &mut Vec<u8>, rollup: Rollup) {
    cbor::write_unsigned(out, rollup.files);
    cbor::write_unsigned(out, rollup.dirs);
    cbor::write_unsigned(out, rollup.bytes);
}

/// The length of the totals of a directory, written.
fn rollup_len(rollup: Rollup) -> usize {
    cbor::unsigned_len(rollup.files)
        + cbor::unsigned_len(rollup.dirs)
        + cbor::unsigned_len(rollup.bytes)
}

/// The size of a pointer: `[first name, 4, shard id, files, dirs, bytes, count, size]`.
fn pointer_size(pointer: &TreePointer) -> usize {
    cbor::head_len(8)
        + cbor::text_len(pointer.first.as_str().len())
        + cbor::unsigned_len(POINTER)
        + schema::HASH_LEN
        + rollup_len(pointer.rollup)
        + cbor::unsigned_len(pointer.count)
        + cbor::unsigned_len(pointer.entries_size)
}

#[cfg(test)]
fn entry_value(name: &Name, entry: &Entry) -> Value {
    let name = Value::Text(name.as_str().to_owned());
    match *entry {
        Entry::File {
            content,
            size,
            kind,
        } => Value::Array(vec![
            name,
            Value::Unsigned(kind.code()),
            schema::hash_value(content.hash()),
            Value::Unsigned(size),
        ]),
        Entry::Dir { tree, rollup } => Value::Array(vec![
            name,
            Value::Unsigned(DIR),
            schema::hash_value(tree.hash()),
            Value::Unsigned(rollup.files),
            Value::Unsigned(rollup.dirs),
            Value::Unsigned(rollup.bytes),
        ]),
        Entry::Conflict { conflict } => Value::Array(vec![
            name,
            Value::Unsigned(CONFLICT),
            schema::hash_value(conflict.hash()),
        ]),
    }
}

#[cfg(test)]
fn pointer_value(pointer: &TreePointer) -> Value {
    Value::Array(vec![
        Value::Text(pointer.first.as_str().to_owned()),
        Value::Unsigned(POINTER),
        schema::hash_value(pointer.shard.hash()),
        Value::Unsigned(pointer.rollup.files),
        Value::Unsigned(pointer.rollup.dirs),
        Value::Unsigned(pointer.rollup.bytes),
        Value::Unsigned(pointer.count),
        Value::Unsigned(pointer.entries_size),
    ])
}

/// Reads an item of a tree straight from its bytes: an entry, or a pointer, as its type
/// says. Its shape is checked as its encoding writes it: the number of elements its type
/// has, each of its type.
/// An item of a tree as read, but for its name.
enum Parts {
    /// An entry.
    Entry(Entry),
    /// A pointer to a shard.
    Pointer {
        id: Hash,
        totals: Totals,
        entries_size: u64,
    },
}

/// Reads the next item of a tree, each element checked, its name included, and gives the
/// bytes of its name, and where they are in the input, with the rest of it.
fn read_parts<'a>(reader: &mut Reader<'a>) -> Result<(Range<usize>, &'a [u8], Parts), ObjectError> {
    const WHAT: &str = "tree entry";
    if let Some(parts) = read_written(reader) {
        return Ok(parts);
    }
    let len = schema::read_array(reader, WHAT)?;
    if len < 2 {
        return Err(ObjectError::Malformed(WHAT));
    }
    let name = schema::read_text_bytes(reader, "tree entry name")?;
    let end = reader.offset();
    path::check_name(name)?;
    let code = schema::read_unsigned(reader, "tree entry type")?;
    let (shape, what) = match code {
        POINTER => (8, "tree pointer"),
        DIR => (6, WHAT),
        CONFLICT => (3, WHAT),
        _ => (4, WHAT),
    };
    if len != shape {
        return Err(ObjectError::Malformed(what));
    }
    let parts = match code {
        POINTER => Parts::Pointer {
            id: schema::read_hash(reader, "tree pointer id")?,
            totals: Totals {
                rollup: read_rollup(reader)?,
                count: schema::read_unsigned(reader, "tree pointer count")?,
            },
            entries_size: schema::read_unsigned(reader, "tree pointer size")?,
        },
        DIR => Parts::Entry(Entry::Dir {
            tree: TreeId::from_hash(schema::read_hash(reader, "tree entry id")?),
            rollup: read_rollup(reader)?,
        }),
        CONFLICT => Parts::Entry(Entry::Conflict {
            conflict: ConflictId::from_hash(schema::read_hash(reader, "tree entry id")?),
        }),
        code => {
            let kind =
                FileKind::from_code(code).ok_or(ObjectError::Malformed("tree entry type"))?;
            Parts::Entry(Entry::File {
                content: ContentId::from_hash(schema::read_hash(reader, "tree entry id")?),
                size: schema::read_unsigned(reader, "file size")?,
                kind,
            })
        }
    };
    Ok((end - name.len()..end, name, parts))
}

/// Reads the next item as [`read_parts`] reads it when it has the shape a tree writes most:
/// a name of ASCII in a text of at most 255 bytes, a kind of one byte, every head in its
/// shortest form. Gives what [`read_parts`] gives for it; and `None`, having read nothing,
/// for anything else, which [`read_parts`] then reads, and accepts or refuses.
fn read_written<'a>(reader: &mut Reader<'a>) -> Option<(Range<usize>, &'a [u8], Parts)> {
    let input = reader.rest();
    let (&head, rest) = input.split_first()?;
    let shape = match head {
        0x83 => 3,
        0x84 => 4,
        0x86 => 6,
        0x88 => 8,
        _ => return None,
    };
    let (&head, rest) = rest.split_first()?;
    let (len, rest) = match head {
        0x61..=0x77 => (usize::from(head - 0x60), rest),
        0x78 => match rest.split_first()? {
            (&len, rest) if len >= 24 => (usize::from(len), rest),
            _ => return None,
        },
        _ => return None,
    };
    let start = reader.offset() + (input.len() - rest.len());
    let (name, rest) = rest.split_at_checked(len)?;
    // What `check_name` refuses besides a `/` or a NUL: an empty name, `.` and `..`. A text
    // of these heads is never longer than a name may be.
    const { assert!(path::MAX_NAME_LEN >= 255) };
    if !plain_ascii(name) || name == b"." || name == b".." || name.is_empty() {
        return None;
    }
    let (&code, rest) = rest.split_first()?;
    let expected = match u64::from(code) {
        POINTER => 8,
        DIR => 6,
        CONFLICT => 3,
        0..=2 => 4,
        _ => return None,
    };
    if shape != expected {
        return None;
    }
    let ([0x58, 0x20], rest) = rest.split_first_chunk::<2>()? else {
        return None;
    };
    let (id, rest) = rest.split_first_chunk::<32>()?;
    let id = Hash::from_bytes(*id);
    let mut rest = rest;
    let mut next = || {
        let (value, after) = written_unsigned(rest)?;
        rest = after;
        Some(value)
    };
    let parts = match u64::from(code) {
        POINTER => {
            let rollup = Rollup {
                files: next()?,
                dirs: next()?,
                bytes: next()?,
            };
            let count = next()?;
            Parts::Pointer {
                id,
                totals: Totals { rollup, count },
                entries_size: next()?,
            }
        }
        DIR => Parts::Entry(Entry::Dir {
            tree: TreeId::from_hash(id),
            rollup: Rollup {
                files: next()?,
                dirs: next()?,
                bytes: next()?,
            },
        }),
        CONFLICT => Parts::Entry(Entry::Conflict {
            conflict: ConflictId::from_hash(id),
        }),
        code => Parts::Entry(Entry::File {
            content: ContentId::from_hash(id),
            size: next()?,
            kind: FileKind::from_code(code)?,
        }),
    };
    reader.skip(input.len() - rest.len());
    Some((start..start + len, name, parts))
}

/// Whether `name` is ASCII and holds neither a `/` nor a NUL, read eight bytes at a time.
fn plain_ascii(name: &[u8]) -> bool {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    const SLASHES: u64 = 0x2f2f_2f2f_2f2f_2f2f;
    // Whether a byte of `word` is NUL, `/`, or not ASCII: a byte is zero exactly when
    // subtracting one from it borrows into its high bit, which was clear.
    let refused = |word: u64| {
        let nul = word.wrapping_sub(ONES) & !word;
        let slash = (word ^ SLASHES).wrapping_sub(ONES) & !(word ^ SLASHES);
        (nul | slash | word) & HIGH != 0
    };
    let (words, rest) = name.as_chunks::<8>();
    let mut last = [b'a'; 8];
    last[..rest.len()].copy_from_slice(rest);
    !words.iter().any(|word| refused(u64::from_le_bytes(*word)))
        && !refused(u64::from_le_bytes(last))
}

/// The unsigned integer at the start of `bytes`, if its head is in its shortest form, and the
/// bytes after it.
fn written_unsigned(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let (&head, rest) = bytes.split_first()?;
    match head {
        0..=23 => Some((u64::from(head), rest)),
        24 => match rest.split_first()? {
            (&value, rest) if value >= 24 => Some((u64::from(value), rest)),
            _ => None,
        },
        25 => {
            let (value, rest) = rest.split_first_chunk::<2>()?;
            let value = u16::from_be_bytes(*value);
            (value > 0xff).then_some((u64::from(value), rest))
        }
        26 => {
            let (value, rest) = rest.split_first_chunk::<4>()?;
            let value = u32::from_be_bytes(*value);
            (value > 0xffff).then_some((u64::from(value), rest))
        }
        27 => {
            let (value, rest) = rest.split_first_chunk::<8>()?;
            let value = u64::from_be_bytes(*value);
            (value > 0xffff_ffff).then_some((value, rest))
        }
        _ => None,
    }
}

/// Reads the totals of a directory: `files, dirs, bytes`.
fn read_rollup(reader: &mut Reader<'_>) -> Result<Rollup, ObjectError> {
    Ok(Rollup {
        files: schema::read_unsigned(reader, "rollup")?,
        dirs: schema::read_unsigned(reader, "rollup")?,
        bytes: schema::read_unsigned(reader, "rollup")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `found`, an item as read, says, to compare.
    fn shown(found: &(Range<usize>, &[u8], Parts)) -> String {
        let (key, name, parts) = found;
        let parts = match parts {
            Parts::Entry(entry) => format!("{entry:?}"),
            Parts::Pointer {
                id,
                totals,
                entries_size,
            } => format!("{id:?} {totals:?} {entries_size}"),
        };
        format!("{key:?} {} {parts}", String::from_utf8_lossy(name))
    }

    /// What the quick reader gives for the item at the start of `bytes`, which it reads
    /// whole, as the full reader does.
    fn quick(bytes: &[u8]) -> Option<String> {
        let mut reader = Reader::new(bytes);
        let found = read_written(&mut reader)?;
        assert_eq!(reader.remaining(), 0, "{bytes:02x?}");
        let mut full = Reader::new(bytes);
        let expected = read_parts(&mut full).unwrap();
        assert_eq!(full.remaining(), 0);
        assert_eq!(shown(&found), shown(&expected));
        Some(shown(&found))
    }

    #[test]
    fn the_quick_reader_reads_each_shape_a_tree_writes_as_the_full_reader_does() {
        let id = Hash::from_bytes([7; 32]);
        let names = [
            "a".to_owned(),
            "n".repeat(23),
            "n".repeat(24),
            "n".repeat(255),
        ];
        // Each size of head an unsigned integer has, at both ends.
        let values = [
            0,
            23,
            24,
            0xff,
            0x100,
            0xffff,
            0x1_0000,
            0xffff_ffff,
            0x1_0000_0000,
            u64::MAX,
        ];
        let mut read = 0;
        for name in &names {
            let name = Name::checked(name.clone());
            for value in values {
                let rollup = Rollup {
                    files: value,
                    dirs: 1,
                    bytes: value,
                };
                let mut items = Vec::new();
                for kind in [FileKind::Regular, FileKind::Executable, FileKind::Symlink] {
                    let entry = Entry::File {
                        content: ContentId::from_hash(id),
                        size: value,
                        kind,
                    };
                    items.push((Some(entry), None));
                }
                let dir = Entry::Dir {
                    tree: TreeId::from_hash(id),
                    rollup,
                };
                items.push((Some(dir), None));
                let conflict = Entry::Conflict {
                    conflict: ConflictId::from_hash(id),
                };
                items.push((Some(conflict), None));
                let pointer = TreePointer {
                    first: name.clone(),
                    shard: TreeShardId::from_hash(id),
                    rollup,
                    count: value,
                    entries_size: value,
                };
                items.push((None, Some(pointer)));
                for (entry, pointer) in items {
                    let mut bytes = Vec::new();
                    match (entry, pointer) {
                        (Some(entry), _) => write_entry(&mut bytes, &name, &entry),
                        (_, Some(pointer)) => TreeMap::write_pointer(&mut bytes, &pointer),
                        _ => unreachable!(),
                    }
                    let found = quick(&bytes);
                    assert!(found.is_some(), "{bytes:02x?}");
                    read += 1;
                }
            }
        }
        assert_eq!(read, names.len() * values.len() * 6);
    }

    #[test]
    fn the_quick_reader_leaves_to_the_full_reader_what_a_tree_does_not_write() {
        // A file of kind 0, `a`, whose size is written as `size`.
        let file = |name: &[u8], size: &[u8]| {
            let mut bytes = vec![0x84, 0x60 + u8::try_from(name.len()).unwrap()];
            bytes.extend_from_slice(name);
            bytes.extend_from_slice(&[0x00, 0x58, 0x20]);
            bytes.extend_from_slice(&[7; 32]);
            bytes.extend_from_slice(size);
            bytes
        };
        assert!(quick(&file(b"a", &[0x17])).is_some());
        // Names a tree refuses.
        for name in [&b"."[..], b"..", b"a/b", b"a\0", b"\xc3\xa9"] {
            let bytes = file(name, &[0x17]);
            assert!(read_written(&mut Reader::new(&bytes)).is_none(), "{name:?}");
        }
        // Heads longer than they need be.
        for size in [
            &[0x18, 0x17][..],
            &[0x19, 0x00, 0xff],
            &[0x1a, 0x00, 0x00, 0xff, 0xff],
            &[0x1b, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff],
        ] {
            let bytes = file(b"a", size);
            assert!(
                read_written(&mut Reader::new(&bytes)).is_none(),
                "{size:02x?}"
            );
        }
        let mut long_head = vec![0x84, 0x78, 0x01, b'a', 0x00, 0x58, 0x20];
        long_head.extend_from_slice(&[7; 32]);
        long_head.push(0x17);
        assert!(read_written(&mut Reader::new(&long_head)).is_none());
        // A file's kind in an item of a directory's shape, or of a conflict's.
        let mut wrong_shape = file(b"a", &[0x17]);
        wrong_shape[0] = 0x86;
        assert!(read_written(&mut Reader::new(&wrong_shape)).is_none());
        wrong_shape[0] = 0x83;
        assert!(read_written(&mut Reader::new(&wrong_shape)).is_none());
        // A conflict's kind in an item of a file's shape.
        let mut conflict_as_file = file(b"a", &[0x17]);
        conflict_as_file[3] = 0x05;
        assert!(read_written(&mut Reader::new(&conflict_as_file)).is_none());
    }

    #[test]
    fn a_plain_name_is_one_of_ascii_without_a_slash_or_a_nul() {
        // Each byte at each place of names of 0 to 24 bytes, the others plain.
        for len in 0..=24 {
            for at in 0..len {
                for byte in 0..=u8::MAX {
                    let mut name = vec![b'n'; len];
                    name[at] = byte;
                    let plain = byte.is_ascii() && byte != b'/' && byte != 0;
                    assert_eq!(plain_ascii(&name), plain, "{byte:#04x} at {at} of {len}");
                }
            }
            assert!(plain_ascii(&vec![b'n'; len]));
        }
    }
}
