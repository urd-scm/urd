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
//!
//! The pass of one changeset alone puts each object in the store as soon as it is made. The
//! pass of a changeset of a batch ([`TreeBatch`]) keeps them, and reads the objects the batch
//! holds before the store: so the tree of a parent derived in the batch is read from memory,
//! and every object of the batch is written once, with the others, when the batch is written.

use std::collections::btree_map::Entry as Slot;
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;

use urd_store::{ObjectBackend, ObjectBackendExt, StoreError, StoreFetch};
use urd_types::Hash;
use urd_types::changeset::{self, Changeset, FileChange, FileChanges};
use urd_types::id::{ChangesetId, TreeId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::{Name, RepoPath};
use urd_types::shard::{Fetch, FetchError, NewObject, ReadError, UpdateError};
use urd_types::tree::{self, Entry, Rollup, Tree, TreeRoot, TreeShard};

use crate::derived::write_mapping;
use crate::join::join_all;
use crate::{DeriveError, Derived, Refusal, What, derive, derived};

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
    let (id, _) = run(Pass::new(store, None, false, base), changes).await?;
    Ok(id)
}

/// Runs `pass` over `changes`: the id of the new root, and the objects the pass kept, if it
/// keeps them.
async fn run<B: ObjectBackend>(
    mut pass: Pass<'_, B>,
    changes: &FileChanges,
) -> Result<(TreeId, Vec<NewObject>), DeriveError> {
    let store = pass.store;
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

/// Objects held in memory, not written yet, by hash: their types and bytes.
type Held = BTreeMap<Hash, (ObjectType, Vec<u8>)>;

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
    /// The objects of the batch the pass is part of, made by the changesets before it and
    /// not written yet: read before the store.
    held: Option<&'a Held>,
    /// The objects the pass made, when it keeps them for its batch; `None` when each goes
    /// to the store as soon as it is made.
    kept: Option<Vec<NewObject>>,
    root: Dir,
    /// The directories below the root on the path of the current change, from the top.
    stack: Vec<Dir>,
    /// The previous change: its path, and whether it is a deletion.
    previous: Option<(RepoPath, bool)>,
    /// The id of the empty directory.
    empty: TreeId,
}

impl<'a, B: ObjectBackend> Pass<'a, B> {
    /// A pass on the tree `base`, reading what `held` holds before the store, and keeping
    /// the objects it makes if `keep`, else putting each in the store.
    fn new(store: &'a B, held: Option<&'a Held>, keep: bool, base: Option<TreeId>) -> Self {
        Self {
            store,
            held,
            kept: keep.then(Vec::new),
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
                // A conflict is taken out as a file is.
                Some(Entry::File { .. } | Entry::Conflict { .. }) => {
                    self.top().edits.push((name, None));
                }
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
            FileChange::Conflict { conflict } => {
                let entry = Entry::Conflict {
                    conflict: *conflict,
                };
                self.top().edits.push((name, Some(entry)));
            }
        }
        Ok(())
    }

    /// The entry `name` of the current directory in the first parent's tree.
    async fn lookup(&mut self, name: &Name) -> Result<Option<Entry>, DeriveError> {
        let (store, held) = (self.store, self.held);
        let dir = self.stack.last_mut().unwrap_or(&mut self.root);
        let Some(old) = dir.old else {
            return Ok(None);
        };
        if let Known::Entry(entry) = dir.known(old, name) {
            return Ok(entry);
        }
        let fetch = Cached {
            store,
            held,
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
            // A file deleted just before: the directory is new. A conflict stands where a
            // file would, and is no directory either.
            Some(Entry::File { .. } | Entry::Conflict { .. }) if self.top().deletes(&name) => None,
            Some(Entry::File { .. } | Entry::Conflict { .. }) => return Ok(false),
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

    /// Applies the edits of `dir`: puts the objects of its new tree in the store, or keeps
    /// them, and returns its id and its totals. A directory whose tree is unchanged gives its
    /// old id, and totals that are not used.
    async fn close(&mut self, dir: Dir) -> Result<(TreeId, Rollup), DeriveError> {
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
                    held: self.held,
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
        match &mut self.kept {
            Some(kept) => kept.extend(made),
            None => {
                for object in made {
                    self.store
                        .put(object.ty, object.hash, object.bytes)
                        .await
                        .map_err(DeriveError::Store)?;
                }
            }
        }
        Ok((id, rollup))
    }

    /// The totals of the new tree `id`, from its root among the objects `made`, where an
    /// update puts a root it makes.
    async fn rollup(&self, id: TreeId, made: &[NewObject]) -> Result<Rollup, DeriveError> {
        let held = self.held.and_then(|held| held.get(&id.hash()));
        let made = made
            .iter()
            .rev()
            .find(|object| object.hash == id.hash())
            .map(|object| &object.bytes)
            .or(held.map(|(_, bytes)| bytes));
        let root = match made {
            Some(bytes) => TreeRoot::from_bytes(bytes)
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

    /// Ends the pass: leaves every directory, and returns the id of the new root, and the
    /// objects the pass kept, if it keeps them.
    async fn finish(mut self) -> Result<(TreeId, Vec<NewObject>), DeriveError> {
        while !self.stack.is_empty() {
            self.leave().await?;
        }
        let root = std::mem::replace(&mut self.root, Dir::new(None, None));
        let (id, _) = self.close(root).await?;
        Ok((id, self.kept.unwrap_or_default()))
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

/// A store, through the objects of one old tree read so far, then the objects a batch holds:
/// each is fetched once.
struct Cached<'a, B> {
    store: &'a B,
    held: Option<&'a Held>,
    nodes: &'a mut BTreeMap<Hash, Vec<u8>>,
}

impl<B: ObjectBackend> Fetch for Cached<'_, B> {
    type Error = StoreError;

    async fn fetch(&mut self, hash: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(bytes) = self.nodes.get(&hash) {
            return Ok(Some(bytes.clone()));
        }
        let bytes = match self.held.and_then(|held| held.get(&hash)) {
            Some((_, bytes)) => Some(bytes.clone()),
            None => StoreFetch::new(self.store).fetch(hash).await?,
        };
        if let Some(bytes) = &bytes {
            self.nodes.insert(hash, bytes.clone());
        }
        Ok(bytes)
    }
}

/// The most objects a batch puts at the same time: the store groups their writes, and a
/// batch that holds more puts them in turns of this many.
const PUTS_AT_ONCE: usize = 1024;

/// The trees of a batch of changesets, derived together: each tree in memory as its
/// changeset is added, then every object of the batch written at the same time, then the
/// mapping of each changeset, in the order they were added. See [the trees of a
/// batch](crate#the-trees-of-a-batch).
///
/// The trees, the objects and the mappings are those [`derive()`] gives, one changeset at a
/// time, byte for byte: each tree is computed by the same pass, on the tree of its first
/// parent, with the same changes. A batch changes what is read and when it is written,
/// never what is written.
pub struct TreeBatch<'a, B> {
    store: &'a B,
    /// The tree of each changeset added and of each parent derived on the way, written or
    /// not: what a child in the batch takes as its parents' values.
    trees: BTreeMap<ChangesetId, TreeId>,
    /// The changesets whose mappings are not written yet, in the order they were added,
    /// each with its tree.
    unwritten: VecDeque<(ChangesetId, TreeId)>,
    /// The objects made by the changesets added, and those given to hold, not written yet.
    held: Held,
    /// The length of their bytes, all together.
    held_bytes: usize,
}

impl<'a, B: ObjectBackend> TreeBatch<'a, B> {
    /// An empty batch, over `store`.
    pub fn new(store: &'a B) -> Self {
        Self {
            store,
            trees: BTreeMap::new(),
            unwritten: VecDeque::new(),
            held: Held::new(),
            held_bytes: 0,
        }
    }

    /// The tree of the changeset `changeset`, whose id is `id`, derived in memory: its
    /// objects are held, and its mapping waits for [`write`](Self::write).
    ///
    /// Its mapping is read first, as [`derive()`] reads it: a changeset derived already
    /// has that value, and nothing is derived. A changeset added already has the tree it
    /// was given. Each parent is a changeset added before, whose tree the batch knows, or
    /// one whose mapping the store holds, read once; a parent that is neither is derived
    /// with [`derive()`], which writes what it derives at once (and reads from the store a
    /// changeset of the batch it meets on the way, which must be stored).
    ///
    /// The tree is computed on the tree of the first parent, as [`RootTree`] is, reading the
    /// objects the batch holds before the store: so the tree of a parent derived in the
    /// batch is never read from the store.
    ///
    /// # Errors
    ///
    /// Those of [`derive()`]: [`DeriveError::Refused`] for changes that don't apply to the
    /// tree of the first parent, with the first change at fault, and the failures of the
    /// store and the damage it holds. A changeset that fails leaves nothing in the batch:
    /// the objects its pass made are dropped, and the batch goes on with the next.
    pub async fn add(
        &mut self,
        id: ChangesetId,
        changeset: &Changeset,
    ) -> Result<TreeId, DeriveError> {
        if let Some(&tree) = self.trees.get(&id) {
            return Ok(tree);
        }
        if let Some(RootTree(tree)) = derived::<RootTree, B>(self.store, id).await? {
            self.trees.insert(id, tree);
            return Ok(tree);
        }
        let mut base = None;
        for (slot, &parent) in changeset.parents.iter().enumerate() {
            let tree = if let Some(&tree) = self.trees.get(&parent) {
                tree
            } else {
                let RootTree(tree) = derive::<RootTree, B>(self.store, parent).await?;
                self.trees.insert(parent, tree);
                tree
            };
            if slot == 0 {
                base = Some(tree);
            }
        }
        let pass = Pass::new(self.store, Some(&self.held), true, base);
        let (tree, made) = run(pass, &changeset.file_changes).await?;
        for object in made {
            self.hold(object.ty, object.hash, object.bytes);
        }
        self.trees.insert(id, tree);
        self.unwritten.push_back((id, tree));
        Ok(tree)
    }

    /// Holds the object `bytes` of type `ty`, whose id is `id`, to be written with the
    /// objects of the batch, before any mapping: for a caller whose own rules want an object
    /// durable before the derived values, as a changeset before its tree. An object held
    /// already is held once. The store checks it when it is written.
    pub fn hold(&mut self, ty: ObjectType, id: Hash, bytes: Vec<u8>) {
        if let Slot::Vacant(slot) = self.held.entry(id) {
            self.held_bytes = self.held_bytes.saturating_add(bytes.len());
            slot.insert((ty, bytes));
        }
    }

    /// The length of the objects held and not written yet, all together, in bytes: a
    /// caller that bounds the memory of a batch writes it when this grows past its bound.
    pub fn held_bytes(&self) -> usize {
        self.held_bytes
    }

    /// Writes what the batch holds: every object at the same time, at most 1,024 at once,
    /// so that a store that groups its writes makes a few of them;
    /// then, once all are durable, the mapping of each changeset added, one after the other,
    /// in the order they were added, which puts the mappings of a changeset's parents
    /// before its own (rule 1). With nothing held and no mapping to write, it does nothing.
    ///
    /// # Errors
    ///
    /// [`DeriveError::Store`] if the store fails; [`DeriveError::Conflict`] if it holds
    /// another value for a mapping being written. No mapping is written before every object
    /// is durable, and those not written yet stay to write, with the objects not known to
    /// be: the same call again finishes the work.
    pub async fn write(&mut self) -> Result<(), DeriveError> {
        let store = self.store;
        let ids: Vec<Hash> = self.held.keys().copied().collect();
        for turn in ids.chunks(PUTS_AT_ONCE) {
            let puts = join_all(turn.iter().filter_map(|hash| {
                let (ty, bytes) = self.held.get(hash)?;
                Some(store.put(*ty, *hash, bytes.clone()))
            }))
            .await;
            for put in puts {
                put.map_err(DeriveError::Store)?;
            }
            for hash in turn {
                if let Some((_, bytes)) = self.held.remove(hash) {
                    self.held_bytes = self.held_bytes.saturating_sub(bytes.len());
                }
            }
        }
        while let Some(&(id, tree)) = self.unwritten.front() {
            write_mapping::<RootTree, B>(store, id, &RootTree(tree)).await?;
            self.unwritten.pop_front();
        }
        Ok(())
    }
}
