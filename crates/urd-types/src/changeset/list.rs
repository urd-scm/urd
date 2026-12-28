//! The file changes of a changeset, inline or sharded: the nodes of a sharded list, building
//! one, reading one back, and the rules of changesets on a stream of changes. See the
//! [module documentation](super).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU8;
use std::ops::Range;

use super::patch::{PatchHasher, inline_patch_id, is_copy};
use super::{ChangesetError, FileChange, file_change_len, write_file_change};
#[cfg(test)]
use super::{file_change_value, path_value};
use crate::Hash;
#[cfg(test)]
use crate::cbor::Value;
use crate::cbor::{self, Reader};
use crate::id::{ChangesetId, FileChangeListId, FileChangeListKind, PatchId};
use crate::object::{Object, ObjectError, ObjectType};
use crate::path::{self, RepoPath};
use crate::schema;
use crate::shard::{
    self, AsyncWalk, BuildError, Builder, Built, Fetch, FetchError, Item, LayoutError, Map,
    MapKind, NewObject, Node, Params, ReadError, Ready, Skim, Start, Walk,
};

/// The file changes of a changeset: in it, or in a sharded list it names. See the
/// [module documentation](super).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileChanges {
    /// The whole list, in the changeset (field 6): the list of a changeset whose changes fit
    /// in [`LIMIT`](crate::shard::LIMIT) bytes. Empty when it changes no file.
    Inline(BTreeMap<RepoPath, FileChange>),
    /// A list too large for that, stored as [`FileChangeList`] nodes: the id of the top one
    /// (field 12).
    Sharded(FileChangeListId),
}

impl Default for FileChanges {
    /// No change.
    fn default() -> Self {
        Self::Inline(BTreeMap::new())
    }
}

impl From<BTreeMap<RepoPath, FileChange>> for FileChanges {
    /// The changes, inline. A list too large to be inline is refused by
    /// [`validate`](super::Changeset::validate): [`FileChanges::build`] decides.
    fn from(changes: BTreeMap<RepoPath, FileChange>) -> Self {
        Self::Inline(changes)
    }
}

impl FileChanges {
    /// Builds the file changes of a changeset whose parents are `parents`: inline if they
    /// fit, else as a sharded list whose nodes go to `sink`, the top one last. See
    /// [`FileChangesBuilder`].
    ///
    /// # Errors
    ///
    /// [`BuildError::Changeset`] if a change breaks a rule of changesets.
    pub fn build(
        parents: &[ChangesetId],
        changes: &BTreeMap<RepoPath, FileChange>,
        sink: impl FnMut(NewObject),
    ) -> Result<BuiltFileChanges, BuildError> {
        let mut builder = FileChangesBuilder::new(parents, sink);
        for (path, change) in changes {
            builder.push(path.clone(), change.clone())?;
        }
        builder.finish()
    }

    /// The patch id of the changes of a changeset whose parents are `parents`: what the
    /// changeset does, wherever it sits in history. A sharded list is read whole with
    /// `read`, which gives the bytes of an object from its hash; an inline list reads
    /// nothing.
    ///
    /// Each change is written `[path, change]` as a list held in a changeset writes it, but
    /// for the changeset of a copy's source, written as the unsigned place of that parent
    /// among `parents` (0 for the first). So a changeset rebased onto other parents, each
    /// copy from the parent at the same place, keeps its patch id; any change to a file
    /// gives another. The patch id is the hash, in [`Domain::Patch`](crate::Domain::Patch),
    /// of:
    ///
    /// - for an inline list, the list so written: its head, then its changes. Without a
    ///   copy, it is the list as the changeset holds it;
    /// - for a sharded list, the byte `0x11`, the tag of its nodes, then its changes so
    ///   written, one after the other: the bytes are hashed as the list is read or built,
    ///   and their number is known only at their end. No list starts with that byte, so no
    ///   sharded list has the patch id of an inline one; and whether a list is inline
    ///   depends only on its changes, which a rebase keeps the sizes of.
    ///
    /// A copy whose source is no parent, which only a changeset that breaks its rules has,
    /// is written with its source's id, as the list holds it.
    ///
    /// # Errors
    ///
    /// A [`ReadError`] if a node of a sharded list is missing or wrong (see
    /// [`file_changes`]).
    pub fn patch_id<R: FnMut(Hash) -> Option<Vec<u8>>>(
        &self,
        parents: &[ChangesetId],
        read: R,
    ) -> Result<PatchId, ReadError> {
        shard::now(self.patch_id_async(parents, Ready(read))).map_err(shard::infallible)
    }

    /// The patch id of the changes of a changeset whose parents are `parents`, read from a
    /// store that may wait if the list is sharded: what [`patch_id`](Self::patch_id) gives.
    /// An inline list fetches nothing.
    ///
    /// # Errors
    ///
    /// [`FetchError::Fetch`] if the store fails, [`FetchError::Read`] if a node is missing
    /// or wrong.
    pub async fn patch_id_async<F: Fetch>(
        &self,
        parents: &[ChangesetId],
        fetch: F,
    ) -> Result<PatchId, FetchError<F::Error>> {
        match self {
            Self::Inline(changes) => Ok(inline_patch_id(parents, changes)),
            Self::Sharded(top) => {
                let mut walk = file_changes_async(*top, fetch);
                let mut hasher = PatchHasher::sharded(parents);
                while let Some(change) = walk.next().await {
                    let (path, change) = change?;
                    hasher.push(&path, &change);
                }
                Ok(hasher.finish())
            }
        }
    }

    /// All the changes, read with `read` if the list is sharded (see [`file_changes`]).
    ///
    /// # Errors
    ///
    /// A [`ReadError`] if an object is missing, or the objects are not a valid layout.
    pub fn read<R: FnMut(Hash) -> Option<Vec<u8>>>(
        &self,
        read: R,
    ) -> Result<BTreeMap<RepoPath, FileChange>, ReadError> {
        shard::now(self.read_async(Ready(read))).map_err(shard::infallible)
    }

    /// All the changes, read from a store that may wait if the list is sharded (see
    /// [`file_changes_async`]). An inline list fetches nothing.
    ///
    /// # Errors
    ///
    /// [`FetchError::Fetch`] if the store fails, [`FetchError::Read`] if an object is
    /// missing or the objects are not a valid layout.
    pub async fn read_async<F: Fetch>(
        &self,
        fetch: F,
    ) -> Result<BTreeMap<RepoPath, FileChange>, FetchError<F::Error>> {
        match self {
            Self::Inline(changes) => Ok(changes.clone()),
            Self::Sharded(top) => {
                let mut walk = file_changes_async(*top, fetch);
                let mut changes = BTreeMap::new();
                while let Some(change) = walk.next().await {
                    let (path, change) = change?;
                    changes.insert(path, change);
                }
                Ok(changes)
            }
        }
    }
}

/// The patch id of an inline list of `count` changes, held in a changeset of no copy, which
/// take `size` bytes and which `items` writes: the hash of the list.
fn list_patch_id(count: usize, size: usize, items: impl FnOnce(&mut Vec<u8>)) -> PatchId {
    let count = count as u64;
    let mut list = Vec::with_capacity(cbor::head_len(count) + size);
    cbor::write_array(&mut list, count);
    items(&mut list);
    PatchId::of(&list)
}

/// A node of a sharded list of file changes (tag `0x11`), the top one or one below it. Each
/// is the list of the changes below it. See the [module documentation](super).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileChangeList {
    /// A node of level 0: changes, at least one, sorted by path.
    Changes(BTreeMap<RepoPath, FileChange>),
    /// A node above level 0: pointers to the nodes of the level below, at least one.
    Pointers {
        /// The level of the node.
        level: NonZeroU8,
        /// The pointers, sorted by first path.
        pointers: Vec<FileChangePointer>,
    },
}

impl FileChangeList {
    /// The level of the node.
    pub fn level(&self) -> u8 {
        match self {
            Self::Changes(_) => 0,
            Self::Pointers { level, .. } => level.get(),
        }
    }

    /// Decodes and checks with the constants `params`.
    pub(crate) fn decode_with(bytes: &[u8], params: Params) -> Result<Self, ObjectError> {
        Ok(match FileChangeMap::decode_shard(bytes, params)?.node {
            // The changes come sorted, each path once: the map is built from them in order.
            Node::Entries(changes) => Self::Changes(changes.into_iter().collect()),
            Node::Pointers(level, pointers) => Self::Pointers { level, pointers },
        })
    }
}

impl Object for FileChangeList {
    const TYPE: ObjectType = ObjectType::FileChangeList;
    type Kind = FileChangeListKind;

    fn to_bytes(&self) -> Vec<u8> {
        match self {
            Self::Changes(changes) => {
                shard::entries_node::<FileChangeMap>(Self::TYPE, changes.iter())
            }
            Self::Pointers { level, pointers } => {
                shard::pointers_node::<FileChangeMap>(Self::TYPE, level.get(), pointers)
            }
        }
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, ObjectError> {
        Self::decode_with(bytes, Params::of(MapKind::FileChanges))
    }
}

/// A pointer to a node of the level below, in a node above level 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChangePointer {
    /// The first path in the node.
    pub first: RepoPath,
    /// The node.
    pub node: FileChangeListId,
    /// The number of changes below.
    pub count: u64,
    /// The sum of the sizes of the changes below: the lengths of their encodings, as
    /// [`file_change_size`] gives them, saturating.
    pub entries_size: u64,
}

impl FileChangePointer {
    /// The size of the pointer as an item: the length of its encoding.
    pub fn size(&self) -> usize {
        cbor::head_len(4)
            + cbor::text_len(self.first.as_str().len())
            + schema::HASH_LEN
            + cbor::unsigned_len(self.count)
            + cbor::unsigned_len(self.entries_size)
    }
}

/// The size of a file change as an item: the length of the encoding of `[path, change]`.
pub fn file_change_size(path: &RepoPath, change: &FileChange) -> usize {
    file_change_len(path, change)
}

/// The rules of changesets on their file changes, checked on a stream of changes in order:
/// a copy's source is a parent, and no changed path is inside another changed path unless
/// the outer one is deleted.
///
/// It keeps only the parents and the previous path, so it checks a list of any length.
///
/// ```
/// use urd_types::changeset::{ChangesetError, FileChange, FileChangeRules};
/// use urd_types::path::RepoPath;
///
/// let mut rules = FileChangeRules::new(&[]);
/// // A deleted path may contain changes: a file replaced by a directory.
/// rules.check(&RepoPath::new("a")?, &FileChange::Delete)?;
/// rules.check(&RepoPath::new("a/b")?, &FileChange::Delete)?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChangeRules {
    parents: BTreeSet<ChangesetId>,
    /// The previous path, and whether it was deleted.
    previous: Option<(RepoPath, bool)>,
}

impl FileChangeRules {
    /// The rules for a changeset whose parents are `parents`, before its first change.
    pub fn new(parents: &[ChangesetId]) -> Self {
        Self {
            parents: parents.iter().copied().collect(),
            previous: None,
        }
    }

    /// Checks the next change. Changes must come in order of paths, each path once: the
    /// rules assume it, and don't check it.
    ///
    /// # Errors
    ///
    /// [`ChangesetError::CopyFromNotParent`] or [`ChangesetError::PathConflict`]. The
    /// change is then not taken as the previous one.
    pub fn check(&mut self, path: &RepoPath, change: &FileChange) -> Result<(), ChangesetError> {
        if let FileChange::Change {
            copy_from: Some((_, source)),
            ..
        } = change
            && !self.parents.contains(source)
        {
            return Err(ChangesetError::CopyFromNotParent { path: path.clone() });
        }
        let previous = self
            .previous
            .as_ref()
            .map(|(outer, deleted)| (outer, *deleted));
        check_nesting(previous, path)?;
        self.previous = Some((path.clone(), *change == FileChange::Delete));
        Ok(())
    }
}

/// The nesting rule between a path and the one before it, which is deleted or not.
///
/// Paths sort component by component, so the paths inside a path come right after it: if it
/// contains any, it contains the next one.
pub(crate) fn check_nesting(
    previous: Option<(&RepoPath, bool)>,
    path: &RepoPath,
) -> Result<(), ChangesetError> {
    match previous {
        Some((outer, false)) if outer.is_ancestor_of(path) => Err(ChangesetError::PathConflict {
            path: outer.clone(),
            descendant: path.clone(),
        }),
        _ => Ok(()),
    }
}

/// What a changeset holds for its file changes, as built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltFileChanges {
    /// The changes, inline or sharded.
    pub file_changes: FileChanges,
    /// Their patch id (see [`FileChanges::patch_id`]).
    pub patch_id: PatchId,
}

/// Builds the file changes of a changeset from its changes, given in order of paths, and
/// gives the nodes it makes to a sink.
///
/// It runs the rules of changesets on the changes as they come ([`FileChangeRules`]), and
/// holds at most two nodes per level in memory. If the changes fit in
/// [`LIMIT`](crate::shard::LIMIT) bytes, they stay inline and nothing goes to the sink;
/// else the result is the layout of the [`shard`] rule.
pub struct FileChangesBuilder<S> {
    inner: Builder<FileChangeMap, S>,
    rules: FileChangeRules,
    /// The patch id of the list if it is sharded, as the changes come.
    patch: PatchHasher,
    /// Whether a change so far is a copy.
    copies: bool,
}

impl<S: FnMut(NewObject)> FileChangesBuilder<S> {
    /// A builder of the changes of a changeset whose parents are `parents`, that gives the
    /// nodes it makes to `sink`.
    pub fn new(parents: &[ChangesetId], sink: S) -> Self {
        Self::with_params(Params::of(MapKind::FileChanges), parents, sink)
    }

    /// A builder that applies the rule with other constants (in tests).
    pub(crate) fn with_params(params: Params, parents: &[ChangesetId], sink: S) -> Self {
        Self {
            inner: Builder::new(params, sink),
            rules: FileChangeRules::new(parents),
            patch: PatchHasher::sharded(parents),
            copies: false,
        }
    }

    /// Adds the next change. Nodes finished on the way go to the sink.
    ///
    /// # Errors
    ///
    /// [`BuildError::OutOfOrder`] if `path` does not come after the previous path, and
    /// [`BuildError::Changeset`] if the change breaks a rule of changesets. The builder is
    /// then unchanged.
    pub fn push(&mut self, path: RepoPath, change: FileChange) -> Result<(), BuildError> {
        self.inner.check_order(&path)?;
        self.rules
            .check(&path, &change)
            .map_err(BuildError::Changeset)?;
        let copy = is_copy(&change);
        self.patch.write(&path, &change);
        self.inner.push(path, change)?;
        self.patch.take();
        self.copies |= copy;
        Ok(())
    }

    /// The number of changes added so far.
    pub fn count(&self) -> u64 {
        self.inner.totals()
    }

    /// Ends the build: gives the last nodes to the sink, the top one last, and returns what
    /// the changeset holds.
    ///
    /// # Errors
    ///
    /// [`BuildError::TooDeep`], for a list no memory can hold.
    pub fn finish(self) -> Result<BuiltFileChanges, BuildError> {
        let (built, mut sink) = self.inner.finish()?;
        Ok(match built {
            Built::Flat { entries, bytes } => {
                let entries: BTreeMap<RepoPath, FileChange> = entries.into_iter().collect();
                let patch_id = if self.copies {
                    inline_patch_id(self.patch.parents(), &entries)
                } else {
                    // The changes were written as they came, and a patch id writes a change
                    // that is no copy so too: their list is the bytes of an inline list.
                    list_patch_id(entries.len(), bytes.len(), |out| {
                        out.extend_from_slice(&bytes);
                    })
                };
                BuiltFileChanges {
                    patch_id,
                    file_changes: FileChanges::Inline(entries),
                }
            }
            Built::Sharded(bytes) => {
                let patch_id = self.patch.finish();
                let hash = ObjectType::FileChangeList.hash(&bytes);
                sink(NewObject {
                    ty: ObjectType::FileChangeList,
                    hash,
                    bytes,
                });
                BuiltFileChanges {
                    file_changes: FileChanges::Sharded(FileChangeListId::from_hash(hash)),
                    patch_id,
                }
            }
        })
    }
}

/// The changes of the sharded list whose top node is `top`, in order, read with `read`,
/// which gives the bytes of an object from its hash.
///
/// It reads one node at a time, and holds one per level. On the way, it checks each object
/// against its hash, each node alone, and each node against the pointer to it and its place
/// in the layout (see [`shard`]). Having read everything, it has checked the whole layout,
/// but not the rules of changesets across nodes, which need the parents: see
/// [`check_file_changes`]. After an error, it gives nothing more.
pub fn file_changes<R: FnMut(Hash) -> Option<Vec<u8>>>(
    top: FileChangeListId,
    read: R,
) -> FileChangeEntries<R> {
    FileChangeEntries {
        walk: Walk::new(Params::of(MapKind::FileChanges), top.hash(), read),
    }
}

/// The changes of the sharded list whose top node is `top` whose paths come after `path`, in
/// the order of paths, read with `read`: what [`file_changes`] gives past `path`, which need
/// not be in the list.
///
/// It finds its place as [`lookup_file_change`] does, reading one node per level, the one
/// that holds the place, and none of the nodes before it; then it goes on as
/// [`file_changes`] does, reading what [`file_changes`] reads for the same changes. Each node
/// it reads is checked as [`file_changes`] checks it, against the pointer to it and its place
/// in the layout. What is before the place it does not read, so it can't see what is wrong
/// there, as a lookup can't. After an error, it gives nothing more.
///
/// This is how to list the changes of a changeset a page at a time: each page starts after
/// the last path of the page before.
pub fn file_changes_after<R: FnMut(Hash) -> Option<Vec<u8>>>(
    top: FileChangeListId,
    path: &RepoPath,
    read: R,
) -> FileChangeEntries<R> {
    FileChangeEntries {
        walk: Walk::starting(
            Params::of(MapKind::FileChanges),
            top.hash(),
            Some(Start::After(path.clone())),
            read,
        ),
    }
}

/// The iterator of [`file_changes`] and [`file_changes_after`].
pub struct FileChangeEntries<R> {
    walk: Walk<FileChangeMap, R>,
}

impl<R: FnMut(Hash) -> Option<Vec<u8>>> Iterator for FileChangeEntries<R> {
    type Item = Result<(RepoPath, FileChange), ReadError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.walk.next()
    }
}

/// The changes of the sharded list whose top node is `top`, in order, read from a store that
/// may wait: as [`file_changes`], one node at a time and checked on the way. An iterator
/// can't wait, so the walk is a type with an `async` [`next`](AsyncFileChangeEntries::next).
pub fn file_changes_async<F: Fetch>(top: FileChangeListId, fetch: F) -> AsyncFileChangeEntries<F> {
    AsyncFileChangeEntries {
        walk: AsyncWalk::new(Params::of(MapKind::FileChanges), top.hash(), fetch),
    }
}

/// The changes of the sharded list whose top node is `top` whose paths come after `path`,
/// read from a store that may wait: as [`file_changes_after`], the same changes, reading the
/// same objects.
pub fn file_changes_after_async<F: Fetch>(
    top: FileChangeListId,
    path: &RepoPath,
    fetch: F,
) -> AsyncFileChangeEntries<F> {
    AsyncFileChangeEntries {
        walk: AsyncWalk::starting(
            Params::of(MapKind::FileChanges),
            top.hash(),
            Some(Start::After(path.clone())),
            fetch,
        ),
    }
}

/// The walk of [`file_changes_async`] and [`file_changes_after_async`].
pub struct AsyncFileChangeEntries<F> {
    walk: AsyncWalk<FileChangeMap, F>,
}

impl<F: Fetch> AsyncFileChangeEntries<F> {
    /// The next change, or `None` at the end. After an error, `None`.
    ///
    /// # Errors
    ///
    /// [`FetchError::Fetch`] if the store fails, [`FetchError::Read`] if an object is
    /// missing or the objects are not a valid layout.
    pub async fn next(&mut self) -> Option<Result<(RepoPath, FileChange), FetchError<F::Error>>> {
        self.walk.next().await
    }
}

/// The change at `path` in the sharded list whose top node is `top`, read with `read`: one
/// object per level.
///
/// Each node on the way is checked as [`file_changes`] checks it. A lookup does not read the
/// rest of the list, so it can't see what is wrong elsewhere.
///
/// # Errors
///
/// A [`ReadError`] if an object on the way is missing or wrong.
pub fn lookup_file_change<R: FnMut(Hash) -> Option<Vec<u8>>>(
    top: FileChangeListId,
    path: &RepoPath,
    read: R,
) -> Result<Option<FileChange>, ReadError> {
    shard::lookup::<FileChangeMap, R>(
        Params::of(MapKind::FileChanges),
        top.hash(),
        path.as_str().as_bytes(),
        read,
    )
}

/// The change at `path` in the sharded list whose top node is `top`, read from a store that
/// may wait: as [`lookup_file_change`], one object per level.
///
/// # Errors
///
/// [`FetchError::Fetch`] if the store fails, [`FetchError::Read`] if an object on the way is
/// missing or wrong.
pub async fn lookup_file_change_async<F: Fetch>(
    top: FileChangeListId,
    path: &RepoPath,
    fetch: F,
) -> Result<Option<FileChange>, FetchError<F::Error>> {
    shard::lookup_async::<FileChangeMap, F>(
        Params::of(MapKind::FileChanges),
        top.hash(),
        path.as_str().as_bytes(),
        fetch,
    )
    .await
}

/// Checks the sharded list whose top node is `top`, as the file changes of a changeset whose
/// parents are `parents`: that its changes obey the rules of changesets, and that building
/// it again from them gives the same top node. This is the definition of a right layout, and
/// the check to run on a list received from elsewhere.
///
/// # Errors
///
/// A [`ReadError`]: whatever reading the changes finds; [`ReadError::Rebuild`] with
/// [`BuildError::Changeset`] for a broken rule; or [`LayoutError::Rebuilt`].
pub fn check_file_changes<R: FnMut(Hash) -> Option<Vec<u8>>>(
    parents: &[ChangesetId],
    top: FileChangeListId,
    read: R,
) -> Result<(), ReadError> {
    check_file_changes_with(Params::of(MapKind::FileChanges), parents, top, read)
}

/// [`check_file_changes`] with a store that may wait.
///
/// # Errors
///
/// [`FetchError::Fetch`] if the store fails, else as [`check_file_changes`] in a
/// [`FetchError::Read`].
pub async fn check_file_changes_async<F: Fetch>(
    parents: &[ChangesetId],
    top: FileChangeListId,
    fetch: F,
) -> Result<(), FetchError<F::Error>> {
    check_file_changes_async_with(Params::of(MapKind::FileChanges), parents, top, fetch).await
}

/// [`check_file_changes`] with the constants `params`.
pub(crate) fn check_file_changes_with<R: FnMut(Hash) -> Option<Vec<u8>>>(
    params: Params,
    parents: &[ChangesetId],
    top: FileChangeListId,
    read: R,
) -> Result<(), ReadError> {
    shard::now(check_file_changes_async_with(
        params,
        parents,
        top,
        Ready(read),
    ))
    .map_err(shard::infallible)
}

/// [`check_file_changes_async`] with the constants `params`.
async fn check_file_changes_async_with<F: Fetch>(
    params: Params,
    parents: &[ChangesetId],
    top: FileChangeListId,
    fetch: F,
) -> Result<(), FetchError<F::Error>> {
    let mut builder = FileChangesBuilder::with_params(params, parents, |_| {});
    let mut walk = AsyncWalk::<FileChangeMap, F>::new(params, top.hash(), fetch);
    while let Some(change) = walk.next().await {
        let (path, change) = change?;
        builder.push(path, change).map_err(ReadError::Rebuild)?;
    }
    let built = builder.finish().map_err(ReadError::Rebuild)?;
    if built.file_changes == FileChanges::Sharded(top) {
        Ok(())
    } else {
        Err(ReadError::Layout {
            hash: top.hash(),
            error: LayoutError::Rebuilt,
        }
        .into())
    }
}

/// Lists of file changes, as the code shared by sharded maps sees them.
pub(crate) enum FileChangeMap {}

impl Map for FileChangeMap {
    const ROOT_TYPE: ObjectType = ObjectType::FileChangeList;
    const ROOT_WHAT: &'static str = "file change list";
    const SHARD_TYPE: ObjectType = ObjectType::FileChangeList;
    const SHARD_WHAT: &'static str = "file change list";
    const FLAT_ROOT: bool = false;
    /// The deletion of a path of one byte: `[path, {}]`.
    const SMALLEST_ITEM: usize = 1 + 2 + 1;

    type Key = RepoPath;
    type Value = FileChange;
    /// The number of changes.
    type Totals = u64;
    type Pointer = FileChangePointer;

    fn key_bytes(key: &RepoPath) -> &[u8] {
        key.as_str().as_bytes()
    }

    /// Paths sort component by component, not as their texts.
    fn compare_key_bytes(a: &[u8], b: &[u8]) -> Ordering {
        path::compare_paths(a, b)
    }

    fn write_entry(out: &mut Vec<u8>, key: &RepoPath, value: &FileChange) {
        write_file_change(out, key, value);
    }

    fn entry_size(key: &RepoPath, value: &FileChange) -> usize {
        file_change_len(key, value)
    }

    #[cfg(test)]
    fn entry_value(key: &RepoPath, value: &FileChange) -> Value {
        file_change_value(key, value)
    }

    fn entry_totals(_: &FileChange) -> u64 {
        1
    }

    fn add(a: u64, b: u64) -> u64 {
        a.saturating_add(b)
    }

    fn count(totals: u64) -> u64 {
        totals
    }

    fn pointer(first: RepoPath, id: Hash, count: u64, size: u64) -> FileChangePointer {
        FileChangePointer {
            first,
            node: FileChangeListId::from_hash(id),
            count,
            entries_size: size,
        }
    }

    fn first(pointer: &FileChangePointer) -> &RepoPath {
        &pointer.first
    }

    fn id(pointer: &FileChangePointer) -> Hash {
        pointer.node.hash()
    }

    fn totals(pointer: &FileChangePointer) -> u64 {
        pointer.count
    }

    fn entries_size(pointer: &FileChangePointer) -> u64 {
        pointer.entries_size
    }

    fn write_pointer(out: &mut Vec<u8>, pointer: &FileChangePointer) {
        cbor::write_array(out, 4);
        cbor::write_text(out, pointer.first.as_str());
        schema::write_hash(out, &pointer.node.hash());
        cbor::write_unsigned(out, pointer.count);
        cbor::write_unsigned(out, pointer.entries_size);
    }

    fn pointer_size(pointer: &FileChangePointer) -> usize {
        pointer.size()
    }

    #[cfg(test)]
    fn pointer_value(pointer: &FileChangePointer) -> Value {
        pointer_value(pointer)
    }

    fn read_item(reader: &mut Reader<'_>) -> Result<(Skim<Self>, Item<Self>), ObjectError> {
        let (key, path, parts) = read_parts(reader)?;
        let skim = skim(key, &parts);
        let path = RepoPath::checked(path.to_owned());
        let item = match parts {
            Parts::Entry(change) => Item::Entry(path, change),
            Parts::Pointer {
                id,
                count,
                entries_size,
            } => Item::Pointer(FileChangePointer {
                first: path,
                node: FileChangeListId::from_hash(id),
                count,
                entries_size,
            }),
        };
        Ok((skim, item))
    }

    fn skim_item(reader: &mut Reader<'_>) -> Result<Skim<Self>, ObjectError> {
        let (key, _, parts) = read_parts(reader)?;
        Ok(skim(key, &parts))
    }

    /// No changed path holds the next one, unless it is deleted.
    fn check_entries<'a>(changes: impl Iterator<Item = &'a [u8]>) -> Result<(), ObjectError> {
        let mut previous = None;
        for bytes in changes {
            // A change is `[path, change]`, and a deletion the empty map.
            let mut reader = Reader::new(bytes);
            schema::read_array(&mut reader, "file change entry")?;
            let path = schema::read_text(&mut reader, "file change path")?;
            let deleted = schema::read_map(&mut reader, "file change")? == 0;
            if let Some((outer, false)) = previous
                && path::is_ancestor(outer, path)
            {
                return Err(ChangesetError::PathConflict {
                    path: RepoPath::checked(outer.to_owned()),
                    descendant: RepoPath::checked(path.to_owned()),
                }
                .into());
            }
            previous = Some((path, deleted));
        }
        Ok(())
    }
}

/// What an item of a list of file changes whose key is at `key` says, read as `parts`.
fn skim(key: Range<usize>, parts: &Parts) -> Skim<FileChangeMap> {
    match *parts {
        Parts::Entry(_) => Skim {
            key,
            totals: 1,
            pointer: None,
        },
        Parts::Pointer {
            id,
            count,
            entries_size,
        } => Skim {
            key,
            totals: count,
            pointer: Some((id, entries_size)),
        },
    }
}

/// An item of a list of file changes as read, but for its path.
enum Parts {
    /// A change.
    Entry(FileChange),
    /// A pointer to a node of the level below.
    Pointer {
        id: Hash,
        count: u64,
        entries_size: u64,
    },
}

/// Reads the next item of a list of file changes, each element checked, its path included,
/// and gives its path as it is in the input, and where, with the rest of it.
fn read_parts<'a>(reader: &mut Reader<'a>) -> Result<(Range<usize>, &'a str, Parts), ObjectError> {
    // A change is `[path, change]`, a pointer `[first path, node id, count, size]`.
    const WHAT: &str = "file change entry";
    let (shape, what) = match schema::read_array(reader, WHAT)? {
        2 => (2, "file change path"),
        4 => (4, "file change pointer path"),
        _ => return Err(ObjectError::Malformed(WHAT)),
    };
    let path = schema::read_text(reader, what)?;
    let end = reader.offset();
    path::check_path(path.as_bytes())?;
    let parts = if shape == 2 {
        Parts::Entry(FileChange::read(reader)?)
    } else {
        Parts::Pointer {
            id: schema::read_hash(reader, "file change pointer id")?,
            count: schema::read_unsigned(reader, "file change pointer count")?,
            entries_size: schema::read_unsigned(reader, "file change pointer size")?,
        }
    };
    Ok((end - path.len()..end, path, parts))
}

#[cfg(test)]
fn pointer_value(pointer: &FileChangePointer) -> Value {
    Value::Array(vec![
        path_value(&pointer.first),
        schema::hash_value(pointer.node.hash()),
        Value::Unsigned(pointer.count),
        Value::Unsigned(pointer.entries_size),
    ])
}
