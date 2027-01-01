//! Promotion: what a land copies out of the bubbles of the workspaces landing into the
//! permanent store, before the ref moves.
//!
//! The rule it keeps: every object reachable from a ref is in the permanent store, so that
//! dropping a bubble, and sweeping it, never takes away an object a ref names. A round of
//! lands promotes, for each member landing, before its transaction:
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
//! The walk reads; the writes come after it, in two steps, the second started once the
//! first is done:
//!
//! 1. **the objects**: the nodes of trees and of file changes, the contents, and the
//!    changesets, joined, so that a store that groups its writes syncs once for all;
//! 2. **the records**, in one call of [`ObjectBackend::set_records`], which makes them
//!    durable in their order: the infos of the contents, then the aliases of their git ids,
//!    each after its content's info, then the records of the trees and the graphs of the
//!    changesets, then, in a round, the records of what it made.
//!
//! Each record is durable only once every object of the first step is. A store that
//! answers each write once durable has the first step durable before the second starts. A
//! store that defers durability to a barrier syncs, at each barrier, the objects written
//! before it, then commits the records with the rest of its metadata. Over a group, each
//! transaction of records is an entry of the log, and the log syncs the objects written
//! before each durable write of its entries. So after a power cut at any point:
//!
//! - **during or after the objects**: any of them may be there, or none. Nothing names them
//!   yet, and no reader without a workspace's context knows a changeset by its object
//!   alone, which takes its records. A land sent again walks it all again.
//! - **during the records**: a part of them is there, each record before it in the call with
//!   it (a store may set them in several transactions, in order), and every object. A
//!   changeset with the records of its tree and its graph is known to a reader without a
//!   workspace's context once no index entry names its bubble, and then may be named by a
//!   ref ([`for_ref`]): its object, its tree and its contents are there, with their records.
//!   A content's alias is never there without its info, nor an info without its content.
//! - **after the records, before the ref's transaction**: all is there, and nothing names it
//!   but the records. The transaction writes the index entries and moves the ref.
//!
//! So a power cut leaves objects that nobody names, or records of what is there, never a
//! record that names, or makes known, what is missing; and no index entry says a changeset
//! is in the permanent store before its transaction, after all of it.
//!
//! An object alone proves nothing: it may be there without its records. So the walk takes
//! a changeset in the permanent store as promoted whole only with the records of its tree
//! and its graph there too, and then skips it; else it goes down the whole difference
//! again, and writes the changeset again with its records. A content is taken as there by
//! its info, and the alias of its git id is written again if it lacks it. A walk that holds
//! more than [`BATCH_BYTES`] writes what it holds, the two steps, before it goes on.
//!
//! A round walks the promotion of all its members first ([`Walk`]), then writes it in the
//! same two steps as what it made: the objects of both, then the records of both in one
//! call ([`records`]). So the lands of a round wait for the store twice, however many land:
//! over a group, the objects are synced once, by the log, before one entry of the log for
//! the records of the whole round, the promotion's and the round's, where a land alone with
//! nothing to promote writes its own records, if any.
//!
//! A changeset the round made, rebased, squashed or merged, the round writes to the
//! permanent store itself, with the promotion's objects: its tree names only what the
//! ref's tree, the promoted trees and the round's own merges hold. But the round reads the
//! bubbles of its members, and takes what it finds as there: what it makes that a bubble
//! holds already, the result of a merge a workspace made too, or a node of a tree a sync
//! made the same, it does not write. So once the objects are written, before any record,
//! the round checks the changesets it made as the promotion walks a stack's, their trees
//! read in the records it is to set, and copies from the bubbles what the permanent store
//! lacks ([`made`]): the objects then, the records with the others. It takes as there,
//! without a look, what the round and the promotion wrote to the public namespace, and the
//! contents the promotion found there with their records. Rarely does the check find
//! anything, and only then does the round wait for the store a third time.
//!
//! A walk in a round reads the bytes of the objects it walks first in what the round holds
//! in memory ([`Held`]), the objects it read and wrote, and the nodes of a level of two
//! trees at once; the check reads the trees of the changesets the round made in one read.
//! Whether the permanent store holds an object, a walk always asks the store, or knows it
//! written.
//!
//! A content is copied to the namespace its path falls in, as the round's regions say: a
//! region's content stays in its region. Contents are copied whole, as the store keeps no
//! object in parts. A snapshot, or a tree that holds a conflict, is refused: neither ever
//! lands, and neither leaves a workspace.

use std::collections::{BTreeMap, BTreeSet};

use urd_derive::{
    ContentInfo, Derived, GraphRecord, RecordError, RootTree, alias_key_in, derived, info_key_in,
    mapping_key,
};
use urd_env::Env;
use urd_git::oid::Oid;
use urd_meta::{MetaBackend, Txn, Write};
use urd_store::{BubbleId, Namespace, ObjectBackend, StoreError, Stored};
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

/// What a round of lands holds in memory of the objects it read or wrote: the bytes of an
/// object, if it holds them. An object is the same wherever it is found, so a walk reads
/// there first; whether the permanent store holds an object, it always asks the store.
pub(crate) type Held<'a> = &'a (dyn Fn(Hash) -> Option<Stored> + Send + Sync);

/// A record, its key and its value.
pub(crate) type Record = (Vec<u8>, Vec<u8>);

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
/// put its path in, in two steps of its own: see the [module documentation](self).
pub(crate) async fn promote<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    members: &[Member],
) -> Result<(), Error> {
    let mut walk = Walk::new(engine, regions, None);
    for member in members {
        Box::pin(walk.member(member)).await?;
    }
    Box::pin(walk.into_writes().write(engine)).await
}

/// The walk of the promotion of the members of a round of lands, one after the other, into
/// one set of writes, which the round makes in the same two steps as its own: so the
/// lands of a round share their waits for the store, however many land. See the
/// [module documentation](self).
pub(crate) struct Walk<'a, E, O, M>(Promotion<'a, E, O, M>);

impl<'a, E: Env, O: ObjectBackend, M: MetaBackend> Walk<'a, E, O, M> {
    /// Nothing walked yet, for a round of `engine` whose regions are `regions`, which holds
    /// what `held` says of the objects it read.
    pub(crate) fn new(
        engine: &Engine<E, O, M>,
        regions: &'a RegionMap,
        held: Option<Held<'a>>,
    ) -> Self {
        let to = engine.in_bubble(None);
        Self(Promotion {
            store: engine.objects.inner().clone(),
            from: to.clone(),
            to,
            held,
            regions,
            bubbles: Vec::new(),
            written: BTreeSet::new(),
            trees: BTreeMap::new(),
            ahead: BTreeMap::new(),
            done: BTreeSet::new(),
            current: None,
            writes: Writes::default(),
        })
    }

    /// Walks what `member` lands, out of its bubble.
    ///
    /// # Errors
    ///
    /// [`Error::Refused`] for a snapshot, or a tree that holds a conflict: the writes found
    /// for the members before it, and for part of it, stay to write, each whole below it,
    /// and nothing names them; the failures of reading.
    pub(crate) async fn member(&mut self, member: &Member) -> Result<(), Error> {
        let promotion = &mut self.0;
        promotion.from = promotion.to.in_bubble(Some(member.bubble));
        promotion.bubbles = vec![member.bubble];
        for &(stacked, landed) in &member.pairs {
            Box::pin(promotion.stacked(stacked)).await?;
            if landed == stacked {
                Box::pin(promotion.changeset(stacked)).await?;
            } else if !member.made.contains(&landed) && !promotion.whole(landed).await? {
                // Made before, out of this round, and kept in the bubble: whole.
                let tree = promotion.from.tree_of(landed).await?;
                promotion.current = Some(landed);
                Box::pin(promotion.dir(tree, None)).await?;
                Box::pin(promotion.changeset(landed)).await?;
            }
        }
        Ok(())
    }

    /// What the walk found to write.
    pub(crate) fn into_writes(self) -> Writes {
        self.0.writes
    }
}

/// What the permanent store lacks of each of `made`, in order, changesets a round of lands
/// made and wrote, from the bubbles `bubbles` it read: each changeset's tree where it
/// differs from its parent's, with its contents each in the namespace `regions` put its
/// path in, then the changeset itself, its nodes of file changes and its records. The
/// round writes them in the same two steps as its own, its objects before any record: see
/// the [module documentation](self). The objects of `written`, which the round wrote to the
/// permanent store's public namespace, are taken as there without a look.
///
/// Each parent is in the permanent store whole: the ref's head, or the changeset of `made`
/// before it, checked just before. The trees of `made` are read in `set`, the records the
/// round is to set, which hold them, not yet in the store. A round whose members have no
/// bubble reads none, and wrote all it made: nothing is checked.
pub(crate) async fn made<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    (bubbles, written, held): (Vec<BubbleId>, BTreeSet<Hash>, Held<'_>),
    (made, set): (&[ChangesetId], &[Record]),
) -> Result<Writes, Error> {
    if bubbles.is_empty() || made.is_empty() {
        return Ok(Writes::default());
    }
    let mut promotion = Promotion {
        store: engine.objects.inner().clone(),
        from: engine.in_round(bubbles.iter().copied()),
        to: engine.in_bubble(None),
        held: Some(held),
        regions,
        bubbles,
        written,
        trees: BTreeMap::new(),
        ahead: BTreeMap::new(),
        done: BTreeSet::new(),
        current: None,
        writes: Writes::default(),
    };
    promotion.trees_ahead(made, set).await?;
    for &id in made {
        Box::pin(promotion.stacked(id)).await?;
        Box::pin(promotion.changeset(id)).await?;
    }
    Ok(promotion.writes)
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
    /// What the round holds of the objects it read or wrote, read first.
    held: Option<Held<'a>>,
    regions: &'a RegionMap,
    /// The bubbles it copies contents from, in the order it looks in them.
    bubbles: Vec<BubbleId>,
    /// Objects the permanent store holds in its public namespace, known without a look.
    written: BTreeSet<Hash>,
    /// The tree of each changeset of the stack promoted.
    trees: BTreeMap<ChangesetId, TreeId>,
    /// The trees of changesets to walk, read ahead ([`Promotion::trees_ahead`]).
    ahead: BTreeMap<ChangesetId, TreeId>,
    /// The directories promoted whole.
    done: BTreeSet<TreeId>,
    /// The changeset whose tree it walks, which a conflict found names.
    current: Option<ChangesetId>,
    /// What the walk found to write, and writes after it.
    writes: Writes,
}

/// What a promotion writes to the permanent store, once its walk found it, in two steps,
/// the second started once the first is done: [`Writes::objects`], then
/// [`Writes::records`]. See the [module documentation](self).
#[derive(Default)]
pub(crate) struct Writes {
    /// The nodes of trees and of file changes, by id, with their types and bytes.
    nodes: BTreeMap<Hash, (ObjectType, Vec<u8>)>,
    /// The contents, each in the namespace of its path, read: their bytes, their records.
    contents: Vec<ContentPut>,
    /// The contents and the namespaces they go to, once each.
    taken: BTreeSet<(Namespace, ContentId)>,
    /// The contents of the public namespace the walk found there with their records, which
    /// it does not write.
    present: BTreeSet<ContentId>,
    /// The records of the trees and the graphs of the changesets.
    records: Vec<(Vec<u8>, Vec<u8>)>,
    /// The changesets, with their types and bytes.
    changesets: Vec<(Hash, ObjectType, Vec<u8>)>,
    /// The bytes held.
    bytes: usize,
}

impl Writes {
    /// The objects the public namespace of the permanent store holds once it is written:
    /// the nodes, contents and changesets it writes there, and the contents the walk found
    /// there with their records.
    pub(crate) fn public(&self) -> impl Iterator<Item = Hash> + '_ {
        let contents = self
            .taken
            .iter()
            .filter(|(ns, _)| ns.is_public())
            .map(|(_, id)| id)
            .chain(&self.present)
            .map(ContentId::hash);
        let changesets = self.changesets.iter().map(|(id, ..)| *id);
        self.nodes.keys().copied().chain(contents).chain(changesets)
    }

    /// Whether it holds enough to be written before the walk goes on.
    fn full(&self) -> bool {
        self.bytes > BATCH_BYTES
    }

    /// Writes what it holds to the permanent store of `engine`, in two steps, the second
    /// started once the first is done: the objects, then the records.
    async fn write<E: Env, O: ObjectBackend, M: MetaBackend>(
        mut self,
        engine: &Engine<E, O, M>,
    ) -> Result<(), Error> {
        self.objects(engine).await?;
        self.records(engine, Vec::new()).await
    }

    /// The first step: the nodes of trees and of file changes, the contents' objects and
    /// the changesets, to the permanent store of `engine`, joined.
    pub(crate) async fn objects<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
    ) -> Result<(), Error> {
        if planted!(engine, PromotedRecordsFirst) {
            return Ok(());
        }
        let store = engine.objects.inner();
        let mut objects: Vec<Step<'_>> = Vec::new();
        let nodes = std::mem::take(&mut self.nodes)
            .into_iter()
            .map(|(id, (ty, bytes))| (id, ty, bytes));
        let changesets = if planted!(engine, PromotedChangesetsLast) {
            Vec::new()
        } else {
            std::mem::take(&mut self.changesets)
        };
        for (id, ty, bytes) in nodes.chain(changesets) {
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
        first(join_all(objects).await)
    }

    /// The second step, once the first is done: its records, then `also`, in one call
    /// ([`records`]).
    pub(crate) async fn records<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
        also: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), Error> {
        records(engine, &mut [self], also).await
    }
}

/// The second step of the writes of `parts`, once the first of each is done: every record,
/// in one call that makes them durable in their order ([`ObjectBackend::set_records`]):
/// each content's info then the alias of its git id, then the records of the trees and the
/// graphs of the changesets, then `also`, the records of what a round made. So a changeset
/// is known by its records only once each content of its tree has its records too. Then
/// the public copies of the contents, withdrawn before, are public again.
pub(crate) async fn records<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    parts: &mut [&mut Writes],
    also: Vec<(Vec<u8>, Vec<u8>)>,
) -> Result<(), Error> {
    let mut changesets = Vec::new();
    let mut public = Vec::new();
    for part in parts.iter_mut() {
        changesets.append(&mut part.records);
        // Whoever puts the bytes in the public namespace has them, as a put of contents
        // does: a public copy withdrawn is public again.
        let taken = part.taken.iter().filter(|(ns, _)| ns.is_public());
        public.extend(taken.map(|&(_, id)| id));
    }
    let contents: Vec<&ContentPut> = parts.iter().flat_map(|part| &part.contents).collect();
    let infos = contents.iter().filter_map(|put| put.info_record());
    let aliases = contents.iter().filter_map(|put| put.alias_record());
    let records: Vec<(Vec<u8>, Vec<u8>)> =
        infos.chain(aliases).chain(changesets).chain(also).collect();
    set_in_order(engine.objects.inner(), records, &contents).await?;
    planted_after_records(engine, parts).await?;
    engine.in_bubble(None).restore_public(&public).await
}

/// The objects of `parts` that a deliberate bug left to write after the records: nothing
/// without one.
async fn planted_after_records<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    parts: &mut [&mut Writes],
) -> Result<(), Error> {
    if planted!(engine, PromotedRecordsFirst) {
        let mut engine = engine.clone();
        engine.breaks = crate::bug::Breaks::default();
        for part in parts.iter_mut() {
            part.objects(&engine).await?;
        }
    } else if planted!(engine, PromotedChangesetsLast) {
        let store = engine.objects.inner();
        for part in parts.iter_mut() {
            for (id, ty, bytes) in std::mem::take(&mut part.changesets) {
                store.put(ty, id, bytes).await.map_err(Error::objects)?;
            }
        }
    }
    Ok(())
}

/// Sets `records` in `store`, in their order, in one call while none conflicts: a
/// conflict on the alias of a content of `contents`, a git id another content holds, is no
/// failure, as a put of contents says, and the records after it are set in turn; one on
/// an info is [`ContentError::WrongInfo`], as a put of contents says; on another record,
/// the store's [`StoreError::RecordConflict`].
async fn set_in_order<O: ObjectBackend>(
    store: &O,
    mut records: Vec<(Vec<u8>, Vec<u8>)>,
    contents: &[&ContentPut],
) -> Result<(), Error> {
    while !records.is_empty() {
        let (key, existing) = match store.set_records(records.clone()).await {
            Ok(_) => return Ok(()),
            Err(StoreError::RecordConflict { key, existing }) => (key, existing),
            Err(error) => return Err(Error::objects(error)),
        };
        let conflict = contents
            .iter()
            .find_map(|put| put.conflict(&key, &existing));
        let at = records.iter().position(|(one, _)| *one == key);
        match (conflict, at) {
            // Every record before it is set, and none after: those go on.
            (Some(ContentError::GitCollision { .. }), Some(at)) => drop(records.drain(..=at)),
            (Some(error), _) => return Err(Error::content(error)),
            (None, _) => return Err(Error::objects(StoreError::RecordConflict { key, existing })),
        }
    }
    Ok(())
}

/// The first error of `answers`, if any.
fn first(answers: Vec<Result<(), Error>>) -> Result<(), Error> {
    answers.into_iter().collect()
}

/// A directory of a tree walked, its counterpart in the parent's tree if any, and its path
/// (`None` for the root).
type Dir = (TreeId, Option<TreeId>, Option<RepoPath>);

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
        let tree = match self.ahead.get(&id) {
            Some(tree) => *tree,
            None => self.from.tree_of(id).await?,
        };
        let parent = match changeset.parents.first() {
            Some(parent) => self.tree_of_parent(*parent).await?,
            None => None,
        };
        self.current = Some(id);
        self.dir(tree, parent).await?;
        self.trees.insert(id, tree);
        Ok(())
    }

    /// Reads the trees of `ids` for the walk to take them from there: those the round made,
    /// in `set`, the records it is to set, the others in one read of the records of the
    /// permanent store. One found in neither is read as the walk comes to it.
    async fn trees_ahead(
        &mut self,
        ids: &[ChangesetId],
        set: &[(Vec<u8>, Vec<u8>)],
    ) -> Result<(), Error> {
        let keys: BTreeMap<Vec<u8>, ChangesetId> = ids
            .iter()
            .map(|&id| (mapping_key::<RootTree>(id), id))
            .collect();
        for (key, value) in set {
            let tree = RootTree::from_bytes(value).filter(|_| keys.contains_key(key));
            if let (Some(RootTree(tree)), Some(&id)) = (tree, keys.get(key)) {
                self.ahead.insert(id, tree);
            }
        }
        let rest: Vec<ChangesetId> = ids
            .iter()
            .copied()
            .filter(|id| !self.ahead.contains_key(id))
            .collect();
        for chunk in rest.chunks(urd_store::MAX_RECORDS_READ) {
            let keys: Vec<Vec<u8>> = chunk
                .iter()
                .map(|&id| mapping_key::<RootTree>(id))
                .collect();
            let values = self.store.records(&keys).await.map_err(Error::objects)?;
            for (&id, value) in chunk.iter().zip(values) {
                if let Some(RootTree(tree)) = value.as_deref().and_then(RootTree::from_bytes) {
                    self.ahead.insert(id, tree);
                }
            }
        }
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
        if self.whole(id).await? {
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

    /// Whether the permanent store holds the changeset `id` promoted whole: it, with the
    /// records of its tree and its graph, which are durable only once its tree is. One the
    /// round wrote, with its records, is.
    async fn whole(&self, id: ChangesetId) -> Result<bool, Error> {
        if self.written.contains(&id.hash()) {
            return Ok(true);
        }
        if !self.store.has(id.hash()).await.map_err(Error::objects)? {
            return Ok(false);
        }
        let keys = [mapping_key::<RootTree>(id), mapping_key::<GraphRecord>(id)];
        let records = self.store.records(&keys).await.map_err(Error::objects)?;
        Ok(records.iter().all(Option::is_some))
    }

    /// The type and bytes of the object `id`, in the bubble's public part or the permanent
    /// store: damage if neither holds it, as a changeset landing names it.
    async fn read(&self, id: Hash) -> Result<(ObjectType, Vec<u8>), Error> {
        if let Some(found) = self.held.and_then(|held| held(id)) {
            return Ok((found.ty, found.bytes));
        }
        match self.from.objects.get(id).await {
            Ok(Some(found)) => Ok((found.ty, found.bytes)),
            Ok(None) => Err(missing(id)),
            Err(error) => Err(Error::objects(error)),
        }
    }

    /// Promotes the tree `tree`, whose counterpart in the parent's tree, which the
    /// permanent store holds whole, is `theirs`: what differs between them, a level of
    /// directories at a time, each directory of a level read at once; at each level, its
    /// nodes and the contents of its files that the permanent store lacks, in as few looks
    /// as they fit in.
    async fn dir(&mut self, tree: TreeId, theirs: Option<TreeId>) -> Result<(), Error> {
        let mut level: Vec<Dir> = vec![(tree, theirs, None)];
        let mut walked = Vec::new();
        while !level.is_empty() {
            level.retain(|(tree, theirs, _)| Some(*tree) != *theirs && !self.done.contains(tree));
            let splits = level
                .iter()
                .map(|(tree, theirs, _)| self.split(tree.hash(), theirs.map(|tree| tree.hash())));
            let splits = join_all(splits).await;
            let (mut next, mut contents, mut nodes) = (Vec::new(), Vec::new(), Vec::new());
            for ((tree, _, at), split) in level.into_iter().zip(splits) {
                let split = split?;
                self.differing(tree, at.as_ref(), &split, (&mut next, &mut contents))?;
                nodes.extend(split.nodes);
                walked.push(tree);
            }
            self.contents(contents).await?;
            for chunk in nodes.chunks(crate::MAX_ITEMS) {
                self.put_missing(chunk.to_vec()).await?;
            }
            self.write_if_full().await?;
            level = next;
        }
        // Whole once all below it is taken to write.
        self.done.extend(walked);
        Ok(())
    }

    /// Takes in `next` each directory of ours in `split`, the directory `tree` at `at` (the
    /// root for `None`), that differs from theirs, with theirs and its path, and in
    /// `contents` each file that does, with its path: refused if one is a conflict.
    fn differing(
        &self,
        tree: TreeId,
        at: Option<&RepoPath>,
        split: &Split,
        (next, contents): (&mut Vec<Dir>, &mut Vec<(ContentId, RepoPath)>),
    ) -> Result<(), Error> {
        for (name, entry) in &split.ours {
            let other = split.theirs.get(name);
            if other == Some(entry) {
                continue;
            }
            let path = match at {
                None => RepoPath::from(name.clone()),
                // A path in a tree is never too long: its changeset was checked.
                Some(at) => at.join(name).map_err(|_| missing(tree.hash()))?,
            };
            match entry {
                Entry::Dir { tree: inner, .. } => {
                    let other = match other {
                        Some(Entry::Dir { tree, .. }) => Some(*tree),
                        _ => None,
                    };
                    next.push((*inner, other, Some(path)));
                }
                Entry::File { content, .. } => contents.push((*content, path)),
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
        Ok(())
    }

    /// Writes what the walk took to write, if it holds enough to be written before the
    /// walk goes on ([`Writes::full`]).
    async fn write_if_full(&mut self) -> Result<(), Error> {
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
            // A level of both sides at once.
            let ours = std::mem::take(&mut ours_next);
            let theirs = std::mem::take(&mut theirs_next);
            let reads = join_all(ours.iter().chain(&theirs).map(|&id| self.read(id))).await;
            let mut reads = ours.iter().chain(&theirs).zip(reads);
            let mut ours_below = Vec::new();
            for (&id, read) in reads.by_ref().take(ours.len()) {
                let (ty, bytes) = read?;
                ours_below.extend(entries_of(id, ty, &bytes, &mut split.ours)?);
                split.nodes.push((id, ty, bytes));
            }
            let mut theirs_below = Vec::new();
            for (&id, read) in reads {
                let (ty, bytes) = read?;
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
                self.write_if_full().await?;
            }
        }
        Ok(())
    }

    /// Takes to write each of `ids` that the permanent store lacks in `ns`, from the
    /// first bubble whose part of `ns` holds it, with what its records in `ns` lack. One
    /// with its info there is stored ([`Promotion::stored`]).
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
        let keys: Vec<Vec<u8>> = fresh.iter().map(|&id| info_key_in(ns, id)).collect();
        let infos = self.store.records(&keys).await.map_err(Error::objects)?;
        let (mut stored, mut absent) = (Vec::new(), Vec::new());
        for ((id, key), info) in fresh.into_iter().zip(keys).zip(infos) {
            let Some(info) = info else {
                absent.push(id);
                continue;
            };
            let info = ContentInfo::decode(&key, &info).map_err(content_record)?;
            match info.git {
                Some(blob) => stored.push((id, blob)),
                None if ns.is_public() => {
                    self.writes.present.insert(id);
                }
                None => {}
            }
        }
        // Their bytes at once, from the bubbles; their infos are known absent.
        let found = join_all(absent.iter().map(|&id| self.content_in_bubbles(ns, id))).await;
        for bytes in found {
            let bytes = bytes?;
            let writes = &mut self.writes;
            writes.bytes += bytes.len();
            let put = ContentPut::absent_in(ns, bytes);
            writes.taken.insert((ns.clone(), put.id()));
            writes.contents.push(put);
        }
        self.stored(ns, stored).await
    }

    /// Takes to write again the alias of each of `stored`, a content with its info in `ns`
    /// and the id of its git blob, that lacks it there: a put stopped after the info
    /// leaves it so. Its bytes are read there, as the store holds the content.
    async fn stored(&mut self, ns: &Namespace, stored: Vec<(ContentId, Oid)>) -> Result<(), Error> {
        if stored.is_empty() {
            return Ok(());
        }
        let keys: Vec<Vec<u8>> = stored
            .iter()
            .map(|&(_, blob)| alias_key_in(ns, blob))
            .collect();
        let aliases = self.store.records(&keys).await.map_err(Error::objects)?;
        for ((id, _), alias) in stored.into_iter().zip(aliases) {
            if alias.is_some() {
                // Its own or another content's, which keeps it, as a put leaves it.
                if ns.is_public() {
                    self.writes.present.insert(id);
                }
                continue;
            }
            let found = self.store.get_in(ns, id.hash()).await;
            let bytes = found
                .map_err(Error::objects)?
                .ok_or_else(|| missing(id.hash()))?;
            self.take_content(ns, bytes.bytes).await?;
        }
        Ok(())
    }

    /// Takes to write the content `bytes` in `ns`, with what its records there lack.
    async fn take_content(&mut self, ns: &Namespace, bytes: Vec<u8>) -> Result<(), Error> {
        self.take_contents(ns, vec![bytes]).await
    }

    /// Takes to write each content of `all` in `ns`, with what its records there lack, read
    /// for all at once.
    async fn take_contents(&mut self, ns: &Namespace, all: Vec<Vec<u8>>) -> Result<(), Error> {
        let bytes: usize = all.iter().map(Vec::len).sum();
        let puts = all
            .into_iter()
            .map(|bytes| ContentPut::read_in(&self.store, ns, bytes, None));
        let puts = join_all(puts).await;
        self.writes.bytes += bytes;
        for put in puts {
            let put = put.map_err(Error::content)?;
            self.writes.taken.insert((ns.clone(), put.id()));
            self.writes.contents.push(put);
        }
        Ok(())
    }
}

/// The failure of a content's record that does not decode, read by a promotion.
fn content_record(error: RecordError) -> Error {
    Error::content(ContentError::Record(error))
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
