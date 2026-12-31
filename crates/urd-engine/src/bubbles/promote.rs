//! Promotion: what a land copies out of the bubbles of the workspaces landing into the
//! permanent store, before the ref moves.
//!
//! The rule it keeps: every object reachable from a ref is in the permanent store, so that
//! dropping a bubble, and sweeping it, never takes away an object a ref names. A round of
//! lands promotes, for each member landing, before it writes what it made and before its
//! transaction:
//!
//! - for each changeset of the stack, in order, the objects of its tree that its parent's
//!   tree does not share. The parent's tree is in the permanent store whole, or will be
//!   once the promotion writes: the parent is on the ref, or is the changeset of the stack
//!   promoted just before. So the walk goes down only where the two trees differ, and
//!   copies each node and content of the changeset's tree there that the permanent store
//!   lacks;
//! - for a changeset that lands as it is, the changeset itself, with its nodes of file
//!   changes and the records of its tree and its graph.
//!
//! The walk reads; the writes come after it, in three steps, each joined over all it
//! writes so that a store that groups its writes syncs once a step, and each started once
//! the step before is durable: the objects (nodes of trees and of file changes, and
//! contents), then the records (of the contents, of the trees and the graphs of the
//! changesets), then the aliases of the contents' git ids and the changesets. So a crash
//! part way leaves objects that nobody names yet, and no changeset or record that names
//! what is missing: a changeset found in the permanent store has its tree, its file changes
//! and its records there, and the walk, which takes nothing else as proof, always goes down
//! the whole difference again. A walk that holds more than [`BATCH_BYTES`] writes what it
//! holds, the three steps, before it goes on.
//!
//! A changeset the round made, rebased, squashed or merged, the round writes to the
//! permanent store itself, after the promotion: its tree names only what the ref's tree,
//! the promoted trees and the round's own merges hold. But the round reads the bubbles of
//! its members, and takes what it finds as there: what it makes that a bubble holds
//! already, the result of a merge a workspace made too, or a node of a tree a sync made the
//! same, it does not write. So once it wrote, and before its transaction, the round checks
//! the changesets it made as the promotion walks a stack's, and copies from the bubbles
//! what the permanent store lacks ([`made`]).
//!
//! A content is copied to the namespace its path falls in, as the round's regions say: a
//! region's content stays in its region. Contents are copied whole, as the store keeps no
//! object in parts. A snapshot, or a tree that holds a conflict, is refused: neither ever
//! lands, and neither leaves a workspace.

use std::collections::{BTreeMap, BTreeSet};

use urd_derive::{GraphRecord, RootTree, derived, mapping_key};
use urd_env::Env;
use urd_meta::{MetaBackend, Txn, Write};
use urd_store::{BubbleId, Namespace, ObjectBackend, StoreError};
use urd_types::Hash;
use urd_types::changeset::{Changeset, FileChangeList, FileChanges};
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::object::{Object as _, ObjectType};
use urd_types::path::{Name, RepoPath};
use urd_types::tree::{Entry, TreeRoot, TreeShard};

use std::future::Future;
use std::pin::Pin;

use urd_derive::{ContentError, ContentPut};

use crate::engine::Engine;
use crate::join::join_all;
use crate::regions::RegionMap;
use crate::state::{INDEX_VALUE, KNOWN_KEY, index_key};
use crate::{Damage, Error, LandRefusal, Refusal};

/// The most contents looked for in the permanent store in one call.
const CONTENTS_PER_PUT: usize = 256;

/// The most bytes a walk holds to write before it writes them.
const BATCH_BYTES: usize = 64 << 20;

/// A write of a step, boxed, so that writes of several kinds join.
type Step<'a> = Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>>;

/// A member of a round that lands, and keeps its work in a bubble.
pub(crate) struct Member {
    /// Its workspace's bubble.
    pub(crate) bubble: BubbleId,
    /// Each changeset of its stack, and what it became.
    pub(crate) pairs: Vec<(ChangesetId, ChangesetId)>,
    /// The changesets the round made for it, which the round writes itself.
    pub(crate) made: Vec<ChangesetId>,
}

/// Promotes what each of `members` lands, its contents each to the namespace `regions`
/// put its path in: see the [module documentation](self).
pub(crate) async fn promote<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    members: &[Member],
) -> Result<(), Error> {
    let mut writes = Writes::default();
    for member in members {
        let mut promotion = Promotion {
            store: engine.objects.inner().clone(),
            from: engine.in_bubble(Some(member.bubble)),
            to: engine.in_bubble(None),
            regions,
            bubbles: vec![member.bubble],
            written: BTreeSet::new(),
            trees: BTreeMap::new(),
            done: BTreeSet::new(),
            current: None,
            writes: std::mem::take(&mut writes),
        };
        for &(stacked, landed) in &member.pairs {
            Box::pin(promotion.stacked(stacked)).await?;
            if landed == stacked {
                Box::pin(promotion.changeset(stacked)).await?;
            } else if !member.made.contains(&landed) && !promotion.held(landed.hash()).await? {
                // Made before, out of this round, and kept in the bubble: whole.
                let tree = promotion.from.tree_of(landed).await?;
                promotion.current = Some(landed);
                Box::pin(promotion.dir(tree, None, None)).await?;
                Box::pin(promotion.changeset(landed)).await?;
            }
        }
        writes = promotion.writes;
    }
    Box::pin(writes.write(engine)).await
}

/// Copies to the permanent store what it lacks of each of `made`, in order, changesets a
/// round of lands made and wrote, from the bubbles `bubbles` it read: each changeset's tree
/// where it differs from its parent's, with its contents each in the namespace `regions`
/// put its path in, then the changeset itself, its nodes of file changes and its records.
/// See the [module documentation](self). The objects of `written`, which the round wrote
/// to the permanent store's public namespace, are taken as there without a look.
///
/// Each parent is in the permanent store whole: the ref's head, or the changeset of `made`
/// before it, checked just before. A round whose members have no bubble reads none, and
/// wrote all it made: nothing is checked.
pub(crate) async fn made<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    (bubbles, written): (Vec<BubbleId>, BTreeSet<Hash>),
    made: &[ChangesetId],
) -> Result<(), Error> {
    if bubbles.is_empty() || made.is_empty() {
        return Ok(());
    }
    let mut promotion = Promotion {
        store: engine.objects.inner().clone(),
        from: engine.in_round(bubbles.iter().copied()),
        to: engine.in_bubble(None),
        regions,
        bubbles,
        written,
        trees: BTreeMap::new(),
        done: BTreeSet::new(),
        current: None,
        writes: Writes::default(),
    };
    for &id in made {
        Box::pin(promotion.stacked(id)).await?;
        Box::pin(promotion.changeset(id)).await?;
    }
    Box::pin(promotion.writes.write(engine)).await
}

/// Whether the permanent store knows the changeset `id`, which a ref or a tag is to name,
/// once it is promoted if it is the work of the workspace `engine` acts in: it, and each of
/// its ancestors that the permanent store does not know, parents first, each as a land
/// promotes a changeset that lands as it is; then their index entries are written anew,
/// empty, before the ref's transaction. So a ref moved by a caller in a workspace takes
/// its work as a land would; one moved by a caller in none never names a bubble's
/// changeset.
///
/// Nothing is promoted for a changeset the permanent store knows, for an engine in no
/// workspace or in one made without a bubble, nor where a changeset to promote is unknown
/// in the workspace too: the answer is then whether the permanent store knows it.
pub(crate) async fn for_ref<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: ChangesetId,
) -> Result<bool, Error> {
    let to = engine.in_bubble(None);
    if to.known_named(id).await? {
        return Ok(true);
    }
    let Some(bubble) = engine.objects.bubble().await.map_err(Error::objects)? else {
        return Ok(false);
    };
    let from = engine.in_bubble(Some(bubble));
    // A walk in depth, each changeset taken after its parents: one met again is taken
    // already, as a history has no cycle.
    let (mut order, mut seen, mut next) = (Vec::new(), BTreeSet::new(), vec![(id, false)]);
    while let Some((at, parents_taken)) = next.pop() {
        if parents_taken {
            order.push((at, at));
            continue;
        }
        if !seen.insert(at) || to.known_named(at).await? {
            continue;
        }
        if !from.known_named(at).await? {
            return Ok(false);
        }
        let Some(changeset) = from.changeset(at).await? else {
            return Ok(false);
        };
        next.push((at, true));
        next.extend(changeset.parents.iter().map(|parent| (*parent, false)));
    }
    let (regions, _) = engine.read_regions().await?;
    let entries = order
        .iter()
        .map(|&(promoted, _)| Write::Put(index_key(promoted), INDEX_VALUE.to_vec()))
        // As every write of index entries does: a new region is made on its condition.
        .chain([Write::Put(KNOWN_KEY.to_vec(), Vec::new())])
        .collect();
    let member = Member {
        bubble,
        pairs: order,
        made: Vec::new(),
    };
    promote(engine, &regions, &[member]).await?;
    engine
        .meta
        .txn(Txn::new(Vec::new(), entries))
        .await
        .map_err(Error::meta)?;
    Ok(true)
}

/// The promotion of one workspace's bubble, or of what a round made out of its members'.
struct Promotion<'a, E, O, M> {
    /// The store, its namespaces named as they are.
    store: O,
    /// The engine in the bubbles: reads the permanent store and the bubbles.
    from: Engine<E, O, M>,
    /// The engine in the permanent store.
    to: Engine<E, O, M>,
    regions: &'a RegionMap,
    /// The bubbles it copies contents from, in the order it looks in them.
    bubbles: Vec<BubbleId>,
    /// Objects the permanent store holds in its public namespace, known without a look.
    written: BTreeSet<Hash>,
    /// The tree of each changeset of the stack promoted.
    trees: BTreeMap<ChangesetId, TreeId>,
    /// The directories promoted whole.
    done: BTreeSet<TreeId>,
    /// The changeset whose tree it walks, which a conflict found names.
    current: Option<ChangesetId>,
    /// What the walk found to write, and writes after it.
    writes: Writes,
}

/// What a promotion writes to the permanent store, once its walk found it: see the
/// [module documentation](self).
#[derive(Default)]
struct Writes {
    /// The nodes of trees and of file changes, by id, with their types and bytes.
    nodes: BTreeMap<Hash, (ObjectType, Vec<u8>)>,
    /// The contents, each in the namespace of its path, read: their bytes, their records.
    contents: Vec<ContentPut>,
    /// The contents and the namespaces they go to, once each.
    taken: BTreeSet<(Namespace, ContentId)>,
    /// The records of the trees and the graphs of the changesets.
    records: Vec<(Vec<u8>, Vec<u8>)>,
    /// The changesets, with their types and bytes.
    changesets: Vec<(Hash, ObjectType, Vec<u8>)>,
    /// The bytes held.
    bytes: usize,
}

impl Writes {
    /// Whether it holds enough to be written before the walk goes on.
    fn full(&self) -> bool {
        self.bytes > BATCH_BYTES
    }

    /// Writes what it holds to the permanent store of `engine`, in three steps, each
    /// joined and started once the one before is durable: the objects, the records, the
    /// aliases and the changesets.
    async fn write<E: Env, O: ObjectBackend, M: MetaBackend>(
        mut self,
        engine: &Engine<E, O, M>,
    ) -> Result<(), Error> {
        let store = engine.objects.inner();
        let mut objects: Vec<Step<'_>> = Vec::new();
        for (id, (ty, bytes)) in std::mem::take(&mut self.nodes) {
            objects.push(Box::pin(async move {
                store
                    .put(ty, id, bytes)
                    .await
                    .map(drop)
                    .map_err(Error::objects)
            }));
        }
        for put in &mut self.contents {
            objects.push(Box::pin(async move {
                put.put_object(store).await.map_err(Error::content)
            }));
        }
        first(join_all(objects).await)?;
        let mut records: Vec<Step<'_>> = Vec::new();
        for put in &self.contents {
            records.push(Box::pin(async move {
                put.put_info(store).await.map_err(Error::content)
            }));
        }
        let set = std::mem::take(&mut self.records);
        if !set.is_empty() {
            records.push(Box::pin(async move {
                store
                    .set_records(set)
                    .await
                    .map(drop)
                    .map_err(Error::objects)
            }));
        }
        first(join_all(records).await)?;
        let mut last: Vec<Step<'_>> = Vec::new();
        for put in &self.contents {
            last.push(Box::pin(async move {
                // As a put of contents does: a git id another content holds is no failure.
                match put.put_alias(store).await {
                    Ok(()) | Err(ContentError::GitCollision { .. }) => Ok(()),
                    Err(error) => Err(Error::content(error)),
                }
            }));
        }
        for (id, ty, bytes) in std::mem::take(&mut self.changesets) {
            last.push(Box::pin(async move {
                store
                    .put(ty, id, bytes)
                    .await
                    .map(drop)
                    .map_err(Error::objects)
            }));
        }
        first(join_all(last).await)?;
        // Whoever puts the bytes in the public namespace has them, as a put of contents
        // does: a public copy withdrawn is public again.
        let public: Vec<ContentId> = self
            .taken
            .iter()
            .filter(|(ns, _)| ns.is_public())
            .map(|&(_, id)| id)
            .collect();
        engine.in_bubble(None).restore_public(&public).await
    }
}

/// The first error of `answers`, if any.
fn first(answers: Vec<Result<(), Error>>) -> Result<(), Error> {
    answers.into_iter().collect()
}

/// The nodes of a directory that another does not share, and the entries they hold: see
/// [`Promotion::split`].
#[derive(Default)]
struct Split {
    /// The nodes of ours not shared, with their types and bytes, each after the node that
    /// points to it.
    nodes: Vec<(Hash, ObjectType, Vec<u8>)>,
    /// The entries of the nodes of ours not shared.
    ours: BTreeMap<Name, Entry>,
    /// The entries of the nodes of theirs not shared.
    theirs: BTreeMap<Name, Entry>,
}

impl<E: Env, O: ObjectBackend, M: MetaBackend> Promotion<'_, E, O, M> {
    /// Promotes the tree of the changeset of the stack `id`, against its parent's.
    async fn stacked(&mut self, id: ChangesetId) -> Result<(), Error> {
        let changeset = self.read_changeset(id).await?;
        let tree = self.from.tree_of(id).await?;
        let parent = match changeset.parents.first() {
            Some(parent) => self.tree_of_parent(*parent).await?,
            None => None,
        };
        self.current = Some(id);
        self.dir(tree, parent, None).await?;
        self.trees.insert(id, tree);
        Ok(())
    }

    /// The tree of `parent`, the parent of a changeset of the stack, if the permanent store
    /// holds it whole: the changeset promoted before it, or one on the ref. `None` if it
    /// holds no tree of it, and the walk then takes in the whole tree.
    async fn tree_of_parent(&self, parent: ChangesetId) -> Result<Option<TreeId>, Error> {
        if let Some(tree) = self.trees.get(&parent) {
            return Ok(Some(*tree));
        }
        match derived::<RootTree, _>(&self.store, parent).await {
            Ok(found) => Ok(found.map(|RootTree(tree)| tree)),
            Err(error) => Err(Error::derive(error)),
        }
    }

    /// The changeset `id`, read in the bubble, then in the permanent store: refused if it
    /// is a snapshot.
    async fn read_changeset(&self, id: ChangesetId) -> Result<Changeset, Error> {
        let bytes = self.read(id.hash()).await?.1;
        let changeset = Changeset::from_bytes(&bytes)
            .map_err(|error| undecodable(id.hash(), ObjectType::Changeset, error))?;
        if changeset.snapshot {
            return Err(Error::Refused(Refusal::Land(Box::new(
                LandRefusal::Snapshot { id },
            ))));
        }
        Ok(changeset)
    }

    /// Promotes the changeset `id` itself, its tree promoted: its nodes of file changes,
    /// the records of its tree and its graph, then it.
    async fn changeset(&mut self, id: ChangesetId) -> Result<(), Error> {
        if self.held(id.hash()).await? {
            return Ok(());
        }
        let (ty, bytes) = self.read(id.hash()).await?;
        let changeset =
            Changeset::from_bytes(&bytes).map_err(|error| undecodable(id.hash(), ty, error))?;
        if let FileChanges::Sharded(top) = changeset.file_changes {
            self.file_changes(top.hash()).await?;
        }
        let keys = vec![mapping_key::<RootTree>(id), mapping_key::<GraphRecord>(id)];
        let values = self.from.objects.records(&keys).await;
        let records = keys
            .into_iter()
            .zip(values.map_err(Error::objects)?)
            .filter_map(|(key, value)| Some((key, value?)));
        let writes = &mut self.writes;
        for (key, value) in records {
            writes.bytes += key.len() + value.len();
            writes.records.push((key, value));
        }
        writes.bytes += bytes.len();
        writes.changesets.push((id.hash(), ty, bytes));
        Ok(())
    }

    /// Promotes the nodes of file changes from `top` down.
    async fn file_changes(&mut self, top: Hash) -> Result<(), Error> {
        let mut nodes = Vec::new();
        let mut next = vec![top];
        while let Some(id) = next.pop() {
            let (ty, bytes) = self.read(id).await?;
            let node =
                FileChangeList::from_bytes(&bytes).map_err(|error| undecodable(id, ty, error))?;
            if let FileChangeList::Pointers { pointers, .. } = node {
                next.extend(pointers.iter().map(|pointer| pointer.node.hash()));
            }
            nodes.push((id, ty, bytes));
        }
        self.put_missing(nodes).await
    }

    /// Whether the permanent store holds the object `id`, in its public namespace.
    async fn held(&self, id: Hash) -> Result<bool, Error> {
        if self.written.contains(&id) {
            return Ok(true);
        }
        self.store.has(id).await.map_err(Error::objects)
    }

    /// The type and bytes of the object `id`, in the bubble's public part or the permanent
    /// store: damage if neither holds it, as a changeset landing names it.
    async fn read(&self, id: Hash) -> Result<(ObjectType, Vec<u8>), Error> {
        match self.from.objects.get(id).await {
            Ok(Some(found)) => Ok((found.ty, found.bytes)),
            Ok(None) => Err(missing(id)),
            Err(error) => Err(Error::objects(error)),
        }
    }

    /// Promotes the directory `tree` at `at` (the root for `None`), whose counterpart in
    /// the parent's tree, which the permanent store holds whole, is `theirs`: what differs
    /// below it, then its own nodes that the permanent store lacks.
    async fn dir(
        &mut self,
        tree: TreeId,
        theirs: Option<TreeId>,
        at: Option<RepoPath>,
    ) -> Result<(), Error> {
        if Some(tree) == theirs || self.done.contains(&tree) {
            return Ok(());
        }
        let split = self
            .split(tree.hash(), theirs.map(|tree| tree.hash()))
            .await?;
        let mut contents = Vec::new();
        for (name, entry) in split.ours {
            let other = split.theirs.get(&name);
            if other == Some(&entry) {
                continue;
            }
            let path = match &at {
                None => RepoPath::from(name),
                // A path in a tree is never too long: its changeset was checked.
                Some(at) => at.join(&name).map_err(|_| missing(tree.hash()))?,
            };
            match entry {
                Entry::Dir { tree: inner, .. } => {
                    let other = match other {
                        Some(Entry::Dir { tree, .. }) => Some(*tree),
                        _ => None,
                    };
                    Box::pin(self.dir(inner, other, Some(path))).await?;
                }
                Entry::File { content, .. } => contents.push((content, path)),
                Entry::Conflict { .. } => {
                    return Err(Error::Refused(Refusal::Conflicted {
                        changeset: self
                            .current
                            .unwrap_or_else(|| ChangesetId::from_hash(tree.hash())),
                        paths: vec![path],
                    }));
                }
            }
        }
        self.contents(contents).await?;
        self.put_missing(split.nodes).await?;
        self.done.insert(tree);
        if self.writes.full() {
            let engine = self.to.clone();
            Box::pin(std::mem::take(&mut self.writes).write(&engine)).await?;
        }
        Ok(())
    }

    /// The nodes of the directory `ours` that the directory `theirs` does not share, and the
    /// entries of the nodes of each not shared: read a level at a time, from the roots down,
    /// a node of one side met on the other at the same level left out of both. Two entries
    /// of a name differ only if they are in nodes left in.
    async fn split(&self, ours: Hash, theirs: Option<Hash>) -> Result<Split, Error> {
        let mut split = Split::default();
        let mut ours_next = vec![ours];
        let mut theirs_next: Vec<Hash> = theirs.into_iter().collect();
        while !ours_next.is_empty() || !theirs_next.is_empty() {
            let shared: BTreeSet<Hash> = ours_next
                .iter()
                .filter(|id| theirs_next.contains(id))
                .copied()
                .collect();
            ours_next.retain(|id| !shared.contains(id));
            theirs_next.retain(|id| !shared.contains(id));
            let mut ours_below = Vec::new();
            for id in std::mem::take(&mut ours_next) {
                let (ty, bytes) = self.read(id).await?;
                ours_below.extend(entries_of(id, ty, &bytes, &mut split.ours)?);
                split.nodes.push((id, ty, bytes));
            }
            let mut theirs_below = Vec::new();
            for id in std::mem::take(&mut theirs_next) {
                let (ty, bytes) = self.read(id).await?;
                theirs_below.extend(entries_of(id, ty, &bytes, &mut split.theirs)?);
            }
            ours_next = ours_below;
            theirs_next = theirs_below;
        }
        Ok(split)
    }

    /// Takes to write each of `nodes` that the permanent store lacks.
    async fn put_missing(&mut self, nodes: Vec<(Hash, ObjectType, Vec<u8>)>) -> Result<(), Error> {
        let nodes: Vec<_> = nodes
            .into_iter()
            .filter(|(id, ..)| !self.written.contains(id))
            .collect();
        if nodes.is_empty() {
            return Ok(());
        }
        let ids: Vec<Hash> = nodes.iter().map(|(id, ..)| *id).collect();
        let held = self.store.has_many_in(Namespace::PUBLIC, &ids).await;
        let held = held.map_err(Error::objects)?;
        let writes = &mut self.writes;
        for ((id, ty, bytes), held) in nodes.into_iter().zip(held) {
            if !held && !writes.nodes.contains_key(&id) {
                writes.bytes += bytes.len();
                writes.nodes.insert(id, (ty, bytes));
            }
        }
        Ok(())
    }

    /// Takes to write each of `contents` that the permanent store lacks, each to the
    /// namespace its path falls in, with its records: from the bubble's part of that
    /// namespace.
    async fn contents(&mut self, contents: Vec<(ContentId, RepoPath)>) -> Result<(), Error> {
        let mut by_space: BTreeMap<Namespace, BTreeSet<ContentId>> = BTreeMap::new();
        for (id, path) in contents {
            by_space
                .entry(self.regions.namespace_of(&path))
                .or_default()
                .insert(id);
        }
        for (ns, ids) in by_space {
            let ids: Vec<ContentId> = ids.into_iter().collect();
            for chunk in ids.chunks(CONTENTS_PER_PUT) {
                self.contents_in(&ns, chunk).await?;
            }
        }
        Ok(())
    }

    /// Takes to write each of `ids` that the permanent store lacks in `ns`, from the
    /// first bubble whose part of `ns` holds it, with what its records in `ns` hold.
    async fn contents_in(&mut self, ns: &Namespace, ids: &[ContentId]) -> Result<(), Error> {
        let written = |id: &ContentId| ns.is_public() && self.written.contains(&id.hash());
        let fresh: Vec<ContentId> = ids
            .iter()
            .filter(|&&id| !self.writes.taken.contains(&(ns.clone(), id)) && !written(&id))
            .copied()
            .collect();
        if fresh.is_empty() {
            return Ok(());
        }
        let hashes: Vec<Hash> = fresh.iter().map(urd_types::id::Id::hash).collect();
        let held = self.store.has_many_in(ns, &hashes).await;
        let held = held.map_err(Error::objects)?;
        for (id, held) in fresh.into_iter().zip(held) {
            if held {
                continue;
            }
            let bytes = self.content_in_bubbles(ns, id).await?;
            self.writes.bytes += bytes.len();
            let put = ContentPut::read_in(&self.store, ns, bytes, None).await;
            self.writes.contents.push(put.map_err(Error::content)?);
            self.writes.taken.insert((ns.clone(), id));
        }
        Ok(())
    }
}

impl<E: Env, O: ObjectBackend, M: MetaBackend> Promotion<'_, E, O, M> {
    /// The bytes of the content `id`, from the first of the bubbles whose part of `ns`
    /// holds it: damage if none does, as a changeset landing names it.
    async fn content_in_bubbles(&self, ns: &Namespace, id: ContentId) -> Result<Vec<u8>, Error> {
        for bubble in &self.bubbles {
            match self.store.get_in(&ns.in_bubble(*bubble), id.hash()).await {
                Ok(Some(found)) => return Ok(found.bytes),
                Ok(None) | Err(StoreError::InTrash { .. }) => {}
                Err(error) => return Err(Error::objects(error)),
            }
        }
        Err(missing(id.hash()))
    }
}

/// Adds to `entries` the entries of the node `id` of type `ty`, whose bytes are `bytes`, of
/// a tree; gives the nodes it points to.
fn entries_of(
    id: Hash,
    ty: ObjectType,
    bytes: &[u8],
    entries: &mut BTreeMap<Name, Entry>,
) -> Result<Vec<Hash>, Error> {
    let pointers = match ty {
        ObjectType::Tree => match TreeRoot::from_bytes(bytes) {
            Ok(TreeRoot::Flat(tree)) => {
                entries.extend(tree.entries);
                return Ok(Vec::new());
            }
            Ok(TreeRoot::Sharded { pointers, .. }) => pointers,
            Err(error) => return Err(undecodable(id, ty, error)),
        },
        ObjectType::TreeShard => match TreeShard::from_bytes(bytes) {
            Ok(TreeShard::Entries(found)) => {
                entries.extend(found);
                return Ok(Vec::new());
            }
            Ok(TreeShard::Pointers { pointers, .. }) => pointers,
            Err(error) => return Err(undecodable(id, ty, error)),
        },
        _ => return Err(missing(id)),
    };
    Ok(pointers
        .iter()
        .map(|pointer| pointer.shard.hash())
        .collect())
}

/// The damage of the object `id` of type `ty`, whose bytes do not decode.
fn undecodable(id: Hash, ty: ObjectType, error: urd_types::object::ObjectError) -> Error {
    Error::damaged(Damage::Objects(StoreError::Undecodable { id, ty, error }))
}

/// The damage of an object a changeset landing names, which neither its bubble nor the
/// permanent store holds, or holds as another type than the tree's.
fn missing(id: Hash) -> Error {
    Error::damaged(Damage::Objects(StoreError::failed(MissingObject(id))))
}

/// An object a promotion found nowhere.
#[derive(Debug)]
struct MissingObject(Hash);

impl std::fmt::Display for MissingObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "object {} is named by a changeset landing, and neither its workspace's bubble \
             nor the permanent store holds it as it should",
            self.0
        )
    }
}

impl std::error::Error for MissingObject {}
