//! Git's tree of a changeset: its id, computed from Urd's tree, the git blob id of each
//! content, and what the changeset keeps outside Urd's tree; kept per directory, so that a
//! changeset reads what differs from its first parent, not the whole tree. See the [crate
//! documentation](crate#gits-tree-of-a-changeset).

use std::borrow::Cow;
use std::fmt;
use std::ops::Bound;

use urd_git::oid::{Kind, Oid, oid};
use urd_git::tree::{EntryKind, compare};
use urd_store::{
    MAX_RECORDS_READ, Namespace, ObjectBackend, ObjectBackendExt, StoreError, StoreFetch,
};
use urd_types::Hash;
use urd_types::cbor::{self, Value};
use urd_types::changeset::{Changeset, FileKind};
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::object::ObjectType;
use urd_types::path::{Name, RepoPath};
use urd_types::tree::{self, Entry};

use crate::git_cache::GitIdCache;
use crate::join::join_all;
use crate::kept::{
    Kept, KeptDamage, KeptKey, KeptProblem, MODES_KEY, OUTSIDE_KEY, Outside, PathKey, encode,
    is_outside_path, mode_kind,
};
use crate::tree::fetch_error;
use crate::{
    ContentError, ContentInfo, DeriveError, Derived, DerivedWith, RootTree, What, derive,
    heal_info_in, info_key, info_key_in,
};

/// What the key of the record of git's id of a directory starts with: the 32 bytes of the
/// directory's [`TreeId`] follow.
pub const GIT_TREE_PREFIX: &[u8] = b"tree/git/1/";

/// The most bytes of what is kept outside Urd's tree that a value holds itself: more is
/// stored apart, as a content, and the value holds its id.
pub const MAX_HELD: usize = 1024;

/// The key of the record of git's id of the directory `tree`: [`GIT_TREE_PREFIX`], then the
/// 32 bytes of its id.
pub fn git_tree_key(tree: TreeId) -> Vec<u8> {
    [GIT_TREE_PREFIX, tree.hash().as_bytes()].concat()
}

/// Git's tree of a changeset, as a derived value: its id, or why it has none, and what the
/// changeset keeps outside Urd's tree. See the [crate
/// documentation](crate#gits-tree-of-a-changeset).
///
/// Its mapping is named `git-tree`, version 1.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GitTree {
    /// Git's id of the changeset's tree, or why it has none.
    pub id: Result<Oid, NoGitTree>,
    /// What the changeset keeps outside Urd's tree.
    pub kept: KeptValue,
}

/// What a changeset keeps outside Urd's tree, as its [`GitTree`] holds it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum KeptValue {
    /// Nothing is kept; or, when the id says that what is kept is damaged, it is not known.
    Nothing,
    /// What is kept, held in the value: at most [`MAX_HELD`] bytes.
    Held(Kept),
    /// What is kept, stored apart as the content of this id, whose bytes are those of
    /// [`Kept::to_bytes`]: more than [`MAX_HELD`] bytes.
    Stored(ContentId),
}

/// Why a changeset's tree has no git id.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum NoGitTree {
    /// The file at `path` has contents that have no git blob id: SHA-1's detection of
    /// collision attacks refuses their bytes, as git does.
    NoBlobId {
        /// The path of the file.
        path: RepoPath,
        /// Its contents.
        content: ContentId,
    },
    /// The tree git would write for the directory at `path` (empty for the root) is
    /// refused by SHA-1's detection of collision attacks.
    Collision {
        /// The bytes of the directory's path; empty for the root.
        path: Vec<u8>,
    },
    /// An entry kept outside Urd's tree, at `outside`, where Urd's tree has an entry at
    /// `path`: at the same path, below it, or a file above it.
    Clash {
        /// The bytes of the path of the entry kept outside.
        outside: Vec<u8>,
        /// The path of the entry of Urd's tree.
        path: RepoPath,
    },
    /// The tree holds a conflict at `path`: the sides of a merge disagree there, which no
    /// git tree can hold. Only the tree of a changeset of a workspace holds one.
    Conflict {
        /// The path of the conflict.
        path: RepoPath,
    },
    /// What changeset `changeset` keeps outside Urd's tree is not known: a key of its
    /// `extra` does not decode, or does not apply to what its first parent keeps. Every
    /// descendant on its line of first parents says the same.
    Damaged {
        /// The changeset whose key is damaged.
        changeset: ChangesetId,
        /// Which key, and what is wrong with it.
        damage: KeptDamage,
    },
}

impl Derived for GitTree {
    const NAME: &'static str = "git-tree";
    const VERSION: u32 = 1;

    /// What the first parent keeps, with the changeset's keys applied; then git's tree of
    /// the changeset's tree with it.
    async fn derive<B: ObjectBackend>(
        store: &B,
        id: ChangesetId,
        changeset: &Changeset,
        parents: &[Self],
    ) -> Result<Self, DeriveError> {
        Self::compute(store, id, changeset, parents, None).await
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut fields = Vec::new();
        match &self.id {
            Ok(id) => fields.push((0, Value::Bytes(id.as_bytes().to_vec()))),
            Err(why) => fields.push((1, why.to_value())),
        }
        match &self.kept {
            KeptValue::Nothing => {}
            KeptValue::Held(kept) => fields.push((2, kept.to_value())),
            KeptValue::Stored(content) => {
                fields.push((3, Value::Bytes(content.hash().as_bytes().to_vec())));
            }
        }
        encode(&Value::Map(fields))
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let Ok(Value::Map(fields)) = cbor::decode(bytes) else {
            return None;
        };
        let mut fields = fields.into_iter();
        let id = match fields.next()? {
            (0, Value::Bytes(id)) => Ok(Oid::from_sha1(id.try_into().ok()?)),
            (1, why) => Err(NoGitTree::from_value(why)?),
            _ => return None,
        };
        let kept = match fields.next() {
            None => KeptValue::Nothing,
            Some((2, value)) => {
                let kept = Kept::from_value(value)?;
                // Written only when something is kept, in at most `MAX_HELD` bytes.
                if kept.is_empty() || kept.to_bytes().len() > MAX_HELD {
                    return None;
                }
                KeptValue::Held(kept)
            }
            Some((3, Value::Bytes(content))) => {
                KeptValue::Stored(ContentId::from_hash(hash(&content)?))
            }
            Some(_) => return None,
        };
        if fields.next().is_some()
            || (matches!(id, Err(NoGitTree::Damaged { .. })) && kept != KeptValue::Nothing)
        {
            return None;
        }
        Some(Self { id, kept })
    }
}

/// Git's tree with a cache of git's ids: the facts it holds are not read, and what is read
/// or written is learned. The same value as without.
impl DerivedWith<GitIdCache> for GitTree {
    async fn derive_with<B: ObjectBackend>(
        store: &B,
        id: ChangesetId,
        changeset: &Changeset,
        parents: &[Self],
        cache: &GitIdCache,
    ) -> Result<Self, DeriveError> {
        Self::compute(store, id, changeset, parents, Some(cache)).await
    }
}

impl GitTree {
    /// The value of [`Derived::derive`], with `cache` if one is given.
    async fn compute<B: ObjectBackend>(
        store: &B,
        id: ChangesetId,
        changeset: &Changeset,
        parents: &[Self],
        cache: Option<&GitIdCache>,
    ) -> Result<Self, DeriveError> {
        let before = match parents.first() {
            None => KeptValue::Nothing,
            // What the first parent keeps is not known: nor is what this one keeps.
            Some(Self {
                id: Err(damaged @ NoGitTree::Damaged { .. }),
                ..
            }) => {
                return Ok(Self {
                    id: Err(damaged.clone()),
                    kept: KeptValue::Nothing,
                });
            }
            Some(parent) => parent.kept.clone(),
        };
        let changes =
            changeset.extra.contains_key(OUTSIDE_KEY) || changeset.extra.contains_key(MODES_KEY);
        let (kept, value) = if changes {
            match load(store, &before).await?.after(changeset) {
                Ok(after) => {
                    let value = keep(store, &after).await?;
                    (after, value)
                }
                Err(damage) => {
                    return Ok(Self {
                        id: Err(NoGitTree::Damaged {
                            changeset: id,
                            damage,
                        }),
                        kept: KeptValue::Nothing,
                    });
                }
            }
        } else {
            (load(store, &before).await?, before)
        };
        let RootTree(root) = derive::<RootTree, B>(store, id).await?;
        let tree = git_id(store, root, &kept, cache).await?;
        Ok(Self {
            id: tree,
            kept: value,
        })
    }
}

/// The hash whose 32 bytes are `bytes`.
fn hash(bytes: &[u8]) -> Option<Hash> {
    Some(Hash::from_bytes(<[u8; Hash::LEN]>::try_from(bytes).ok()?))
}

impl NoGitTree {
    /// The map that says why, in a value: see the [crate
    /// documentation](crate#the-value).
    fn to_value(&self) -> Value {
        let id = |hash: Hash| Value::Bytes(hash.as_bytes().to_vec());
        match self {
            Self::NoBlobId { path, content } => Value::Map(vec![
                (0, Value::Unsigned(0)),
                (1, Value::Text(path.as_str().to_owned())),
                (2, id(content.hash())),
            ]),
            Self::Clash { outside, path } => Value::Map(vec![
                (0, Value::Unsigned(1)),
                (1, Value::Bytes(outside.clone())),
                (2, Value::Text(path.as_str().to_owned())),
            ]),
            Self::Damaged { changeset, damage } => {
                let key = match damage.key {
                    KeptKey::Outside => 0,
                    KeptKey::Modes => 1,
                };
                let (problem, index) = match damage.problem {
                    KeptProblem::Layout => (0, None),
                    KeptProblem::Item(index) => (1, Some(index)),
                    KeptProblem::Order(index) => (2, Some(index)),
                    KeptProblem::NotKept(index) => (3, Some(index)),
                    KeptProblem::Nested(index) => (4, Some(index)),
                };
                let mut fields = vec![
                    (0, Value::Unsigned(2)),
                    (1, id(changeset.hash())),
                    (2, Value::Unsigned(key)),
                    (3, Value::Unsigned(problem)),
                ];
                fields.extend(index.map(|index| (4, Value::Unsigned(index))));
                Value::Map(fields)
            }
            Self::Collision { path } => Value::Map(vec![
                (0, Value::Unsigned(3)),
                (1, Value::Bytes(path.clone())),
            ]),
            Self::Conflict { path } => Value::Map(vec![
                (0, Value::Unsigned(4)),
                (1, Value::Text(path.as_str().to_owned())),
            ]),
        }
    }

    /// Why, from the map [`to_value`](Self::to_value) gives; `None` for another value.
    fn from_value(value: Value) -> Option<Self> {
        let Value::Map(fields) = value else {
            return None;
        };
        Some(match fields.as_slice() {
            [
                (0, Value::Unsigned(0)),
                (1, Value::Text(path)),
                (2, Value::Bytes(content)),
            ] => Self::NoBlobId {
                path: RepoPath::new(path.as_str()).ok()?,
                content: ContentId::from_hash(hash(content)?),
            },
            [
                (0, Value::Unsigned(1)),
                (1, Value::Bytes(outside)),
                (2, Value::Text(path)),
            ] if is_outside_path(outside) => Self::Clash {
                outside: outside.clone(),
                path: RepoPath::new(path.as_str()).ok()?,
            },
            [
                (0, Value::Unsigned(2)),
                (1, Value::Bytes(changeset)),
                (2, Value::Unsigned(key)),
                (3, Value::Unsigned(problem)),
                index @ ..,
            ] => {
                let key = match key {
                    0 => KeptKey::Outside,
                    1 => KeptKey::Modes,
                    _ => return None,
                };
                let problem = match (problem, index) {
                    (0, []) => KeptProblem::Layout,
                    (1, [(4, Value::Unsigned(index))]) => KeptProblem::Item(*index),
                    (2, [(4, Value::Unsigned(index))]) => KeptProblem::Order(*index),
                    (3, [(4, Value::Unsigned(index))]) => KeptProblem::NotKept(*index),
                    (4, [(4, Value::Unsigned(index))]) => KeptProblem::Nested(*index),
                    _ => return None,
                };
                Self::Damaged {
                    changeset: ChangesetId::from_hash(hash(changeset)?),
                    damage: KeptDamage { key, problem },
                }
            }
            [(0, Value::Unsigned(3)), (1, Value::Bytes(path))]
                if path.is_empty() || is_outside_path(path) =>
            {
                Self::Collision { path: path.clone() }
            }
            [(0, Value::Unsigned(4)), (1, Value::Text(path))] => Self::Conflict {
                path: RepoPath::new(path.as_str()).ok()?,
            },
            _ => return None,
        })
    }
}

/// What a value says is kept, read.
async fn load<B: ObjectBackend>(store: &B, value: &KeptValue) -> Result<Kept, DeriveError> {
    match value {
        KeptValue::Nothing => Ok(Kept::default()),
        KeptValue::Held(kept) => Ok(kept.clone()),
        KeptValue::Stored(content) => {
            let id = content.hash();
            match store.get_content(*content).await {
                Ok(Some(bytes)) => Kept::from_bytes(&bytes)
                    .ok_or_else(|| DeriveError::damaged(What::Content, id, NotKept)),
                Ok(None) => Err(DeriveError::Missing {
                    what: What::Content,
                    id,
                }),
                Err(error) => Err(store_error(What::Content, id, error)),
            }
        }
    }
}

/// What is kept, as a value holds it: stored apart past [`MAX_HELD`] bytes, durably, before
/// the value names it.
async fn keep<B: ObjectBackend>(store: &B, kept: &Kept) -> Result<KeptValue, DeriveError> {
    if kept.is_empty() {
        return Ok(KeptValue::Nothing);
    }
    let bytes = kept.to_bytes();
    if bytes.len() <= MAX_HELD {
        return Ok(KeptValue::Held(kept.clone()));
    }
    let hash = ObjectType::Content.hash(&bytes);
    store
        .put(ObjectType::Content, hash, bytes)
        .await
        .map_err(DeriveError::Store)?;
    Ok(KeptValue::Stored(ContentId::from_hash(hash)))
}

/// The error of a read of the store of `what`, `id`: the store's failure, or damage.
fn store_error(what: What, id: Hash, error: StoreError) -> DeriveError {
    match error {
        StoreError::Failed(_) => DeriveError::Store(error),
        error => DeriveError::damaged(what, id, error),
    }
}

/// The error of a read of the info of `content`: the store's failure, or damage.
fn content_error(content: ContentId, error: ContentError) -> DeriveError {
    match error {
        ContentError::Store(error) => DeriveError::Store(error),
        error => DeriveError::damaged(What::Content, content.hash(), error),
    }
}

/// An entry of git's tree being made: its mode, its name, its id, and whether git's order
/// sees a directory in it.
struct GitEntry<'k> {
    mode: Cow<'k, [u8]>,
    name: Vec<u8>,
    id: Oid,
    dir: bool,
}

/// What a directory of git's tree holds, as it is taken in the order of names.
enum Item {
    /// A file of Urd's tree, and the git blob id its contents' info gives, once read (none
    /// when the info has none).
    File {
        name: Name,
        content: ContentId,
        kind: FileKind,
        git: Option<Oid>,
    },
    /// A directory of Urd's tree: `plain` when nothing kept is below it, and then the git
    /// id its record holds, once read, if it has one.
    Dir {
        name: Name,
        tree: TreeId,
        plain: bool,
        recorded: Option<Oid>,
    },
    /// An entry kept outside Urd's tree.
    Leaf { name: Vec<u8>, outside: Outside },
    /// A directory of git's tree that holds only entries kept outside.
    Only { name: Vec<u8> },
}

/// What is kept below a directory, under one name of it.
enum Below<'k> {
    /// The entry kept at that name.
    Leaf(&'k Outside),
    /// A directory that holds entries kept: the path of the first.
    Dir(&'k [u8]),
}

/// A directory of git's tree being made.
struct Frame<'k> {
    /// The bytes of its path; empty for the root.
    path: Vec<u8>,
    /// Its path in Urd's tree, for a directory of Urd's tree below the root.
    urd: Option<RepoPath>,
    /// The tree it is recorded by, for a plain directory.
    record: Option<TreeId>,
    /// What it holds, not taken yet: the next last.
    items: Vec<Item>,
    /// Its entries made so far.
    entries: Vec<GitEntry<'k>>,
}

/// Git's id of the tree `root` of Urd with what `kept` keeps outside it, or why it has none;
/// with the record of each plain directory computed on the way written, all at the same
/// time once the walk ends, so that a store that groups its writes makes one group of them.
/// `cache`, if given, holds facts the walk need not read, and learns each record written.
async fn git_id<B: ObjectBackend>(
    store: &B,
    root: TreeId,
    kept: &Kept,
    cache: Option<&GitIdCache>,
) -> Result<Result<Oid, NoGitTree>, DeriveError> {
    let mut computed = Vec::new();
    let found = walk(store, root, kept, &mut computed, cache).await?;
    let written = join_all(computed.iter().map(|&(tree, id)| record(store, tree, id))).await;
    let mut first_error = None;
    let mut recorded = Vec::with_capacity(computed.len());
    for (&fact, written) in computed.iter().zip(written) {
        match written {
            Ok(()) => recorded.push(fact),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    // Learned once written: a fact the cache holds is in the store.
    if let Some(cache) = cache {
        cache.learn(&[], &recorded);
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(found),
    }
}

/// Git's id of the tree `root` of Urd with what `kept` keeps outside it, or why it has none;
/// each plain directory computed, with its id, goes to `computed`.
///
/// A walk of the tree, depth first in the order of names, with a stack of its own: a plain
/// directory is taken from its record when it has one; any other is read, and computed.
async fn walk<B: ObjectBackend>(
    store: &B,
    root: TreeId,
    kept: &Kept,
    computed: &mut Vec<(TreeId, Oid)>,
    cache: Option<&GitIdCache>,
) -> Result<Result<Oid, NoGitTree>, DeriveError> {
    let plain = kept.is_empty();
    if plain && let Some(id) = known(store, root, cache).await? {
        return Ok(Ok(id));
    }
    // The directory being made, and those above it, the root first.
    let mut top = match frame(store, kept, Vec::new(), None, Some(root), plain, cache).await? {
        Ok(frame) => frame,
        Err(why) => return Ok(Err(why)),
    };
    let mut stack: Vec<Frame<'_>> = Vec::new();
    loop {
        match top.items.pop() {
            Some(Item::File {
                name,
                content,
                kind,
                git,
            }) => {
                let Some(id) = git else {
                    let path = urd_path(top.urd.as_ref(), &name, top.record.unwrap_or(root))?;
                    return Ok(Err(NoGitTree::NoBlobId { path, content }));
                };
                let kind = match kind {
                    FileKind::Regular => EntryKind::File,
                    FileKind::Executable => EntryKind::Executable,
                    FileKind::Symlink => EntryKind::Symlink,
                };
                let name = name.into_string().into_bytes();
                let mode = mode(kept, &top.path, &name, kind);
                top.entries.push(GitEntry {
                    mode,
                    name,
                    id,
                    dir: false,
                });
            }
            Some(Item::Dir {
                name,
                tree,
                plain,
                recorded,
            }) => {
                if let Some(id) = recorded {
                    let name = name.into_string().into_bytes();
                    let mode = mode(kept, &top.path, &name, EntryKind::Directory);
                    top.entries.push(GitEntry {
                        mode,
                        name,
                        id,
                        dir: true,
                    });
                    continue;
                }
                let path = child(&top.path, name.as_str().as_bytes());
                let urd = urd_path(top.urd.as_ref(), &name, tree)?;
                match frame(store, kept, path, Some(urd), Some(tree), plain, cache).await? {
                    Ok(frame) => stack.push(std::mem::replace(&mut top, frame)),
                    Err(why) => return Ok(Err(why)),
                }
            }
            Some(Item::Leaf { name, outside }) => {
                let dir = mode_kind(outside.mode.as_bytes()) == Some(EntryKind::Directory);
                top.entries.push(GitEntry {
                    mode: Cow::Owned(outside.mode.into_bytes()),
                    name,
                    id: outside.id,
                    dir,
                });
            }
            Some(Item::Only { name }) => {
                let path = child(&top.path, &name);
                match frame(store, kept, path, None, None, false, cache).await? {
                    Ok(frame) => stack.push(std::mem::replace(&mut top, frame)),
                    Err(why) => return Ok(Err(why)),
                }
            }
            None => {
                let Ok(id) = oid(Kind::Tree, &write(std::mem::take(&mut top.entries))) else {
                    return Ok(Err(NoGitTree::Collision { path: top.path }));
                };
                if let Some(tree) = top.record {
                    computed.push((tree, id));
                }
                let Some(parent) = stack.pop() else {
                    return Ok(Ok(id));
                };
                let done = std::mem::replace(&mut top, parent);
                let name = done.path[parent_len(&top.path)..].to_vec();
                let mode = mode(kept, &top.path, &name, EntryKind::Directory);
                top.entries.push(GitEntry {
                    mode,
                    name,
                    id,
                    dir: true,
                });
            }
        }
    }
}

/// Where the name of a child of the directory at `path` starts in the child's path.
fn parent_len(path: &[u8]) -> usize {
    if path.is_empty() { 0 } else { path.len() + 1 }
}

/// The bytes of the path of `name` in the directory at `dir`.
fn child(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if dir.is_empty() {
        return name.to_vec();
    }
    let mut path = Vec::with_capacity(dir.len() + 1 + name.len());
    path.extend_from_slice(dir);
    path.push(b'/');
    path.extend_from_slice(name);
    path
}

/// The path in Urd's tree of `name`, in the directory at `dir` (the root if `None`), whose
/// tree is `tree`, for a message.
fn urd_path(dir: Option<&RepoPath>, name: &Name, tree: TreeId) -> Result<RepoPath, DeriveError> {
    match dir {
        None => Ok(RepoPath::from(name.clone())),
        // A path of a tree derived from changesets is a path: a longer one is in a tree
        // that is not.
        Some(dir) => dir
            .join(name)
            .map_err(|error| DeriveError::damaged(What::Tree, tree.hash(), error)),
    }
}

/// The path of the entry `name` of the directory of Urd's tree at `dir` (`None` for the
/// root), whose tree is `tree`.
fn entry_path(
    dir: Option<&RepoPath>,
    tree: Option<TreeId>,
    name: Name,
) -> Result<RepoPath, DeriveError> {
    match (dir, tree) {
        (Some(dir), Some(tree)) => urd_path(Some(dir), &name, tree),
        _ => Ok(RepoPath::from(name)),
    }
}

/// The paths below the directory at `dir`, as bounds of Urd's order of paths.
fn below(dir: &[u8]) -> (Bound<PathKey>, Bound<PathKey>) {
    if dir.is_empty() {
        return (Bound::Unbounded, Bound::Unbounded);
    }
    // The byte `/` reads as 0: the paths below `dir` are those from `dir` and 0 to `dir`
    // and 1, and no path holds a 0.
    let from = [dir, b"/"].concat();
    let to = [dir, &[1]].concat();
    (Bound::Included(PathKey(from)), Bound::Excluded(PathKey(to)))
}

/// The mode of the entry `name` of kind `kind`, in the directory at `dir`: the mode kept
/// at its path, if it means that kind, else the one git writes for it.
fn mode<'k>(kept: &'k Kept, dir: &[u8], name: &[u8], kind: EntryKind) -> Cow<'k, [u8]> {
    if !kept.modes.is_empty()
        && let Some(mode) = kept.modes.get(&PathKey(child(dir, name)))
        && mode_kind(mode.as_bytes()) == Some(kind)
    {
        return Cow::Borrowed(mode.as_bytes());
    }
    Cow::Borrowed(kind.mode())
}

/// What the directory at `path` of git's tree holds: the entries of Urd's tree `tree`, if
/// it is one, and those kept outside below `path`, in the order of names. `plain` when
/// nothing kept is below it, so that it is recorded by its tree. What its items need is
/// taken from `cache` where it holds it, and read otherwise.
#[allow(
    clippy::too_many_arguments,
    reason = "a frame is made in three places, each with what it knows of the directory"
)]
async fn frame<'k, B: ObjectBackend>(
    store: &B,
    kept: &'k Kept,
    path: Vec<u8>,
    urd: Option<RepoPath>,
    tree: Option<TreeId>,
    plain: bool,
    cache: Option<&GitIdCache>,
) -> Result<Result<Frame<'k>, NoGitTree>, DeriveError> {
    let mut entries = Vec::new();
    if let Some(tree) = tree {
        let mut walk = tree::entries_async(tree, StoreFetch::new(store));
        while let Some(next) = walk.next().await {
            entries.push(next.map_err(|error| fetch_error(What::Tree, tree.hash(), error))?);
        }
    }
    // The entries kept below `path`, by their first name below it.
    let mut kept_below: Vec<(&'k [u8], Below<'k>)> = Vec::new();
    for (key, outside) in kept.outside.range(below(&path)) {
        let rest = &key.0[parent_len(&path)..];
        match rest.iter().position(|&b| b == b'/') {
            None => kept_below.push((rest, Below::Leaf(outside))),
            Some(at) => {
                let first = &rest[..at];
                if kept_below.last().is_none_or(|(name, _)| *name != first) {
                    kept_below.push((first, Below::Dir(key.0.as_slice())));
                }
            }
        }
    }
    let mut items = Vec::with_capacity(entries.len() + kept_below.len());
    let mut urd_entries = entries.into_iter().peekable();
    let mut kept_entries = kept_below.into_iter().peekable();
    loop {
        let order = match (urd_entries.peek(), kept_entries.peek()) {
            (None, None) => break,
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some((name, _)), Some((first, _))) => name.as_str().as_bytes().cmp(first),
        };
        let urd_next = if order.is_le() {
            urd_entries.next()
        } else {
            None
        };
        let kept_next = if order.is_ge() {
            kept_entries.next()
        } else {
            None
        };
        items.push(match (urd_next, kept_next) {
            (Some((name, Entry::File { content, kind, .. })), None) => Item::File {
                name,
                content,
                kind,
                git: None,
            },
            (Some((name, Entry::Dir { tree: inner, .. })), None) => {
                let plain = !modes_below(kept, &child(&path, name.as_str().as_bytes()));
                Item::Dir {
                    name,
                    tree: inner,
                    plain,
                    recorded: None,
                }
            }
            // A conflict, which git can't hold.
            (Some((name, Entry::Conflict { .. })), None) => {
                let path = entry_path(urd.as_ref(), tree, name)?;
                return Ok(Err(NoGitTree::Conflict { path }));
            }
            (None, Some((name, Below::Leaf(outside)))) => Item::Leaf {
                name: name.to_vec(),
                outside: outside.clone(),
            },
            (None, Some((name, Below::Dir(_)))) => Item::Only {
                name: name.to_vec(),
            },
            // Entries kept below a directory of Urd's tree: it is not plain.
            (Some((name, Entry::Dir { tree: inner, .. })), Some((_, Below::Dir(_)))) => Item::Dir {
                name,
                tree: inner,
                plain: false,
                recorded: None,
            },
            // An entry kept at the path of an entry of Urd's tree, or below a file of it.
            (Some((name, _)), Some((first, outside))) => {
                let outside = match outside {
                    Below::Leaf(_) => child(&path, first),
                    Below::Dir(first_below) => first_below.to_vec(),
                };
                let path = entry_path(urd.as_ref(), tree, name)?;
                return Ok(Err(NoGitTree::Clash { outside, path }));
            }
            (None, None) => break,
        });
    }
    read_ahead(store, &mut items, cache).await?;
    items.reverse();
    Ok(Ok(Frame {
        path,
        urd,
        record: if plain { tree } else { None },
        items,
        entries: Vec::new(),
    }))
}

/// Reads what the items of a directory need: the git blob id of each file's contents, and
/// the git id of each plain directory, if it has one. What `cache` holds is taken from it;
/// the rest from the records, the info of each file's contents and the record of each
/// plain directory, [`MAX_RECORDS_READ`] in each call to the store, the calls made at the
/// same time: a store reads them together, where one after the other each would wait for
/// the one before. An info missing is healed, one at a time, in the order of the items.
/// What was read, the cache learns.
///
/// The contents of a file in a region are stored in the region's namespace, with their info
/// (see the [crate documentation](crate#what-a-store-knows-of-a-content)): an info the public namespace lacks is
/// looked for in the namespace of each region the store holds, in the order of their ids,
/// before it is healed, in the public namespace first. A store with no regions reads no
/// more than before.
///
/// The first error is given: a call that failed, else the first in the order of the items.
async fn read_ahead<B: ObjectBackend>(
    store: &B,
    items: &mut [Item],
    cache: Option<&GitIdCache>,
) -> Result<(), DeriveError> {
    // Whether each item has what it needs from the cache.
    let mut known = vec![false; items.len()];
    if let Some(cache) = cache {
        let contents = items
            .iter()
            .enumerate()
            .filter_map(|(at, item)| match item {
                Item::File { content, .. } => Some((at, *content)),
                _ => None,
            });
        let trees = items
            .iter()
            .enumerate()
            .filter_map(|(at, item)| match item {
                Item::Dir {
                    tree, plain: true, ..
                } => Some((at, *tree)),
                _ => None,
            });
        let mut found = Vec::new();
        cache.look_up(contents, trees, |at, id| found.push((at, id)));
        for (at, id) in found {
            if let (Some(item), Some(known)) = (items.get_mut(at), known.get_mut(at)) {
                match item {
                    Item::File { git, .. } => *git = Some(id),
                    Item::Dir { recorded, .. } => *recorded = Some(id),
                    Item::Leaf { .. } | Item::Only { .. } => {}
                }
                *known = true;
            }
        }
    }
    // The key of the record each item that needs one needs, in the order of the items.
    let needs = |item: &Item, known: bool| {
        !known && matches!(item, Item::File { .. } | Item::Dir { plain: true, .. })
    };
    let mut keys: Vec<Vec<u8>> = items
        .iter()
        .zip(&known)
        .filter(|(item, known)| needs(item, **known))
        .filter_map(|(item, _)| match item {
            Item::File { content, .. } => Some(info_key(*content)),
            Item::Dir { tree, .. } => Some(git_tree_key(*tree)),
            Item::Leaf { .. } | Item::Only { .. } => None,
        })
        .collect();
    if keys.is_empty() {
        return Ok(());
    }
    let mut values = records(store, &keys).await?;
    let files: Vec<Option<ContentId>> = items
        .iter()
        .zip(&known)
        .filter(|(item, known)| needs(item, **known))
        .map(|(item, _)| match item {
            Item::File { content, .. } => Some(*content),
            _ => None,
        })
        .collect();
    let namespaces = in_regions(store, &files, &mut keys, &mut values).await?;
    let (mut blobs, mut trees) = (Vec::new(), Vec::new());
    let mut read = keys.iter().zip(values);
    for (item, known) in items.iter_mut().zip(&known) {
        if !needs(item, *known) {
            continue;
        }
        let Some((key, value)) = read.next() else {
            break;
        };
        match item {
            Item::File { content, git, .. } => {
                let content = *content;
                let info = match value {
                    Some(bytes) => ContentInfo::decode(key, &bytes)
                        .map_err(|error| content_error(content, ContentError::Record(error)))?,
                    None => healed(store, &namespaces, content).await?,
                };
                *git = info.git;
                if let Some(id) = info.git {
                    blobs.push((content, id));
                }
            }
            Item::Dir { tree, recorded, .. } => {
                let found = value.map(|bytes| record_value(*tree, &bytes)).transpose()?;
                *recorded = found;
                if let Some(id) = found {
                    trees.push((*tree, id));
                }
            }
            Item::Leaf { .. } | Item::Only { .. } => {}
        }
    }
    if let Some(cache) = cache {
        cache.learn(&blobs, &trees);
    }
    Ok(())
}

/// Looks for the infos of the contents `files` that `values`, read at `keys`, lack, in the
/// namespace of each region the store holds, in the order of their ids: each found takes
/// its place in `values`, and its key in `keys`. `files` names the contents of each key
/// that is the key of an info. Gives the namespaces looked in, the public one first: only
/// the public one if no info was missing.
async fn in_regions<B: ObjectBackend>(
    store: &B,
    files: &[Option<ContentId>],
    keys: &mut [Vec<u8>],
    values: &mut [Option<Vec<u8>>],
) -> Result<Vec<Namespace>, DeriveError> {
    let mut namespaces = vec![Namespace::PUBLIC.clone()];
    let mut left: Vec<(usize, ContentId)> = files
        .iter()
        .zip(values.iter())
        .enumerate()
        .filter_map(|(at, (file, value))| file.filter(|_| value.is_none()).map(|c| (at, c)))
        .collect();
    if left.is_empty() {
        return Ok(namespaces);
    }
    for region in store.regions_held().await.map_err(DeriveError::Store)? {
        if left.is_empty() {
            break;
        }
        let ns = Namespace::Region(region);
        let asked: Vec<Vec<u8>> = left
            .iter()
            .map(|&(_, content)| info_key_in(&ns, content))
            .collect();
        let found = records(store, &asked).await?;
        let mut still = Vec::new();
        for ((entry, key), value) in left.into_iter().zip(asked).zip(found) {
            match (value, values.get_mut(entry.0), keys.get_mut(entry.0)) {
                (Some(bytes), Some(slot), Some(read_at)) => {
                    *slot = Some(bytes);
                    *read_at = key;
                }
                _ => still.push(entry),
            }
        }
        left = still;
        namespaces.push(ns);
    }
    Ok(namespaces)
}

/// The records at `keys`, in their order: [`MAX_RECORDS_READ`] in each call to the store,
/// the calls made at the same time.
async fn records<B: ObjectBackend>(
    store: &B,
    keys: &[Vec<u8>],
) -> Result<Vec<Option<Vec<u8>>>, DeriveError> {
    let mut values = Vec::with_capacity(keys.len());
    for read in join_all(
        keys.chunks(MAX_RECORDS_READ)
            .map(|keys| store.records(keys)),
    )
    .await
    {
        values.extend(read.map_err(DeriveError::Store)?);
    }
    Ok(values)
}

/// The info of `content`, which no namespace of `namespaces` has a record of: healed in the
/// first that holds the content, in their order.
async fn healed<B: ObjectBackend>(
    store: &B,
    namespaces: &[Namespace],
    content: ContentId,
) -> Result<ContentInfo, DeriveError> {
    for ns in namespaces {
        if let Some(info) = heal_info_in(store, ns, content)
            .await
            .map_err(|error| content_error(content, error))?
        {
            return Ok(info);
        }
    }
    Err(DeriveError::Missing {
        what: What::Content,
        id: content.hash(),
    })
}

/// Whether a mode is kept below the directory at `dir`.
fn modes_below(kept: &Kept, dir: &[u8]) -> bool {
    !kept.modes.is_empty() && kept.modes.range(below(dir)).next().is_some()
}

/// The bytes of git's tree of `entries`, in git's order.
fn write(mut entries: Vec<GitEntry<'_>>) -> Vec<u8> {
    // The names of a directory are distinct, none holds a `/`: git's order is total there.
    entries.sort_by(|a, b| compare(&a.name, a.dir, &b.name, b.dir));
    let len = entries
        .iter()
        .map(|entry| entry.mode.len() + entry.name.len() + 22)
        .sum();
    let mut bytes = Vec::with_capacity(len);
    for entry in entries {
        bytes.extend_from_slice(&entry.mode);
        bytes.push(b' ');
        bytes.extend_from_slice(&entry.name);
        bytes.push(0);
        bytes.extend_from_slice(entry.id.as_bytes());
    }
    bytes
}

/// Git's id of the plain directory `tree`, if `cache` holds it or it has a record, which
/// the cache then learns.
async fn known<B: ObjectBackend>(
    store: &B,
    tree: TreeId,
    cache: Option<&GitIdCache>,
) -> Result<Option<Oid>, DeriveError> {
    if let Some(id) = cache.and_then(|cache| cache.tree(tree)) {
        return Ok(Some(id));
    }
    let found = recorded(store, tree).await?;
    if let (Some(cache), Some(id)) = (cache, found) {
        cache.learn(&[], &[(tree, id)]);
    }
    Ok(found)
}

/// The git id the record of the directory `tree` holds, if it has one.
async fn recorded<B: ObjectBackend>(store: &B, tree: TreeId) -> Result<Option<Oid>, DeriveError> {
    store
        .record(&git_tree_key(tree))
        .await
        .map_err(DeriveError::Store)?
        .map(|bytes| record_value(tree, &bytes))
        .transpose()
}

/// The git id that `bytes`, the value of the record of the directory `tree`, hold.
fn record_value(tree: TreeId, bytes: &[u8]) -> Result<Oid, DeriveError> {
    match <[u8; 20]>::try_from(bytes) {
        Ok(id) => Ok(Oid::from_sha1(id)),
        Err(_) => Err(DeriveError::damaged(
            What::GitTreeRecord,
            tree.hash(),
            WrongRecord::Length(bytes.len()),
        )),
    }
}

/// Records `id` as git's id of the directory `tree`.
async fn record<B: ObjectBackend>(store: &B, tree: TreeId, id: Oid) -> Result<(), DeriveError> {
    match store
        .set_record(git_tree_key(tree), id.as_bytes().to_vec())
        .await
    {
        Ok(_) => Ok(()),
        // Two computations of one fact disagree: said loudly, never overwritten.
        Err(StoreError::RecordConflict { existing, .. }) => Err(DeriveError::damaged(
            What::GitTreeRecord,
            tree.hash(),
            WrongRecord::Differs {
                stored: existing,
                computed: id,
            },
        )),
        Err(error) => Err(DeriveError::Store(error)),
    }
}

/// What is wrong with the record of a directory's git id.
#[derive(Debug)]
enum WrongRecord {
    /// It is not 20 bytes long: its length.
    Length(usize),
    /// It holds another id than the one computed.
    Differs { stored: Vec<u8>, computed: Oid },
}

impl fmt::Display for WrongRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Length(len) => write!(f, "it is {len} bytes long, not the 20 of a git id"),
            Self::Differs { stored, computed } => write!(
                f,
                "it holds {}, and the directory's git id is {computed}: two computations \
                 disagree",
                stored.escape_ascii()
            ),
        }
    }
}

impl std::error::Error for WrongRecord {}

/// The bytes of a content that are not what is kept, as a value stored it.
#[derive(Debug)]
struct NotKept;

impl fmt::Display for NotKept {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("its bytes are not what a changeset keeps outside Urd's tree")
    }
}

impl std::error::Error for NotKept {}

impl fmt::Display for NoGitTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoBlobId { path, content } => write!(
                f,
                "the contents {content} of `{path}` have no git blob id: SHA-1's detection of \
                 collision attacks refuses them"
            ),
            Self::Collision { path } if path.is_empty() => {
                f.write_str("the root tree is refused by SHA-1's detection of collision attacks")
            }
            Self::Collision { path } => write!(
                f,
                "the tree of `{}` is refused by SHA-1's detection of collision attacks",
                path.escape_ascii()
            ),
            Self::Clash { outside, path } => write!(
                f,
                "the entry kept outside Urd's tree at `{}` clashes with `{path}` in Urd's tree",
                outside.escape_ascii()
            ),
            Self::Damaged { changeset, damage } => write!(
                f,
                "what changeset {changeset} keeps outside Urd's tree is not known: {damage}"
            ),
            Self::Conflict { path } => write!(
                f,
                "the tree holds a conflict at `{path}`, which a git tree can't hold: resolve it \
                 first"
            ),
        }
    }
}

impl std::error::Error for NoGitTree {}
