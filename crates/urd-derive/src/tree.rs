//! The tree of a changeset: its first parent's, with its file changes applied, one
//! directory at a time.
//!
//! The changes come sorted by path, component by component, so everything under `a/` comes
//! right after `a`, and one pass over them walks the directories depth first. The pass
//! keeps a stack of the directories on the path of the current change, each with the edits
//! collected for it so far. When it leaves a directory, its edits are complete: they go to
//! [`tree::update`] on the directory's old tree, or build it if it is new, which gives its
//! new id and objects; the objects go to the store, and the directory becomes one edit of
//! its parent. A directory with no change under it is never read: its entry stays as it is.
//!
//! What a change needs to know of the first parent's tree is read as the pass goes: when it
//! enters a directory, the entry of that name in its parent, by a lookup; for a deletion, the
//! entry deleted. Each directory on the stack keeps the nodes of its old tree read so far, so
//! that the update reads none of them again; they go when the directory is left. A lookup
//! whose way down runs through nodes read and checked already, as for many deletions in one
//! large directory, finds its entry in them without reading or checking them again.

use std::collections::BTreeMap;
use std::future::Future;

use urd_store::{ObjectBackend, ObjectBackendExt, StoreError, StoreFetch};
use urd_types::Hash;
use urd_types::changeset::{self, Changeset, FileChange, FileChanges};
use urd_types::id::{ChangesetId, TreeId};
use urd_types::object::Object;
use urd_types::path::{Name, RepoPath};
use urd_types::shard::{Fetch, FetchError, NewObject, ReadError, UpdateError};
use urd_types::tree::{self, Entry, Rollup, Tree, TreeRoot, TreeShard};

use crate::{DeriveError, Derived, Refusal, What};

/// The tree of a changeset: the id of its root directory. See the [crate
/// documentation](crate) for what it is.
///
/// Its mapping is named `tree`, version 2, and its value is the 32 bytes of the id. Version 1
/// named trees cut by an older rule, under which a large directory had another id: a value of
/// version 1 is never read as one of version 2.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RootTree(pub TreeId);

impl Derived for RootTree {
    const NAME: &'static str = "tree";
    const VERSION: u32 = 2;

    /// [`apply`] on the tree of the first parent, or on nothing for a changeset without
    /// parents.
    fn derive<B: ObjectBackend>(
        store: &B,
        _: ChangesetId,
        changeset: &Changeset,
        parents: &[Self],
    ) -> impl Future<Output = Result<Self, DeriveError>> + Send {
        let base = parents.first().map(|parent| parent.0);
        async move { apply(store, base, &changeset.file_changes).await.map(Self) }
    }

    fn to_bytes(&self) -> Vec<u8> {
        self.0.hash().as_bytes().to_vec()
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let bytes = <[u8; Hash::LEN]>::try_from(bytes).ok()?;
        Some(Self(TreeId::from_hash(Hash::from_bytes(bytes))))
    }
}

/// The tree that `changes` make of the tree `base` (of nothing if `base` is `None`): for a
/// caller about to make a changeset, which must know that it will be accepted, and what its
/// tree will be. [`RootTree`] is this on the tree of a changeset's first parent.
///
/// It needs of the changeset only its file changes, and its first parent's tree. Every
/// object of the result is in `store`, durable, when it returns. It trusts `base` to be a
/// stored tree whose every directory holds a file, as derived trees are; it reads what it
/// needs of it as it goes, and checks each object it reads.
///
/// For `k` changes, it reads and writes a number of objects in proportion to `k`, to the
/// depth of their paths and to the depth of the layouts of the directories on their paths,
/// whatever the number of files in the tree: see the [crate documentation](crate#cost).
/// With no change, it returns `base` and reads nothing.
///
/// # Errors
///
/// [`DeriveError::Refused`] if the changes don't apply to `base`, with the first change at
/// fault; [`DeriveError::Store`] if the store fails; [`DeriveError::Missing`] and
/// [`DeriveError::Damaged`] for an object of `base` or of a sharded list of changes that is
/// missing or wrong. Objects written before an error stay in the store, which is harmless:
/// nothing names them.
pub async fn apply<B: ObjectBackend>(
    store: &B,
    base: Option<TreeId>,
    changes: &FileChanges,
) -> Result<TreeId, DeriveError> {
    let mut pass = Pass::new(store, base);
    match changes {
        FileChanges::Inline(changes) => {
            for (path, change) in changes {
                pass.change(path, change).await?;
            }
        }
        FileChanges::Sharded(top) => {
            let mut changes = changeset::file_changes_async(*top, StoreFetch::new(store));
            while let Some(next) = changes.next().await {
                let (path, change) =
                    next.map_err(|error| fetch_error(What::FileChanges, top.hash(), error))?;
                pass.change(&path, &change).await?;
            }
        }
    }
    pass.finish().await
}

/// An edit of a directory: the entry to put at a name, or `None` to remove the name.
type Edit = (Name, Option<Entry>);

/// A directory on the path of the current change.
struct Dir {
    /// Its name in its parent; `None` for the root.
    name: Option<Name>,
    /// Its tree in the first parent, if it was a directory there.
    old: Option<TreeId>,
    /// The edits collected for it so far, sorted by name.
    edits: Vec<Edit>,
    /// The objects of its old tree read so far, by hash.
    nodes: BTreeMap<Hash, Vec<u8>>,
    /// Those of them decoded, for lookups.
    decoded: BTreeMap<Hash, Node>,
}

/// A node of an old tree, decoded.
enum Node {
    Root(TreeRoot),
    Shard(TreeShard),
}

/// What the nodes of an old tree read so far say of a name.
enum Known {
    /// The entry there, or none.
    Entry(Option<Entry>),
    /// The way down to the name passes through a node not read yet.
    Unread,
}

impl Dir {
    fn new(name: Option<Name>, old: Option<TreeId>) -> Self {
        Self {
            name,
            old,
            edits: Vec::new(),
            nodes: BTreeMap::new(),
            decoded: BTreeMap::new(),
        }
    }

    /// The entry `name` of the old tree `old`, as the nodes read so far give it.
    ///
    /// Every node read so far was read by a lookup that succeeded, which checked it against
    /// its place in the tree; this way down is the one a lookup takes.
    fn known(&mut self, old: TreeId, name: &Name) -> Known {
        let mut hash = old.hash();
        let mut root = true;
        loop {
            let pointers = match self.decoded(hash, root) {
                None => return Known::Unread,
                Some(Node::Root(TreeRoot::Flat(tree))) => {
                    return Known::Entry(tree.get(name.as_str()).copied());
                }
                Some(Node::Shard(TreeShard::Entries(entries))) => {
                    return Known::Entry(entries.get(name).copied());
                }
                Some(
                    Node::Root(TreeRoot::Sharded { pointers, .. })
                    | Node::Shard(TreeShard::Pointers { pointers, .. }),
                ) => pointers,
            };
            // The last pointer whose first name is at most `name`.
            let next = pointers.partition_point(|pointer| pointer.first <= *name);
            let Some(pointer) = next.checked_sub(1).and_then(|i| pointers.get(i)) else {
                return Known::Entry(None);
            };
            hash = pointer.shard.hash();
            root = false;
        }
    }

    /// The node `hash` of the old tree, decoded, if it was read.
    fn decoded(&mut self, hash: Hash, root: bool) -> Option<&Node> {
        if !self.decoded.contains_key(&hash) {
            let bytes = self.nodes.get(&hash)?;
            let node = if root {
                Node::Root(TreeRoot::from_bytes(bytes).ok()?)
            } else {
                Node::Shard(TreeShard::from_bytes(bytes).ok()?)
            };
            self.decoded.insert(hash, node);
        }
        self.decoded.get(&hash)
    }

    /// Whether the last edit removes `name`: the changeset deletes the file there.
    fn deletes(&self, name: &Name) -> bool {
        matches!(self.edits.last(), Some((last, None)) if last == name)
    }
}

/// One pass over the changes, in order.
struct Pass<'a, B> {
    store: &'a B,
    root: Dir,
    /// The directories below the root on the path of the current change, from the top.
    stack: Vec<Dir>,
    /// The previous change: its path, and whether it is a deletion.
    previous: Option<(RepoPath, bool)>,
    /// The id of the empty directory.
    empty: TreeId,
}

impl<'a, B: ObjectBackend> Pass<'a, B> {
    fn new(store: &'a B, base: Option<TreeId>) -> Self {
        Self {
            store,
            root: Dir::new(None, base),
            stack: Vec::new(),
            previous: None,
            empty: Tree::default().id(),
        }
    }

    /// The directory of the current change.
    fn top(&mut self) -> &mut Dir {
        self.stack.last_mut().unwrap_or(&mut self.root)
    }

    /// Takes the next change, whose path comes after the previous one's.
    async fn change(&mut self, path: &RepoPath, change: &FileChange) -> Result<(), DeriveError> {
        let deleted = *change == FileChange::Delete;
        if let Some((previous, false)) = &self.previous
            && previous.is_ancestor_of(path)
        {
            return Err(DeriveError::Refused(Refusal::Nested {
                path: previous.clone(),
                descendant: path.clone(),
            }));
        }
        self.previous = Some((path.clone(), deleted));

        let mut components = path.components();
        let file = components.next_back().map(name);
        let dirs: Vec<&str> = components.collect();
        // Leave the directories off the path, then enter the ones on it.
        let common = self
            .stack
            .iter()
            .zip(&dirs)
            .take_while(|(dir, name)| dir.name.as_ref().map(Name::as_str) == Some(**name))
            .count();
        while self.stack.len() > common {
            self.leave().await?;
        }
        for (depth, component) in dirs.iter().enumerate().skip(common) {
            if !self.enter(name(component)).await? {
                let refusal = if deleted {
                    Refusal::DeleteMissing { path: path.clone() }
                } else {
                    Refusal::BelowFile {
                        path: path.clone(),
                        file: ancestor(path, depth + 1),
                    }
                };
                return Err(DeriveError::Refused(refusal));
            }
        }

        let Some(name) = file else {
            return Ok(());
        };
        match change {
            FileChange::Delete => match self.lookup(&name).await? {
                Some(Entry::File { .. }) => self.top().edits.push((name, None)),
                Some(Entry::Dir { .. }) => {
                    let path = path.clone();
                    return Err(DeriveError::Refused(Refusal::DeleteDirectory { path }));
                }
                None => {
                    let path = path.clone();
                    return Err(DeriveError::Refused(Refusal::DeleteMissing { path }));
                }
            },
            FileChange::Change {
                content,
                size,
                kind,
                ..
            } => {
                let entry = Entry::File {
                    content: *content,
                    size: *size,
                    kind: *kind,
                };
                self.top().edits.push((name, Some(entry)));
            }
        }
        Ok(())
    }

    /// The entry `name` of the current directory in the first parent's tree.
    async fn lookup(&mut self, name: &Name) -> Result<Option<Entry>, DeriveError> {
        let store = self.store;
        let dir = self.top();
        let Some(old) = dir.old else {
            return Ok(None);
        };
        if let Known::Entry(entry) = dir.known(old, name) {
            return Ok(entry);
        }
        let fetch = Cached {
            store,
            nodes: &mut dir.nodes,
        };
        tree::lookup_async(old, name.as_str(), fetch)
            .await
            .map_err(|error| fetch_error(What::Tree, old.hash(), error))
    }

    /// Enters the directory `name` of the current directory. Returns `false` if the first
    /// parent has a file there that the changeset does not delete.
    async fn enter(&mut self, name: Name) -> Result<bool, DeriveError> {
        let old = match self.lookup(&name).await? {
            Some(Entry::Dir { tree, .. }) => Some(tree),
            // A file deleted just before: the directory is new.
            Some(Entry::File { .. }) if self.top().deletes(&name) => None,
            Some(Entry::File { .. }) => return Ok(false),
            None => None,
        };
        self.stack.push(Dir::new(Some(name), old));
        Ok(true)
    }

    /// Leaves the current directory, which is not the root: applies its edits, and makes it
    /// an edit of its parent.
    async fn leave(&mut self) -> Result<(), DeriveError> {
        let Some(dir) = self.stack.pop() else {
            return Ok(());
        };
        let Some(name) = dir.name.clone() else {
            return Ok(());
        };
        let old = dir.old;
        let (id, rollup) = self.close(dir).await?;
        if Some(id) == old {
            return Ok(());
        }
        let empty = id == self.empty;
        let parent = self.top();
        if empty {
            // A directory with no file is no directory.
            if old.is_some() && !parent.deletes(&name) {
                parent.edits.push((name, None));
            }
            return Ok(());
        }
        let entry = Entry::Dir { tree: id, rollup };
        match parent.edits.last_mut() {
            // The file the changeset deletes there gives way to the directory.
            Some((last, edit)) if *last == name => *edit = Some(entry),
            _ => parent.edits.push((name, Some(entry))),
        }
        Ok(())
    }

    /// Applies the edits of `dir`: puts the objects of its new tree in the store, and
    /// returns its id and its totals. A directory whose tree is unchanged gives its old id,
    /// and totals that are not used.
    async fn close(&self, dir: Dir) -> Result<(TreeId, Rollup), DeriveError> {
        let Dir {
            old,
            edits,
            mut nodes,
            ..
        } = dir;
        let mut made: Vec<NewObject> = Vec::new();
        let (id, rollup) = match old {
            Some(old) if edits.is_empty() => return Ok((old, Rollup::default())),
            Some(old) => {
                let fetch = Cached {
                    store: self.store,
                    nodes: &mut nodes,
                };
                let id = tree::update(old, edits, fetch, |object| made.push(object))
                    .await
                    .map_err(|error| update_error(old, error))?;
                if id == old {
                    return Ok((old, Rollup::default()));
                }
                (id, self.rollup(id, &made).await?)
            }
            None => {
                let tree = Tree {
                    entries: edits
                        .into_iter()
                        .filter_map(|(name, entry)| Some((name, entry?)))
                        .collect(),
                };
                let id = tree.build(|object| made.push(object));
                (id, tree.rollup())
            }
        };
        for object in made {
            self.store
                .put(object.ty, object.hash, object.bytes)
                .await
                .map_err(DeriveError::Store)?;
        }
        Ok((id, rollup))
    }

    /// The totals of the new tree `id`, from its root among the objects `made`, where an
    /// update puts a root it makes.
    async fn rollup(&self, id: TreeId, made: &[NewObject]) -> Result<Rollup, DeriveError> {
        let root = match made.iter().rev().find(|object| object.hash == id.hash()) {
            Some(object) => TreeRoot::from_bytes(&object.bytes)
                .map_err(|error| DeriveError::damaged(What::Tree, id.hash(), error))?,
            // An update gives every root it makes, so this is not reached; reading the root
            // is right all the same.
            None => match self.store.get_object::<TreeRoot>(id).await {
                Ok(Some(root)) => root,
                Ok(None) => {
                    return Err(DeriveError::Missing {
                        what: What::Tree,
                        id: id.hash(),
                    });
                }
                Err(StoreError::Failed(cause)) => {
                    return Err(DeriveError::Store(StoreError::Failed(cause)));
                }
                Err(error) => return Err(DeriveError::damaged(What::Tree, id.hash(), error)),
            },
        };
        Ok(root.rollup())
    }

    /// Ends the pass: leaves every directory, and returns the id of the new root.
    async fn finish(mut self) -> Result<TreeId, DeriveError> {
        while !self.stack.is_empty() {
            self.leave().await?;
        }
        let root = std::mem::replace(&mut self.root, Dir::new(None, None));
        Ok(self.close(root).await?.0)
    }
}

/// A failure of a reader of stored maps: `what` names what it read, whose root is `root`.
pub(crate) fn fetch_error(what: What, root: Hash, error: FetchError<StoreError>) -> DeriveError {
    match error {
        FetchError::Fetch(error) => DeriveError::Store(error),
        FetchError::Read(error) => read_error(what, root, error),
    }
}

/// An object that a reader of stored maps found missing or wrong, below the root `root`.
fn read_error(what: What, root: Hash, error: ReadError) -> DeriveError {
    let id = match &error {
        ReadError::Missing(hash) => return DeriveError::Missing { what, id: *hash },
        ReadError::WrongHash(hash)
        | ReadError::Object { hash, .. }
        | ReadError::Layout { hash, .. } => *hash,
        ReadError::Rebuild(_) => root,
    };
    DeriveError::damaged(what, id, error)
}

/// A failed update of the directory whose old tree is `old`.
fn update_error(old: TreeId, error: UpdateError<StoreError>) -> DeriveError {
    match error {
        UpdateError::Fetch(error) => DeriveError::Store(error),
        UpdateError::Read(error) => read_error(What::Tree, old.hash(), error),
        // A name to remove that the update does not find, though a lookup found a file
        // there: the old tree is not laid out as the rule says. Edits out of order, or
        // entries the rule does not bound, are never made.
        error @ (UpdateError::Absent { .. }
        | UpdateError::OutOfOrder { .. }
        | UpdateError::Item { .. }) => DeriveError::damaged(What::Tree, old.hash(), error),
    }
}

/// The name that a component of a valid path is.
fn name(component: &str) -> Name {
    match Name::new(component) {
        Ok(name) => name,
        // The components of a path follow the rules of names (see `urd_types::path`).
        Err(error) => unreachable!("a component of a path is not a name: {error}"),
    }
}

/// The ancestor of `path` made of its first `components` components.
fn ancestor(path: &RepoPath, components: usize) -> RepoPath {
    let mut ancestor = path.clone();
    let mut count = path.components().count();
    while count > components {
        match ancestor.parent() {
            Some(parent) => ancestor = parent,
            None => break,
        }
        count -= 1;
    }
    ancestor
}

/// A store, through the objects of one old tree read so far: each is fetched once.
struct Cached<'a, B> {
    store: &'a B,
    nodes: &'a mut BTreeMap<Hash, Vec<u8>>,
}

impl<B: ObjectBackend> Fetch for Cached<'_, B> {
    type Error = StoreError;

    async fn fetch(&mut self, hash: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(bytes) = self.nodes.get(&hash) {
            return Ok(Some(bytes.clone()));
        }
        let bytes = StoreFetch::new(self.store).fetch(hash).await?;
        if let Some(bytes) = &bytes {
            self.nodes.insert(hash, bytes.clone());
        }
        Ok(bytes)
    }
}
