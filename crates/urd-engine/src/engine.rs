//! The engine: the interface over two stores and a clock.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use urd_derive::{
    ContentError, ContentInfo, ContentPut, DeriveError, GitIdCache, GitTree, GraphRecord,
    NoGitTree, RootTree, What, blob_content_in, content_info_in, derive_with, derived,
    heal_info_in,
};
use urd_env::Env;
use urd_git::oid::Oid;
use urd_meta::{Cond, MetaBackend, Outcome, Txn, Write};
use urd_store::{Namespace, ObjectBackend, ObjectBackendExt, StoreFetch};
use urd_types::changeset::{Changeset, FileChangeList};
use urd_types::id::{ChangesetId, ContentId, FileChangeListId, IdPrefix, TreeId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::{Name, RepoPath};
use urd_types::shard::FetchError;
use urd_types::tree::{self, Entry};

use crate::api::unknown_region;
use crate::bug::Breaks;
use crate::join::join_all;
use crate::state::{
    Cause, FORMAT, FORMAT_KEY, INDEX_VALUE, Move, WorkspaceRecord, decode_workspace, encode_head,
    index_key, log_prefix, workspace_key,
};
use crate::{
    ChangesPage, Created, Damage, Error, FilesPage, Found, FoundMapped, HistoryPage, Listing,
    LogPage, MAX_BATCH, MAX_CALL_BYTES, MAX_ITEMS, MAX_LISTING, OpenError, Ref, RefName, RefRules,
    RefsPage, Refusal, RegionMap, RepoApi, SourceId, SourceIdPrefix, SourceName, Tag,
    TagChangesetsPage, TagsPage, Workspace, WorkspaceInfo, WorkspaceName, WorkspacesPage,
};
use urd_types::Hash;

/// The most bytes of an unknown format that [`OpenError::UnknownFormat`] carries.
const MAX_FOUND: usize = 64;

/// The bound of the cache of git's ids an engine holds unless it is given another
/// ([`Engine::with_git_cache`]): 64 MiB, a million facts.
pub const GIT_CACHE_BYTES: usize = 64 << 20;

/// The engine of a repository over a store of objects `O` and a metadata store `M`, with
/// the clock of `E`: the implementation of [`RepoApi`]. See the [crate
/// documentation](crate) for what it keeps where, and in which order.
///
/// Cheap to clone: clones share the stores, and the cache of git's ids. Between two calls
/// it keeps only that cache, of facts that never change and that the stores hold too, so
/// two engines over the same stores, in one process or two, are one repository.
pub struct Engine<E, O, M> {
    env: E,
    pub(crate) objects: O,
    pub(crate) meta: M,
    /// Git's ids of contents and of plain directories, shared by every question of git's
    /// tree of a changeset ([`RepoApi::git_tree`]).
    git_ids: GitIdCache,
    /// The user it acts for: who owns the workspaces it makes, and who moved what it moves.
    actor: Option<Arc<str>>,
    /// The regions of the repository: where the contents of each path are kept.
    pub(crate) regions: RegionMap,
    pub(crate) breaks: Breaks,
}

/// What [`Engine::init`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Initialised {
    /// The repository had no state: it has now, with the workspace
    /// [`default`](WorkspaceName::DEFAULT) and no history.
    Made,
    /// The repository had its state already: nothing changed.
    WasThere,
}

/// Whether the repository knows a changeset, and whether its index entry is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Known {
    /// Known, with its index entry.
    Indexed,
    /// Known, with no index entry yet: a creation stopped between the two.
    Unindexed,
    /// Not known.
    No,
}

impl<E: Clone, O: Clone, M: Clone> Clone for Engine<E, O, M> {
    fn clone(&self) -> Self {
        Self {
            env: self.env.clone(),
            objects: self.objects.clone(),
            meta: self.meta.clone(),
            git_ids: self.git_ids.clone(),
            actor: self.actor.clone(),
            regions: self.regions.clone(),
            breaks: self.breaks,
        }
    }
}

impl<E, O, M> fmt::Debug for Engine<E, O, M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Engine").finish_non_exhaustive()
    }
}

impl<E: Env, O: ObjectBackend, M: MetaBackend> Engine<E, O, M> {
    fn new(env: E, objects: O, meta: M) -> Self {
        Self {
            env,
            objects,
            meta,
            git_ids: GitIdCache::new(GIT_CACHE_BYTES),
            actor: None,
            regions: RegionMap::new(),
            breaks: Breaks::default(),
        }
    }

    /// The same engine, acting for `user`: the workspaces it makes are `user`'s, and each
    /// move of a workspace it makes says `user` made it. An engine acts for no one unless
    /// it is told: what it makes then has no owner, and its moves say no one.
    ///
    /// The engine does not check who may write what: a server checks a caller first, then
    /// hands the call to an engine acting for the caller; the command line acts for its
    /// configured user.
    #[must_use]
    pub fn acting_for(mut self, user: impl Into<String>) -> Self {
        self.actor = Some(Arc::from(user.into()));
        self
    }

    /// The user it acts for, if any.
    pub fn actor(&self) -> Option<&str> {
        self.actor.as_deref()
    }

    /// The same engine, with `cache` as its cache of git's ids, in place of one of
    /// [`GIT_CACHE_BYTES`]: of another bound, or shared with other engines (clones of a
    /// cache share it). The answers are the same whatever the cache holds; what it holds
    /// spares reads.
    #[must_use]
    pub fn with_git_cache(mut self, cache: GitIdCache) -> Self {
        self.git_ids = cache;
        self
    }

    /// The same engine, with `regions` as the regions of its repository: the contents of a
    /// path in a region are put, checked and read in the region's namespace (see
    /// [Regions](crate#regions)). An engine knows no region unless it is told: every path is
    /// public, and every call in a region's namespace is refused.
    #[must_use]
    pub fn with_regions(mut self, regions: RegionMap) -> Self {
        self.regions = regions;
        self
    }

    /// The regions of its repository.
    pub fn regions(&self) -> &RegionMap {
        &self.regions
    }

    /// The namespace the contents of the file at `path` are kept in: its region's, or the
    /// public one.
    pub fn namespace_of(&self, path: &RepoPath) -> Namespace {
        self.regions.namespace_of(path)
    }

    /// Refuses `ns` if it is the namespace of a region the repository does not have.
    fn check_namespace(&self, ns: &Namespace) -> Result<(), Error> {
        match ns.region() {
            Some(region) if !self.regions.contains(region) => Err(unknown_region(region)),
            _ => Ok(()),
        }
    }

    /// Makes the state of a repository in `meta`, if it has none, and gives the engine
    /// over it.
    ///
    /// One transaction: if [`FORMAT_KEY`] is absent, it writes the format, the workspace
    /// [`default`](WorkspaceName::DEFAULT) with no head, and the first entry of its log. Run
    /// again, it changes nothing and says the repository was there.
    ///
    /// # Errors
    ///
    /// [`OpenError::UnknownFormat`] if the state is there in another format;
    /// [`OpenError::Failed`] if the metadata store fails: then the state may or may not be
    /// made, and running `init` again is safe.
    pub async fn init(env: E, objects: O, meta: M) -> Result<(Self, Initialised), OpenError> {
        let engine = Self::new(env, objects, meta);
        let default = WorkspaceName::default_workspace();
        let made = Move {
            before: None,
            after: None,
            millis: engine.millis(),
            cause: Cause::Made,
            by: None,
            previous: None,
        };
        let txn = Txn::new(
            vec![Cond::Absent(FORMAT_KEY.to_vec())],
            vec![
                Write::Put(FORMAT_KEY.to_vec(), FORMAT.to_vec()),
                Write::Put(workspace_key(&default), encode_head(None)),
                Write::Append {
                    prefix: log_prefix(&default),
                    value: made.encode(),
                },
            ],
        );
        match engine.meta.txn(txn).await.map_err(OpenError::Failed)? {
            Outcome::Committed { .. } => Ok((engine, Initialised::Made)),
            Outcome::Conflict { .. } => {
                engine.check_format().await?;
                Ok((engine, Initialised::WasThere))
            }
        }
    }

    /// The engine over the state of a repository that [`init`](Self::init) made.
    ///
    /// # Errors
    ///
    /// [`OpenError::NotInitialised`] if `meta` holds no state of the engine;
    /// [`OpenError::UnknownFormat`] if it holds another format; [`OpenError::Failed`] if
    /// the metadata store fails.
    pub async fn open(env: E, objects: O, meta: M) -> Result<Self, OpenError> {
        let engine = Self::new(env, objects, meta);
        engine.check_format().await?;
        Ok(engine)
    }

    /// The same engine, with the deliberate bug `bug`.
    #[cfg(feature = "bugs")]
    #[must_use]
    pub fn with_bug(mut self, bug: crate::Bug) -> Self {
        self.breaks = Breaks::Rule(bug);
        self
    }

    async fn check_format(&self) -> Result<(), OpenError> {
        let read = self.meta.get(FORMAT_KEY).await.map_err(OpenError::Failed)?;
        match read.value {
            None => Err(OpenError::NotInitialised),
            Some(entry) if entry.value == FORMAT => Ok(()),
            Some(mut entry) => {
                entry.value.truncate(MAX_FOUND);
                Err(OpenError::UnknownFormat { found: entry.value })
            }
        }
    }

    /// The time, in milliseconds since the Unix epoch, as the environment's clock says.
    pub(crate) fn millis(&self) -> i64 {
        match self.env.now().duration_since(UNIX_EPOCH) {
            Ok(after) => i64::try_from(after.as_millis()).unwrap_or(i64::MAX),
            Err(before) => i64::try_from(before.duration().as_millis()).map_or(i64::MIN, |m| -m),
        }
    }

    /// The workspace `name`, read from the metadata store.
    pub(crate) async fn read_workspace(
        &self,
        name: &WorkspaceName,
    ) -> Result<Option<Workspace>, Error> {
        Ok(self
            .read_record(name)
            .await?
            .map(|(record, version)| Workspace {
                head: record.head,
                version,
            }))
    }

    /// The workspace `name` as its key holds it, with its version, read from the metadata
    /// store.
    pub(crate) async fn read_record(
        &self,
        name: &WorkspaceName,
    ) -> Result<Option<(WorkspaceRecord, u64)>, Error> {
        let key = workspace_key(name);
        let read = self.meta.get(&key).await.map_err(Error::meta)?;
        let Some(entry) = read.value else {
            return Ok(None);
        };
        Ok(Some((decode_workspace(&key, &entry.value)?, entry.version)))
    }

    /// Whether the repository knows changeset `id`: its index entry first, which is written
    /// only once a changeset is known; else its derived values, its tree and its graph
    /// record, which are written only once its object is stored.
    pub(crate) async fn known(&self, id: ChangesetId) -> Result<Known, Error> {
        let read = self.meta.get(&index_key(id)).await.map_err(Error::meta)?;
        if read.value.is_some() {
            return Ok(Known::Indexed);
        }
        let tree = derived::<RootTree, O>(&self.objects, id)
            .await
            .map_err(Error::derive)?;
        if tree.is_none() {
            return Ok(Known::No);
        }
        let graph = derived::<GraphRecord, O>(&self.objects, id)
            .await
            .map_err(Error::derive)?;
        Ok(if graph.is_some() {
            Known::Unindexed
        } else {
            Known::No
        })
    }

    /// Whether changeset `id` is known, writing its index entry if it has none (a creation
    /// stopped between the two): a ref, a tag and an entry of a map name only changesets
    /// with their entries, as a head does.
    pub(crate) async fn known_named(&self, id: ChangesetId) -> Result<bool, Error> {
        match self.known(id).await? {
            Known::Indexed => Ok(true),
            Known::Unindexed => {
                self.index(&[id]).await?;
                Ok(true)
            }
            Known::No => Ok(false),
        }
    }

    /// Writes the index entries of `ids`, which are known: one transaction.
    pub(crate) async fn index(&self, ids: &[ChangesetId]) -> Result<(), Error> {
        let writes = ids
            .iter()
            .map(|&id| Write::Put(index_key(id), INDEX_VALUE.to_vec()))
            .collect();
        self.meta
            .txn(Txn::new(Vec::new(), writes))
            .await
            .map_err(Error::meta)?;
        Ok(())
    }

    /// The tree of changeset `id`, which is known.
    pub(crate) async fn tree_of(&self, id: ChangesetId) -> Result<TreeId, Error> {
        match derived::<RootTree, O>(&self.objects, id).await {
            Ok(Some(RootTree(tree))) => Ok(tree),
            // A known changeset has its tree.
            Ok(None) => Err(Error::damaged(Damage::Derived(DeriveError::Missing {
                what: What::Mapping,
                id: id.hash(),
            }))),
            Err(error) => Err(Error::derive(error)),
        }
    }

    /// The entry at `path` in the tree `root`: one lookup per component.
    pub(crate) async fn lookup(
        &self,
        root: TreeId,
        path: &RepoPath,
    ) -> Result<Option<Entry>, Error> {
        let mut dir = root;
        let mut components = path.components().peekable();
        while let Some(name) = components.next() {
            let entry = tree::lookup_async(dir, name, StoreFetch::new(&self.objects))
                .await
                .map_err(|error| tree_error(dir, error))?;
            match (entry, components.peek()) {
                (entry, None) => return Ok(entry),
                (Some(Entry::Dir { tree, .. }), Some(_)) => dir = tree,
                (_, Some(_)) => return Ok(None),
            }
        }
        // A path has at least one component.
        Ok(None)
    }

    /// The tree of changeset `at`, which must be known.
    pub(crate) async fn tree_at(&self, at: ChangesetId) -> Result<TreeId, Error> {
        match self.known(at).await? {
            Known::Indexed | Known::Unindexed => self.tree_of(at).await,
            Known::No => Err(Error::Unknown(at)),
        }
    }

    /// The changeset `id` if it is known.
    pub(crate) async fn changeset(&self, id: ChangesetId) -> Result<Option<Changeset>, Error> {
        if self.known(id).await? == Known::No {
            return Ok(None);
        }
        match self.objects.get_object::<Changeset>(id).await {
            Ok(Some(changeset)) => Ok(Some(changeset)),
            // A known changeset is stored.
            Ok(None) => Err(Error::damaged(Damage::Derived(DeriveError::Missing {
                what: What::Changeset,
                id: id.hash(),
            }))),
            Err(error) => Err(Error::objects(error)),
        }
    }
}

impl<E: Env, O: ObjectBackend, M: MetaBackend> Engine<E, O, M> {
    /// A page of the entries of the stored directory `tree`, after `after`, of at most
    /// `limit` entries, cut to [`MAX_LISTING`].
    async fn listing(
        &self,
        tree: TreeId,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        let limit = limit.min(MAX_LISTING);
        let fetch = StoreFetch::new(&self.objects);
        let mut walk = match after {
            None => tree::entries_async(tree, fetch),
            Some(name) => tree::entries_after_async(tree, name, fetch),
        };
        let mut listing = Listing::default();
        while let Some(next) = walk.next().await {
            let (name, entry) = next.map_err(|error| tree_error(tree, error))?;
            if listing.entries.len() == limit {
                listing.more = true;
                break;
            }
            listing.entries.push((name, entry));
        }
        Ok(listing)
    }
}

/// An error of a reader of the tree whose root is `root`.
pub(crate) fn tree_error(root: TreeId, error: FetchError<urd_store::StoreError>) -> Error {
    match error {
        FetchError::Fetch(error) => Error::objects(error),
        FetchError::Read(error) => Error::damaged(Damage::Tree { root, error }),
    }
}

/// Refuses a call of `count` items of `bytes` bytes in all, past the bounds of a call.
fn check_call(count: usize, bytes: impl Iterator<Item = usize>) -> Result<(), Error> {
    if count > MAX_ITEMS {
        return Err(Error::Refused(Refusal::TooManyItems {
            count,
            max: MAX_ITEMS,
        }));
    }
    let bytes = bytes.fold(0_u64, |total, len| {
        total.saturating_add(u64::try_from(len).unwrap_or(u64::MAX))
    });
    if bytes > MAX_CALL_BYTES {
        return Err(Error::Refused(Refusal::TooManyBytes {
            bytes,
            max: MAX_CALL_BYTES,
        }));
    }
    Ok(())
}

/// The first error of the answers of one step of a put, in the order of the call.
fn first_error(answers: Vec<Result<(), ContentError>>) -> Result<(), Error> {
    answers
        .into_iter()
        .collect::<Result<(), _>>()
        .map_err(Error::content)
}

/// Refuses a batch of `count` changesets, empty or past [`MAX_BATCH`].
fn check_batch(count: usize) -> Result<(), Error> {
    if count == 0 {
        return Err(Error::Refused(Refusal::EmptyBatch));
    }
    if count > MAX_BATCH {
        return Err(Error::Refused(Refusal::TooManyItems {
            count,
            max: MAX_BATCH,
        }));
    }
    Ok(())
}

/// Refuses a list of `count` ids past [`MAX_ITEMS`].
pub(crate) fn check_ids(count: usize) -> Result<(), Error> {
    if count > MAX_ITEMS {
        return Err(Error::Refused(Refusal::TooManyItems {
            count,
            max: MAX_ITEMS,
        }));
    }
    Ok(())
}

impl<E: Env, O: ObjectBackend, M: MetaBackend> Engine<E, O, M> {
    /// Puts `contents`, each with a frame of it if one is given: the work of
    /// [`RepoApi::put_contents`] and [`RepoApi::put_framed_contents`], once their bounds are
    /// checked.
    async fn put_all(
        &self,
        ns: &Namespace,
        contents: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    ) -> Result<Vec<ContentId>, Error> {
        let objects = &self.objects;
        // What the records of each content hold, read at the same time.
        let read = join_all(
            contents
                .into_iter()
                .map(|(bytes, frame)| ContentPut::read_in(objects, ns, bytes, frame)),
        )
        .await;
        let mut puts = read
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .map_err(Error::content)?;
        // Every content, then every info, then every alias: each step joined over the call,
        // and started once the step before is durable for every content.
        if planted!(self, InfoBeforeObject) {
            first_error(join_all(puts.iter().map(|put| put.put_info(objects))).await)?;
            first_error(join_all(puts.iter_mut().map(|put| put.put_object(objects))).await)?;
        } else {
            first_error(join_all(puts.iter_mut().map(|put| put.put_object(objects))).await)?;
            first_error(join_all(puts.iter().map(|put| put.put_info(objects))).await)?;
        }
        // A content whose git id another content's alias holds is stored with its info, and
        // the put goes on: nothing in a repository needs the alias, only what reads from git
        // and what writes to it, which find the other content under that id.
        first_error(
            join_all(puts.iter().map(|put| async move {
                match put.put_alias(objects).await {
                    Err(ContentError::GitCollision { .. }) => Ok(()),
                    answer => answer,
                }
            }))
            .await,
        )?;
        Ok(puts.iter().map(ContentPut::id).collect())
    }
}

impl<E: Env, O: ObjectBackend, M: MetaBackend> RepoApi for Engine<E, O, M> {
    async fn has_contents(&self, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        self.has_contents_in(Namespace::PUBLIC, ids).await
    }

    async fn has_contents_in(&self, ns: &Namespace, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        check_ids(ids.len())?;
        self.check_namespace(ns)?;
        let answers = join_all(ids.iter().map(|id| self.objects.has_in(ns, id.hash()))).await;
        answers
            .into_iter()
            .map(|answer| answer.map_err(Error::objects))
            .collect()
    }

    async fn put_contents(&self, contents: Vec<Vec<u8>>) -> Result<Vec<ContentId>, Error> {
        self.put_contents_in(Namespace::PUBLIC, contents).await
    }

    async fn put_contents_in(
        &self,
        ns: &Namespace,
        contents: Vec<Vec<u8>>,
    ) -> Result<Vec<ContentId>, Error> {
        check_call(contents.len(), contents.iter().map(Vec::len))?;
        self.check_namespace(ns)?;
        self.put_all(
            ns,
            contents.into_iter().map(|bytes| (bytes, None)).collect(),
        )
        .await
    }

    async fn put_framed_contents(
        &self,
        contents: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<ContentId>, Error> {
        self.put_framed_contents_in(Namespace::PUBLIC, contents)
            .await
    }

    async fn put_framed_contents_in(
        &self,
        ns: &Namespace,
        contents: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<ContentId>, Error> {
        check_call(
            contents.len(),
            contents.iter().map(|(bytes, _)| bytes.len()),
        )?;
        self.check_namespace(ns)?;
        self.put_all(
            ns,
            contents
                .into_iter()
                .map(|(bytes, frame)| (bytes, Some(frame)))
                .collect(),
        )
        .await
    }

    async fn put_change_lists(&self, nodes: Vec<Vec<u8>>) -> Result<Vec<FileChangeListId>, Error> {
        check_call(nodes.len(), nodes.iter().map(Vec::len))?;
        for (index, bytes) in nodes.iter().enumerate() {
            if let Err(error) = FileChangeList::from_bytes(bytes) {
                return Err(Error::Refused(Refusal::NotAChangeList { index, error }));
            }
        }
        let answers = join_all(nodes.into_iter().map(|bytes| {
            let hash = ObjectType::FileChangeList.hash(&bytes);
            let put = self.objects.put(ObjectType::FileChangeList, hash, bytes);
            async move { put.await.map(|_| FileChangeListId::from_hash(hash)) }
        }))
        .await;
        answers
            .into_iter()
            .map(|answer| answer.map_err(Error::objects))
            .collect()
    }

    async fn read_content(&self, id: ContentId) -> Result<Option<Vec<u8>>, Error> {
        self.objects.get_content(id).await.map_err(Error::objects)
    }

    async fn read_content_in(
        &self,
        ns: &Namespace,
        id: ContentId,
    ) -> Result<Option<Vec<u8>>, Error> {
        self.check_namespace(ns)?;
        self.objects
            .get_content_in(ns, id)
            .await
            .map_err(Error::objects)
    }

    async fn content_infos(&self, ids: &[ContentId]) -> Result<Vec<Option<ContentInfo>>, Error> {
        self.content_infos_in(Namespace::PUBLIC, ids).await
    }

    async fn content_infos_in(
        &self,
        ns: &Namespace,
        ids: &[ContentId],
    ) -> Result<Vec<Option<ContentInfo>>, Error> {
        check_ids(ids.len())?;
        self.check_namespace(ns)?;
        let read = join_all(ids.iter().map(|&id| content_info_in(&self.objects, ns, id))).await;
        let mut healed = BTreeMap::new();
        let mut infos = Vec::with_capacity(ids.len());
        for (&id, info) in ids.iter().zip(read) {
            let mut info = info.map_err(Error::content)?;
            if info.is_none() {
                info = if let Some(&healed) = healed.get(&id) {
                    healed
                } else {
                    // Healed one at a time: a content is read whole, and a call holds at
                    // most one in memory, whatever their sizes.
                    let found = heal_info_in(&self.objects, ns, id)
                        .await
                        .map_err(Error::content)?;
                    healed.insert(id, found);
                    found
                };
            }
            infos.push(info);
        }
        Ok(infos)
    }

    async fn contents_of_git_blobs(&self, blobs: &[Oid]) -> Result<Vec<Option<ContentId>>, Error> {
        self.contents_of_git_blobs_in(Namespace::PUBLIC, blobs)
            .await
    }

    async fn contents_of_git_blobs_in(
        &self,
        ns: &Namespace,
        blobs: &[Oid],
    ) -> Result<Vec<Option<ContentId>>, Error> {
        check_ids(blobs.len())?;
        self.check_namespace(ns)?;
        join_all(
            blobs
                .iter()
                .map(|&blob| blob_content_in(&self.objects, ns, blob)),
        )
        .await
        .into_iter()
        .map(|answer| answer.map_err(Error::content))
        .collect()
    }

    async fn workspace(&self, name: &WorkspaceName) -> Result<Option<Workspace>, Error> {
        self.read_workspace(name).await
    }

    async fn create_changesets(
        &self,
        workspace: &WorkspaceName,
        changesets: Vec<Vec<u8>>,
        expected: u64,
    ) -> Result<Created, Error> {
        check_batch(changesets.len())?;
        crate::create::create(self, workspace, changesets, expected).await
    }

    async fn put_changesets(&self, changesets: Vec<Vec<u8>>) -> Result<Vec<ChangesetId>, Error> {
        check_batch(changesets.len())?;
        crate::create::put(self, changesets).await
    }

    fn caller(&self) -> impl Future<Output = Result<Option<String>, Error>> + Send {
        std::future::ready(Ok(self.actor().map(str::to_owned)))
    }

    async fn make_workspace(
        &self,
        name: &WorkspaceName,
        base: Option<ChangesetId>,
    ) -> Result<WorkspaceInfo, Error> {
        crate::workspace::make(self, name, base).await
    }

    async fn workspace_info(&self, name: &WorkspaceName) -> Result<Option<WorkspaceInfo>, Error> {
        Ok(self
            .read_record(name)
            .await?
            .map(|(record, version)| crate::workspace::info(record, version)))
    }

    async fn workspaces(
        &self,
        owner: Option<&str>,
        after: Option<&WorkspaceName>,
        limit: usize,
    ) -> Result<WorkspacesPage, Error> {
        crate::workspace::list(self, owner, after, limit).await
    }

    async fn workspace_log(
        &self,
        name: &WorkspaceName,
        before: Option<u64>,
        limit: usize,
    ) -> Result<LogPage, Error> {
        crate::workspace::log(self, name, before, limit).await
    }

    async fn restore_workspace(
        &self,
        name: &WorkspaceName,
        version: u64,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        crate::workspace::restore(self, name, version, expected).await
    }

    async fn delete_workspace(&self, name: &WorkspaceName, expected: u64) -> Result<(), Error> {
        crate::workspace::delete(self, name, expected).await
    }

    async fn reference(&self, name: &RefName) -> Result<Option<Ref>, Error> {
        crate::refs::reference(self, name).await
    }

    async fn refs(&self, after: Option<&RefName>, limit: usize) -> Result<RefsPage, Error> {
        crate::refs::refs(self, after, limit).await
    }

    async fn make_ref(
        &self,
        name: &RefName,
        head: ChangesetId,
        rules: RefRules,
    ) -> Result<Ref, Error> {
        crate::refs::make_ref(self, name, head, rules).await
    }

    async fn move_ref(&self, name: &RefName, to: ChangesetId, expected: u64) -> Result<Ref, Error> {
        crate::refs::move_ref(self, name, to, expected).await
    }

    async fn tag(&self, name: &RefName) -> Result<Option<Tag>, Error> {
        crate::refs::tag(self, name).await
    }

    async fn tags(&self, after: Option<&RefName>, limit: usize) -> Result<TagsPage, Error> {
        crate::refs::tags(self, after, limit).await
    }

    async fn tag_changesets(
        &self,
        after: Option<&RefName>,
        limit: usize,
    ) -> Result<TagChangesetsPage, Error> {
        crate::refs::tag_changesets(self, after, limit).await
    }

    async fn make_tag(&self, name: &RefName, tag: Tag) -> Result<(), Error> {
        crate::refs::make_tag(self, name, tag).await
    }

    async fn declare_source(&self, source: &SourceName, config: Hash) -> Result<(), Error> {
        crate::map::declare(self, source, config).await
    }

    async fn declaration(&self, source: &SourceName) -> Result<Option<Hash>, Error> {
        crate::map::declaration(self, source).await
    }

    async fn map_ids(
        &self,
        source: &SourceName,
        entries: Vec<(SourceId, ChangesetId)>,
    ) -> Result<(), Error> {
        crate::map::map_ids(self, source, entries).await
    }

    async fn mapped_ids(
        &self,
        source: &SourceName,
        ids: &[SourceId],
    ) -> Result<Vec<Option<ChangesetId>>, Error> {
        crate::map::mapped_ids(self, source, ids).await
    }

    async fn find_mapped_ids(
        &self,
        source: &SourceName,
        prefix: &SourceIdPrefix,
    ) -> Result<FoundMapped, Error> {
        crate::map::find_mapped_ids(self, source, prefix).await
    }

    async fn changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>, Error> {
        check_ids(ids.len())?;
        join_all(ids.iter().map(|&id| self.changeset(id)))
            .await
            .into_iter()
            .collect()
    }

    async fn entry(&self, at: ChangesetId, path: &RepoPath) -> Result<Option<Entry>, Error> {
        let root = self.tree_at(at).await?;
        self.lookup(root, path).await
    }

    async fn list_dir(
        &self,
        at: ChangesetId,
        dir: Option<&RepoPath>,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        let root = self.tree_at(at).await?;
        let tree = match dir {
            None => root,
            Some(dir) => match self.lookup(root, dir).await? {
                Some(Entry::Dir { tree, .. }) => tree,
                Some(Entry::File { .. }) | None => return Ok(Listing::default()),
            },
        };
        self.listing(tree, after, limit).await
    }

    async fn root_tree(&self, at: ChangesetId) -> Result<TreeId, Error> {
        self.tree_at(at).await
    }

    async fn git_tree(&self, at: ChangesetId) -> Result<Result<Oid, NoGitTree>, Error> {
        if self.known(at).await? == Known::No {
            return Err(Error::Unknown(at));
        }
        // A known changeset has its tree and its ancestors': its git tree derives without a
        // refusal, which would be damage.
        derive_with::<GitTree, O, GitIdCache>(&self.objects, at, &self.git_ids)
            .await
            .map(|value| value.id)
            .map_err(Error::derive)
    }

    async fn list_tree(
        &self,
        tree: TreeId,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        if !self
            .objects
            .has(tree.hash())
            .await
            .map_err(Error::objects)?
        {
            return Err(Error::Refused(Refusal::UnknownTree { tree }));
        }
        self.listing(tree, after, limit).await
    }

    async fn find_changesets(&self, prefix: &IdPrefix) -> Result<Found, Error> {
        crate::query::find_changesets(self, prefix).await
    }

    async fn history(
        &self,
        include: &[ChangesetId],
        exclude: &[ChangesetId],
        limit: usize,
    ) -> Result<HistoryPage, Error> {
        crate::query::history(self, include, exclude, limit).await
    }

    async fn is_ancestor(&self, ancestor: ChangesetId, of: ChangesetId) -> Result<bool, Error> {
        crate::query::is_ancestor(self, ancestor, of).await
    }

    async fn merge_bases(&self, a: ChangesetId, b: ChangesetId) -> Result<Vec<ChangesetId>, Error> {
        crate::query::merge_bases(self, a, b).await
    }

    async fn first_parent_ancestor(
        &self,
        of: ChangesetId,
        n: u64,
    ) -> Result<Option<ChangesetId>, Error> {
        crate::query::first_parent_ancestor(self, of, n).await
    }

    async fn file_changes(
        &self,
        of: ChangesetId,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<ChangesPage, Error> {
        crate::query::file_changes(self, of, after, limit).await
    }

    async fn changed_files(
        &self,
        from: Option<ChangesetId>,
        to: Option<ChangesetId>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<FilesPage, Error> {
        crate::query::changed_files(self, from, to, after, limit).await
    }
}
