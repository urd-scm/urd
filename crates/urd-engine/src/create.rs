//! Creating changesets: each checked in order, its tree derived with the others of the batch,
//! all made known in order, then one transaction that moves the head. A put of changesets is
//! the same, without the head: the same code checks both.

use std::collections::{BTreeMap, BTreeSet};

use urd_derive::{
    ContentInfo, DeriveError, GraphRecord, RootTree, TreeBatch, What, derive, healed_info_in,
};
use urd_env::Env;
use urd_meta::{Cond, MetaBackend, Outcome, Txn, Write};
use urd_store::{Namespace, ObjectBackend, ObjectBackendExt, StoreError, StoreFetch};
use urd_types::agent::Agent;
use urd_types::changeset::{
    Changeset, FileChange, FileChanges, check_file_changes_async, file_changes_async,
};
use urd_types::conflict::Conflict;
use urd_types::frame::MAX_PAYLOAD_LEN;
use urd_types::id::{ChangesetId, ConflictId, ContentId, FileChangeListId, TreeId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::RepoPath;
use urd_types::shard::{FetchError, ReadError};
use urd_types::tree::Entry;

use crate::conflicted::{self, Marker, Why};
use crate::engine::{Engine, Known};
use crate::scope::Scoped;
use crate::state::{
    Cause, DIR_VALUE, Move, WorkspaceRecord, encode_workspace, log_prefix, workspace_key,
};
use crate::workspace::made_by;
use crate::{
    ChangesetRefusal, Created, Damage, Error, Refusal, RegionMap, Workspace, WorkspaceName,
};

/// Creates `changesets`, a batch neither empty nor too long, and moves the head of
/// `workspace` to the last of them if it is at version `expected`. See
/// [`RepoApi::create_changesets`](crate::RepoApi::create_changesets).
pub(crate) async fn create<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    workspace: &WorkspaceName,
    changesets: Vec<Vec<u8>>,
    expected: u64,
) -> Result<Created, Error> {
    // Each run boxed: its future is large, and inline it would be part of the future of
    // every call that creates, once for each place it is awaited.
    for _ in 1..ATTEMPTS {
        match Box::pin(create_once(engine, workspace, changesets.clone(), expected)).await {
            Err(Error::Refused(Refusal::ChangedDuringCall)) => {}
            done => return done,
        }
    }
    Box::pin(create_once(engine, workspace, changesets, expected)).await
}

/// Makes `changesets` known, and moves nothing, as [`create`] does. See
/// [`RepoApi::put_changesets`](crate::RepoApi::put_changesets).
pub(crate) async fn put<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    changesets: Vec<Vec<u8>>,
) -> Result<Vec<ChangesetId>, Error> {
    // Each run boxed, as in a creation.
    for _ in 1..ATTEMPTS {
        match Box::pin(put_once(engine, changesets.clone())).await {
            Err(Error::Refused(Refusal::ChangedDuringCall)) => {}
            done => return done,
        }
    }
    Box::pin(put_once(engine, changesets)).await
}

/// How many times a creation or a put runs, while the regions change under it: each run
/// checks the changesets against the regions it read, and makes them known only if those
/// are still the regions.
const ATTEMPTS: usize = 3;

/// One run of [`create`].
async fn create_once<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    workspace: &WorkspaceName,
    changesets: Vec<Vec<u8>>,
    expected: u64,
) -> Result<Created, Error> {
    let mut batch = Batch::new(engine).await?;
    // A workspace's changesets may hold conflicts.
    batch.allow_conflicts();
    let mut last = None;
    for (index, bytes) in changesets.into_iter().enumerate() {
        last = Some(batch.add(index, bytes).await?);
    }
    let Some(last) = last else {
        return Err(Error::Refused(Refusal::EmptyBatch));
    };
    batch.make_known().await?;
    let base = batch.first_parent;
    let moved = move_head(engine, workspace, last, base, expected).await;
    batch.after_head().await?;
    moved
}

/// One run of [`put`].
async fn put_once<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    changesets: Vec<Vec<u8>>,
) -> Result<Vec<ChangesetId>, Error> {
    let mut batch = Batch::new(engine).await?;
    let mut ids = Vec::with_capacity(changesets.len());
    for (index, bytes) in changesets.into_iter().enumerate() {
        ids.push(batch.add(index, bytes).await?);
    }
    batch.make_known().await?;
    // With a deliberate bug, what a creation does once its head moved.
    batch.after_head().await?;
    Ok(ids)
}

/// The most bytes of objects a batch holds, the changesets checked and the nodes of their
/// trees, before it makes them known and goes on: what bounds its memory.
const HELD_BYTES: usize = 16 << 20;

/// The changesets of a batch, as they are checked and made known.
pub(crate) struct Batch<'a, E, O, M> {
    engine: &'a Engine<E, O, M>,
    /// The changesets known so far: those of the batch checked, made known or waiting to
    /// be, and the parents found known.
    known: BTreeSet<ChangesetId>,
    /// The trees of the parents that copies were read from.
    trees: BTreeMap<ChangesetId, TreeId>,
    /// The trees of the changesets checked, derived together, with the objects of those
    /// changesets and of their trees, held until they are made known.
    derived: TreeBatch<'a, Scoped<O>>,
    /// The changesets checked and not made known yet, in order.
    waiting: Vec<ChangesetId>,
    /// With a deliberate bug, the changesets whose trees are derived after the head moves,
    /// with their places in the batch.
    late_trees: Vec<(usize, ChangesetId)>,
    /// With a deliberate bug, the changesets whose index entries are written after the head
    /// moves.
    late_index: Vec<ChangesetId>,
    /// The first parent of the first changeset of the batch, once it is decoded: the base
    /// of a workspace that the creation makes.
    first_parent: Option<ChangesetId>,
    /// The regions of the repository, read when the batch started: the changesets are
    /// checked against them.
    regions: RegionMap,
    /// The version of the regions: the changesets are made known only while they are at
    /// it.
    version: Option<u64>,
    /// Whether the repository withdrew public copies: the public contents of each
    /// changeset are then looked for among them.
    withdrawn: bool,
    /// The public contents of the changeset being checked, with their paths, to look for
    /// among the withdrawn copies.
    public: Vec<(RepoPath, ContentId)>,
    /// Whether the changesets added are made by the caller as it adds them, so that none is
    /// known yet: what a land rebases.
    made_now: bool,
    /// Whether the changesets may hold conflicts: those a workspace takes.
    conflicts: bool,
    /// The records of conflicts of the changesets met, as read or as checked: `None` for
    /// one that has none.
    markers: BTreeMap<ChangesetId, Option<Marker>>,
    /// The records of conflicts of the changesets waiting, written before they are known.
    marking: Vec<(ChangesetId, Marker)>,
    /// The paths of the conflicts of the tree of the changeset being checked, as its
    /// changes are checked, each with why the other side changed it: its first parent's,
    /// with their why, less those its changes take out or replace, and its own, with the
    /// why of [`given`](Self::given).
    conflict_paths: BTreeMap<RepoPath, Why>,
    /// Why the other side changed the paths of the conflicts that the changes of the
    /// changesets added make, where the caller knows it (see [`give_why`](Self::give_why)).
    given: BTreeMap<RepoPath, Why>,
}

/// The refusal of changeset `index` of the batch, whose id is `id`, for `why`.
fn refusal(index: usize, id: ChangesetId, why: ChangesetRefusal) -> Error {
    Error::Refused(Refusal::Changeset {
        index,
        id,
        why: Box::new(why),
    })
}

impl<'a, E: Env, O: ObjectBackend, M: MetaBackend> Batch<'a, E, O, M> {
    /// A batch of `engine`, with nothing known yet, checked against the regions as they
    /// are now.
    async fn new(engine: &'a Engine<E, O, M>) -> Result<Self, Error> {
        let (regions, version) = engine.read_regions().await?;
        Self::with_regions(engine, regions, version).await
    }

    /// A batch of `engine`, with nothing known yet, checked against `regions`, read at
    /// `version`: what a land checks each of its members against.
    pub(crate) async fn with_regions(
        engine: &'a Engine<E, O, M>,
        regions: RegionMap,
        version: Option<u64>,
    ) -> Result<Self, Error> {
        // Public copies are withdrawn only by a region, and made public again when it goes.
        let withdrawn = !regions.is_empty() && engine.any_withdrawn().await?;
        Ok(Self {
            engine,
            known: BTreeSet::new(),
            trees: BTreeMap::new(),
            derived: TreeBatch::new(&engine.objects),
            waiting: Vec::new(),
            late_trees: Vec::new(),
            late_index: Vec::new(),
            first_parent: None,
            regions,
            version,
            withdrawn,
            public: Vec::new(),
            made_now: false,
            conflicts: false,
            markers: BTreeMap::new(),
            marking: Vec::new(),
            conflict_paths: BTreeMap::new(),
            given: BTreeMap::new(),
        })
    }

    /// Says that the changesets added may hold conflicts: those of a workspace, which no
    /// ref takes.
    pub(crate) fn allow_conflicts(&mut self) {
        self.conflicts = true;
    }

    /// Says why the other side changed the paths of `given`, for the conflicts that the
    /// changes of the changesets added from now on make there: what their records keep (see
    /// [`conflicted`]). A conflict a changeset carries from its first parent keeps the
    /// parent's why instead.
    pub(crate) fn give_why(&mut self, given: BTreeMap<RepoPath, Why>) {
        self.given = given;
    }

    /// The records of conflicts of `parents`, each with its id, in their order: read once,
    /// then kept.
    async fn parent_markers(
        &mut self,
        parents: &[ChangesetId],
    ) -> Result<Vec<(ChangesetId, Option<Marker>)>, Error> {
        let mut markers = Vec::with_capacity(parents.len());
        for &parent in parents {
            let marker = if let Some(marker) = self.markers.get(&parent) {
                marker.clone()
            } else {
                let marker = conflicted::read(self.engine, parent).await?;
                self.markers.insert(parent, marker.clone());
                marker
            };
            markers.push((parent, marker));
        }
        Ok(markers)
    }

    /// Writes the records of conflicts of the changesets waiting: before they are known.
    async fn write_markers(&mut self) -> Result<(), Error> {
        for (id, marker) in std::mem::take(&mut self.marking) {
            conflicted::write(self.engine, id, &marker).await?;
        }
        Ok(())
    }

    /// Takes `id` as known, without looking: the head of the ref a land rebases onto, or a
    /// changeset another member of its round made and checked against the same regions,
    /// which the round's transaction makes known with the rest.
    pub(crate) fn assume_known(&mut self, id: ChangesetId) {
        self.known.insert(id);
    }

    /// Says that the changesets added are made by the caller as it adds them, so that none
    /// is known yet, and none is looked up: what a land rebases. Each is checked as a new
    /// one, as one stored without its index entry is.
    pub(crate) fn made_now(&mut self) {
        self.made_now = true;
    }

    /// Checks changeset `index` of the batch, whose bytes are `bytes`, and derives its tree
    /// with the others of the batch: it waits to be made known ([`make_known`]), as those
    /// before it. A changeset refused makes those before it known first, as if each had come
    /// alone.
    ///
    /// [`make_known`]: Self::make_known
    pub(crate) async fn add(&mut self, index: usize, bytes: Vec<u8>) -> Result<ChangesetId, Error> {
        match self.check(index, bytes).await {
            Err(Error::Refused(refusal)) => {
                self.make_known().await?;
                Err(Error::Refused(refusal))
            }
            checked => checked,
        }
    }

    /// Checks changeset `index` of the batch, whose bytes are `bytes`, and derives its tree
    /// in the batch, holding its object with those of its tree; or, known already, takes it
    /// as it is.
    async fn check(&mut self, index: usize, bytes: Vec<u8>) -> Result<ChangesetId, Error> {
        let engine = self.engine;
        let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
        let refuse = |why| refusal(index, id, why);
        // A `u32` fits in a `usize` on every platform Urd runs on.
        if bytes.len() > usize::try_from(MAX_PAYLOAD_LEN).unwrap_or(usize::MAX) {
            return Err(refuse(ChangesetRefusal::TooLong { len: bytes.len() }));
        }
        let changeset = Changeset::from_bytes(&bytes)
            .map_err(|error| refuse(ChangesetRefusal::Undecodable(error)))?;
        if index == 0 {
            self.first_parent = changeset.parents.first().copied();
        }

        // Known already: it passed every check when it was made known, and would again.
        if self.known.contains(&id) {
            return Ok(id);
        }
        if !self.made_now {
            match engine.known(id).await? {
                Known::Indexed => {
                    self.known.insert(id);
                    return Ok(id);
                }
                // Stored, without its entry: it was checked against regions that may have
                // changed since, so it is checked again, as a new one.
                Known::Unindexed | Known::No => {}
            }
        }

        for &parent in &changeset.parents {
            if self.known.contains(&parent) {
                continue;
            }
            match engine.known(parent).await? {
                Known::Indexed => {}
                // Its index entry is written before anything names it: so every ancestor
                // of a known changeset has its entry. One the regions now refuse is not
                // known.
                Known::Unindexed if engine.index(&[parent]).await? == [true] => {}
                Known::Unindexed | Known::No => {
                    return Err(refuse(ChangesetRefusal::UnknownParent(parent)));
                }
            }
            self.known.insert(parent);
        }

        if changeset.snapshot {
            return Err(refuse(ChangesetRefusal::Snapshot));
        }
        if let Some(provenance) = &changeset.provenance {
            Agent::from_provenance(provenance)
                .map_err(|error| refuse(ChangesetRefusal::BadProvenance(error)))?;
        }

        if let FileChanges::Sharded(top) = changeset.file_changes {
            check_file_changes_async(&changeset.parents, top, StoreFetch::new(&engine.objects))
                .await
                .map_err(|error| list_error(index, id, top, error))?;
        }

        let parents = self.parent_markers(&changeset.parents).await?;
        self.conflict_paths = match parents.first() {
            Some((_, Some(marker))) => marker.held(),
            _ => BTreeMap::new(),
        };
        self.check_files(index, id, &changeset).await?;
        let marker = Marker::of(std::mem::take(&mut self.conflict_paths), parents);

        if planted!(engine, HeadBeforeTree) {
            if let Some(marker) = &marker {
                conflicted::write(engine, id, marker).await?;
            }
            // Stored, with its graph record and its index entry, and its tree only once the
            // head moved.
            engine
                .objects
                .put(ObjectType::Changeset, id.hash(), bytes)
                .await
                .map_err(Error::objects)?;
            self.late_trees.push((index, id));
            derive::<GraphRecord, _>(&engine.objects, id)
                .await
                .map_err(Error::derive)?;
            engine.index(&[id]).await?;
            self.known.insert(id);
            return Ok(id);
        }

        // The tree, which may refuse the changes, derived in memory with those of the batch
        // before it. A changeset whose tree is refused is stored all the same, and stays
        // unknown, as harmless as contents that no changeset names.
        match self.derived.add(id, &changeset).await {
            Ok(_) => {}
            Err(DeriveError::Refused(why)) => {
                engine
                    .objects
                    .put(ObjectType::Changeset, id.hash(), bytes)
                    .await
                    .map_err(Error::objects)?;
                return Err(refusal(index, id, ChangesetRefusal::Tree(why)));
            }
            Err(error) => return Err(Error::derive(error)),
        }
        self.derived.hold(ObjectType::Changeset, id.hash(), bytes);
        if let Some(marker) = &marker {
            self.marking.push((id, marker.clone()));
        }
        self.markers.insert(id, marker);
        self.waiting.push(id);
        self.known.insert(id);
        if self.derived.held_bytes() >= HELD_BYTES {
            self.make_known().await?;
        }
        Ok(id)
    }

    /// Makes the changesets waiting known, in order: the objects of the changesets and of
    /// their trees written together, then the mappings of their trees one after the other;
    /// then, for each in turn, its graph record and its index entry, so that the entry of
    /// each is written before the next is known.
    pub(crate) async fn make_known(&mut self) -> Result<(), Error> {
        let engine = self.engine;
        self.derived.write().await.map_err(Error::derive)?;
        self.write_markers().await?;
        for id in std::mem::take(&mut self.waiting) {
            derive::<GraphRecord, _>(&engine.objects, id)
                .await
                .map_err(Error::derive)?;
            if planted!(engine, IndexAfterHead) {
                self.late_index.push(id);
            } else {
                engine.index_under(&[id], self.version).await?;
            }
        }
        Ok(())
    }

    /// Makes the changesets waiting known but for their index entries, which the caller
    /// writes in a transaction of its own, on the condition of the regions it read, before
    /// anything names them: the objects and the trees written as [`make_known`] writes them,
    /// then the graph record of each in turn. A land writes their entries with the move of
    /// its ref, so that one that loses its race leaves them unknown.
    ///
    /// [`make_known`]: Self::make_known
    pub(crate) async fn make_derived(&mut self) -> Result<(), Error> {
        let engine = self.engine;
        self.derived.write().await.map_err(Error::derive)?;
        self.write_markers().await?;
        for id in std::mem::take(&mut self.waiting) {
            derive::<GraphRecord, _>(&engine.objects, id)
                .await
                .map_err(Error::derive)?;
        }
        Ok(())
    }

    /// Checks the changed files of the changeset `id`, at `index` in the batch, in the
    /// order of their paths: each file's contents are there, of the size it states, and a
    /// copy's source is a file of the parent it names. The info of contents named by several
    /// files is read once.
    async fn check_files(
        &mut self,
        index: usize,
        id: ChangesetId,
        changeset: &Changeset,
    ) -> Result<(), Error> {
        let mut sizes = BTreeMap::new();
        match &changeset.file_changes {
            FileChanges::Inline(changes) => {
                for (path, change) in changes {
                    self.check_file(index, id, path, change, &mut sizes).await?;
                }
            }
            FileChanges::Sharded(top) => {
                let engine = self.engine;
                let mut changes = file_changes_async(*top, StoreFetch::new(&engine.objects));
                while let Some(next) = changes.next().await {
                    // The list was checked whole: what reading it finds now is damage.
                    let (path, change) = next.map_err(|error| match error {
                        FetchError::Fetch(error) => Error::objects(error),
                        FetchError::Read(error) => {
                            Error::damaged(Damage::ChangeList { top: *top, error })
                        }
                    })?;
                    self.check_file(index, id, &path, &change, &mut sizes)
                        .await?;
                }
            }
        }
        // A content whose public copy is withdrawn is missing there, unless put again.
        let public = std::mem::take(&mut self.public);
        let ids: Vec<ContentId> = public.iter().map(|(_, content)| *content).collect();
        for part in ids
            .chunks(crate::MAX_ITEMS)
            .zip(public.chunks(crate::MAX_ITEMS))
        {
            let (ids, files) = part;
            let Some(flags) = self.engine.withdrawn_of(ids, Some(&self.regions)).await? else {
                break;
            };
            if let Some(((path, content), _)) =
                files.iter().zip(flags).find(|(_, withdrawn)| *withdrawn)
            {
                return Err(refusal(
                    index,
                    id,
                    ChangesetRefusal::MissingContent {
                        path: path.clone(),
                        content: *content,
                    },
                ));
            }
        }
        Ok(())
    }

    /// Checks the change of `path`; `sizes` holds the lengths of the contents met so far,
    /// in the namespace each was found in.
    async fn check_file(
        &mut self,
        index: usize,
        id: ChangesetId,
        path: &RepoPath,
        change: &FileChange,
        sizes: &mut BTreeMap<(Namespace, ContentId), u64>,
    ) -> Result<(), Error> {
        if let Some(user) = self.engine.checked_user()
            && let Err(denied) = self.regions.may_change(user, path)
        {
            return Err(refusal(
                index,
                id,
                ChangesetRefusal::NotWriter {
                    path: path.clone(),
                    region: denied.id.clone(),
                },
            ));
        }
        if !self.conflict_paths.is_empty() {
            // A conflict of the first parent's tree at the path, or in the directory a file
            // written there replaces, is gone.
            let gone: Vec<RepoPath> = self
                .conflict_paths
                .range(path.clone()..)
                .map(|(other, _)| other)
                .take_while(|other| other.as_str().starts_with(path.as_str()))
                .filter(|other| *other == path || path.is_ancestor_of(other))
                .cloned()
                .collect();
            for other in gone {
                self.conflict_paths.remove(&other);
            }
        }
        let (content, size, copy_from) = match change {
            FileChange::Change {
                content,
                size,
                copy_from,
                ..
            } => (content, size, copy_from),
            FileChange::Delete => return Ok(()),
            FileChange::Conflict { conflict } => {
                return self.check_conflict(index, id, path, *conflict, sizes).await;
            }
        };
        self.check_content(index, id, path, *content, *size, sizes)
            .await?;
        let engine = self.engine;
        if let Some((from, parent)) = copy_from {
            // A parent waiting in the batch is made known first: its tree is read as any
            // known changeset's.
            if self.waiting.contains(parent) {
                self.make_known().await?;
            }
            let tree = if let Some(&tree) = self.trees.get(parent) {
                tree
            } else {
                let tree = engine.tree_of(*parent).await?;
                self.trees.insert(*parent, tree);
                tree
            };
            if !matches!(engine.lookup(tree, from).await?, Some(Entry::File { .. })) {
                return Err(refusal(
                    index,
                    id,
                    ChangesetRefusal::CopySource {
                        path: path.clone(),
                        from: from.clone(),
                        parent: *parent,
                    },
                ));
            }
        }
        Ok(())
    }

    /// Checks a file of `path` whose contents `content` are of `size`: they are there, in the
    /// namespace of the path, and of that length. `sizes` holds the lengths of the contents
    /// met so far, in the namespace each was found in.
    async fn check_content(
        &mut self,
        index: usize,
        id: ChangesetId,
        path: &RepoPath,
        content: ContentId,
        size: u64,
        sizes: &mut BTreeMap<(Namespace, ContentId), u64>,
    ) -> Result<(), Error> {
        let engine = self.engine;
        // The contents of a path in a region are there, and only there.
        let key = (self.regions.namespace_of(path), content);
        let actual = if let Some(&actual) = sizes.get(&key) {
            actual
        } else {
            // The length is in the info of the contents: they are read, once, only to heal
            // an info that is missing.
            let mut info = healed_info_in(&engine.objects, &key.0, content)
                .await
                .map_err(Error::content)?;
            if info.is_none()
                && let Namespace::Region(region) = &key.0
                && self.regions.is_copying(region)
            {
                info = copy_into(engine, &self.regions, region, content).await?;
            }
            let Some(info) = info else {
                return Err(refusal(
                    index,
                    id,
                    ChangesetRefusal::MissingContent {
                        path: path.clone(),
                        content,
                    },
                ));
            };
            if key.0.is_public() && self.withdrawn {
                self.public.push((path.clone(), content));
            }
            sizes.insert(key, info.size);
            info.size
        };
        if actual != size {
            return Err(refusal(
                index,
                id,
                ChangesetRefusal::WrongSize {
                    path: path.clone(),
                    content,
                    stated: size,
                    actual,
                },
            ));
        }
        Ok(())
    }

    /// Checks the conflict `conflict` at `path`, of changeset `id`, at `index` in the
    /// batch: a changeset of a workspace may hold one, whose object is in the namespace of
    /// the path, and the files it names there, as a file's contents are.
    async fn check_conflict(
        &mut self,
        index: usize,
        id: ChangesetId,
        path: &RepoPath,
        conflict: ConflictId,
        sizes: &mut BTreeMap<(Namespace, ContentId), u64>,
    ) -> Result<(), Error> {
        if !self.conflicts {
            return Err(refusal(
                index,
                id,
                ChangesetRefusal::Conflicted { path: path.clone() },
            ));
        }
        let ns = self.regions.namespace_of(path);
        let object = self
            .engine
            .objects
            .get_object_in::<Conflict>(&ns, conflict)
            .await
            .map_err(Error::objects)?;
        let Some(object) = object else {
            return Err(refusal(
                index,
                id,
                ChangesetRefusal::MissingConflict {
                    path: path.clone(),
                    conflict,
                },
            ));
        };
        let files = object.base.iter().chain(object.sides.iter().flatten());
        for file in files.copied().collect::<Vec<_>>() {
            self.check_content(index, id, path, file.content, file.size, sizes)
                .await?;
        }
        let why = self.given.get(path).cloned().unwrap_or_default();
        self.conflict_paths.insert(path.clone(), why);
        Ok(())
    }

    /// With a deliberate bug, what is left to do once the head moved.
    async fn after_head(&mut self) -> Result<(), Error> {
        let engine = self.engine;
        for (index, id) in std::mem::take(&mut self.late_trees) {
            derive_tree(engine, index, id).await?;
        }
        let late = std::mem::take(&mut self.late_index);
        if !late.is_empty() {
            engine.index(&late).await?;
        }
        Ok(())
    }
}

/// Whether the contents of each file that changeset `id` changes in a region are in the
/// region's namespace, as `regions` place them: what a creation checks of a changeset
/// against the regions, checked again for one stored without its index entry.
pub(crate) async fn contents_in_regions<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: ChangesetId,
    regions: &RegionMap,
) -> Result<bool, Error> {
    let changeset = match engine.objects.get_object::<Changeset>(id).await {
        Ok(Some(changeset)) => changeset,
        // A changeset with derived values is stored.
        Ok(None) => {
            return Err(Error::damaged(Damage::Derived(DeriveError::Missing {
                what: What::Changeset,
                id: id.hash(),
            })));
        }
        Err(error) => return Err(Error::objects(error)),
    };
    let held = |path: &RepoPath, change: &FileChange| match change {
        FileChange::Change { content, .. } => Some((regions.namespace_of(path), *content)),
        FileChange::Delete | FileChange::Conflict { .. } => None,
    };
    let mut wanted = Vec::new();
    match &changeset.file_changes {
        FileChanges::Inline(changes) => {
            wanted.extend(
                changes
                    .iter()
                    .filter_map(|(path, change)| held(path, change)),
            );
        }
        FileChanges::Sharded(top) => {
            let mut changes = file_changes_async(*top, StoreFetch::new(&engine.objects));
            while let Some(next) = changes.next().await {
                let (path, change) = next.map_err(|error| match error {
                    FetchError::Fetch(error) => Error::objects(error),
                    FetchError::Read(error) => {
                        Error::damaged(Damage::ChangeList { top: *top, error })
                    }
                })?;
                wanted.extend(held(&path, &change));
            }
        }
    }
    let mut public = Vec::new();
    for (ns, content) in wanted {
        let Namespace::Region(region) = &ns else {
            public.push(content);
            continue;
        };
        if engine
            .objects
            .has_in(&ns, content.hash())
            .await
            .map_err(Error::objects)?
        {
            continue;
        }
        if !regions.is_copying(region)
            || copy_into(engine, regions, region, content).await?.is_none()
        {
            return Ok(false);
        }
    }
    for part in public.chunks(crate::MAX_ITEMS) {
        match engine.withdrawn_of(part, Some(regions)).await? {
            None => break,
            Some(flags) if flags.contains(&true) => return Ok(false),
            Some(_) => {}
        }
    }
    Ok(true)
}

/// Copies `content` into the namespace of the region `region`, which is copying the history
/// of its folder (`regions` hold it), from where it copies it, for a changeset that names it
/// at a path of the folder: its info, or `None` if it is not there either. The copy may not
/// have reached it yet, or may never: it reads only the changesets known before.
async fn copy_into<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    region: &urd_store::RegionId,
    content: ContentId,
) -> Result<Option<ContentInfo>, Error> {
    let Some(bytes) = engine.copied_from_read(regions, region, content).await? else {
        return Ok(None);
    };
    let (_, info) = ContentInfo::of(&bytes);
    engine
        .put_all(&Namespace::Region(region.clone()), vec![(bytes, None)])
        .await?;
    Ok(Some(info))
}

/// Derives the tree of changeset `id`, at `index` in the batch.
async fn derive_tree<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    index: usize,
    id: ChangesetId,
) -> Result<TreeId, Error> {
    match derive::<RootTree, _>(&engine.objects, id).await {
        Ok(RootTree(tree)) => Ok(tree),
        Err(DeriveError::Refused(why)) => Err(refusal(index, id, ChangesetRefusal::Tree(why))),
        Err(error) => Err(Error::derive(error)),
    }
}

/// An error of the check of the sharded list `top` of changeset `id`, at `index` in the
/// batch: a node missing or out of place is the caller's fault; a node that the store gives
/// wrong is damage, since each was checked alone when it was put.
fn list_error(
    index: usize,
    id: ChangesetId,
    top: FileChangeListId,
    error: FetchError<StoreError>,
) -> Error {
    match error {
        FetchError::Fetch(error) => Error::objects(error),
        FetchError::Read(ReadError::Missing(hash)) => refusal(
            index,
            id,
            ChangesetRefusal::MissingNode(FileChangeListId::from_hash(hash)),
        ),
        FetchError::Read(error @ (ReadError::WrongHash(_) | ReadError::Object { .. })) => {
            Error::damaged(Damage::ChangeList { top, error })
        }
        FetchError::Read(error) => refusal(index, id, ChangesetRefusal::ChangeList(error)),
    }
}

/// Moves the head of `workspace` to `last`, if it is at version `expected` (absent, for
/// 0): one transaction that puts the workspace and appends the entry of the log. A
/// workspace it makes is the engine's user's, with `base` as its base; one it moves keeps
/// its owner, base and time of making.
async fn move_head<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    workspace: &WorkspaceName,
    last: ChangesetId,
    base: Option<ChangesetId>,
    expected: u64,
) -> Result<Created, Error> {
    let found = engine.read_record(workspace).await?;
    let now = found.as_ref().map(|(record, version)| Workspace {
        head: record.head,
        version: *version,
    });
    let at_expected = match now {
        None => expected == 0,
        Some(now) => expected != 0 && now.version == expected,
    };
    let there = matches!(now, Some(Workspace { head: Some(head), .. }) if head == last);
    let unconditional = planted!(engine, HeadWithoutCondition);
    if there || !(at_expected || unconditional) {
        return settled(now, last);
    }

    let key = workspace_key(workspace);
    let conditions = if unconditional {
        Vec::new()
    } else if expected == 0 {
        vec![Cond::Absent(key.clone())]
    } else {
        vec![Cond::VersionEq(key.clone(), expected)]
    };
    let millis = engine.millis();
    let (record, note) = match found {
        Some((record, _)) => (
            WorkspaceRecord {
                head: Some(last),
                moved: Some(millis),
                ..record
            },
            None,
        ),
        None => made_by(engine, workspace, Some(last), base, millis)?,
    };
    let entry = Move {
        before: now.and_then(|now| now.head),
        after: Some(last),
        millis,
        cause: Cause::Created,
        by: engine.actor().map(str::to_owned),
        previous: now.map(|now| now.version),
    };
    let head = Write::Put(key, encode_workspace(&record));
    let log = Write::Append {
        prefix: log_prefix(workspace),
        value: entry.encode(),
    };
    let outcome = if planted!(engine, LogApart) {
        let mut writes = vec![head];
        writes.extend(note.map(|note| Write::Put(note, DIR_VALUE.to_vec())));
        let outcome = engine
            .meta
            .txn(Txn::new(conditions, writes))
            .await
            .map_err(Error::meta)?;
        if let Outcome::Committed { .. } = outcome {
            engine
                .meta
                .txn(Txn::new(Vec::new(), vec![log]))
                .await
                .map_err(Error::meta)?;
        }
        outcome
    } else {
        let mut writes = vec![head];
        writes.extend(note.map(|note| Write::Put(note, DIR_VALUE.to_vec())));
        writes.push(log);
        engine
            .meta
            .txn(Txn::new(conditions, writes))
            .await
            .map_err(Error::meta)?
    };
    match outcome {
        Outcome::Committed { revision } => {
            engine.tell_move(workspace, revision, &entry);
            Ok(Created {
                head: last,
                version: revision,
            })
        }
        Outcome::Conflict { .. } => settled(engine.read_workspace(workspace).await?, last),
    }
}

/// The answer to a creation whose last changeset is `last`, when the workspace is `now` and
/// does not move: success if its head is `last` already, else the lost race.
fn settled(now: Option<Workspace>, last: ChangesetId) -> Result<Created, Error> {
    match now {
        Some(Workspace {
            head: Some(head),
            version,
        }) if head == last => Ok(Created { head, version }),
        now => Err(Error::Moved { now }),
    }
}
