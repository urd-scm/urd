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
use urd_store::{Namespace, ObjectBackend, ObjectBackendExt, RegionId, StoreFetch};
use urd_types::agent::Agent;
use urd_types::changeset::{Changeset, FileChangeList, Person};
use urd_types::id::{ChangesetId, ContentId, FileChangeListId, IdPrefix, TreeId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::{Name, RepoPath};
use urd_types::shard::FetchError;
use urd_types::tree::{self, Entry};

use crate::api::unknown_region;
use crate::bug::Breaks;
use crate::create::contents_in_regions;
use crate::join::join_all;
use crate::land::Landing;
use crate::scope::{Scope, Scoped};
use crate::state::{
    Cause, FORMAT, FORMAT_KEY, KNOWN_KEY, Move, REGIONS_KEY, WorkspaceRecord, decode_index,
    decode_regions, decode_workspace, encode_head, index_key, log_prefix, workspace_key,
};
use crate::{Applied, CommitFiles, Graft, Revert};
use crate::{
    ChangesPage, Created, Damage, Error, FilesPage, Found, FoundMapped, HistoryPage, Listing,
    LogEntry, LogPage, MAX_BATCH, MAX_CALL_BYTES, MAX_ITEMS, MAX_LISTING, MovesPage, OpenError,
    Ref, RefName, RefRules, RefsPage, Refusal, Region, RegionLogPage, RegionMap, RepoApi, SourceId,
    SourceIdPrefix, SourceName, Tag, TagChangesetsPage, TagsPage, Workspace, WorkspaceInfo,
    WorkspaceName, WorkspacesPage,
};
use crate::{
    KnownLimits, LandLimits, LandMember, LandMerger, LandOutcome, LandRequest, Landed, Lander,
    Learnt,
};
use urd_types::Hash;

/// How many times [`Engine::index`] checks changesets again and writes their entries while
/// the regions change under it.
const INDEX_ATTEMPTS: usize = 3;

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
    /// The store of objects, through the bubble of the workspace it acts in, if any.
    pub(crate) objects: Scoped<O>,
    pub(crate) meta: M,
    /// Git's ids of contents and of plain directories, shared by every question of git's
    /// tree of a changeset ([`RepoApi::git_tree`]).
    git_ids: GitIdCache,
    /// The user it acts for: who owns the workspaces it makes, and who moved what it moves.
    actor: Option<Arc<str>>,
    /// Whether its user may write the repository, which its attestations record.
    writes: bool,
    /// Whether it checks that its user may read and write each region it reads and writes.
    checked: bool,
    /// What it calls once it declared a region whose folder's history is to be copied: what
    /// runs the copies ([`Engine::copy_regions`]) is told so.
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    /// What it tells each move of a workspace, once its transaction committed: what feeds
    /// the watches of workspaces.
    told: Option<Told>,
    pub(crate) breaks: Breaks,
    /// Who commits what it lands, the bounds of a land, the merger and the lander.
    pub(crate) landing: Landing<E, O, M>,
    /// How many days a bubble stays in the trash before a sweep removes it.
    pub(crate) trash_days: u32,
    /// Whether a call that writes a workspace acts in it even when the engine acts in none
    /// ([`serving`](Engine::serving)).
    pub(crate) serves: bool,
}

/// What an engine tells each move of a workspace: see [`Engine::on_workspace_move`].
type Told = Arc<dyn Fn(&WorkspaceName, &LogEntry) + Send + Sync>;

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
            writes: self.writes,
            checked: self.checked,
            wake: self.wake.clone(),
            told: self.told.clone(),
            breaks: self.breaks,
            landing: self.landing.clone(),
            trash_days: self.trash_days,
            serves: self.serves,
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
            objects: Scoped::permanent(objects),
            meta,
            git_ids: GitIdCache::new(GIT_CACHE_BYTES),
            actor: None,
            writes: true,
            checked: false,
            wake: None,
            told: None,
            breaks: Breaks::default(),
            landing: Landing::default(),
            trash_days: crate::bubbles::TRASH_DAYS,
            serves: false,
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

    /// The same engine, saying whether the user it acts for may write the repository: a
    /// server's engine for a caller says what the caller's token allows. The engine refuses
    /// nothing by it (a server refuses a reader's writes before they reach the engine); each
    /// attestation it makes records it ([`Attestation::writer`](crate::Attestation::writer)),
    /// so that only a writer's approval counts toward a ref's rule of approvals. An engine
    /// writes unless it is told otherwise: a repository in the caller's own process is
    /// theirs.
    #[must_use]
    pub fn writing(mut self, writes: bool) -> Self {
        self.writes = writes;
        self
    }

    /// Whether the user it acts for may write the repository, as
    /// [`writing`](Self::writing) said: `true` unless told otherwise.
    pub fn writes(&self) -> bool {
        self.writes
    }

    /// The same engine over the store of objects `objects`, in place of its own: what a
    /// round of lands reads and writes through (see [`crate::land`]), a store that reads
    /// through the round's scope, `round`. It sees the bubbles that scope reads (see
    /// [`Scoped::over`]). It acts for the same user, with the same rights, and commits as
    /// this one does; it hands no land to a lander.
    pub(crate) fn over<P: ObjectBackend>(&self, objects: P, round: Scope) -> Engine<E, P, M> {
        Engine {
            env: self.env.clone(),
            objects: Scoped::over(objects, round),
            meta: self.meta.clone(),
            git_ids: self.git_ids.clone(),
            actor: self.actor.clone(),
            writes: self.writes,
            checked: self.checked,
            wake: self.wake.clone(),
            told: self.told.clone(),
            breaks: self.breaks,
            landing: Landing {
                committer: self.landing.committer.clone(),
                limits: self.landing.limits,
                merger: self.landing.merger.clone(),
                lander: None,
                kept: self.landing.kept.clone(),
                learning: self.landing.learning.clone(),
                flights: self.landing.flights.clone(),
            },
            trash_days: self.trash_days,
            serves: self.serves,
        }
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

    /// The same engine, acting for `user` as [`acting_for`](Self::acting_for) does, and
    /// checking that `user` may read and write the regions it reads and writes: a server's
    /// engine for a caller its token names (see [Regions](crate#regions)).
    ///
    /// - A read in a region's namespace needs `user` among the readers of the region and of
    ///   every region whose folder holds its folder ([`Refusal::NotReader`]); a put there,
    ///   among their writers ([`Refusal::NotWriter`]).
    /// - A changeset made known that changes a path needs `user` among the writers of every
    ///   region that holds the path, and of every region inside it
    ///   ([`ChangesetRefusal::NotWriter`](crate::ChangesetRefusal::NotWriter)).
    ///
    /// The map is public: listing the regions needs nothing. A repository with no region
    /// checks nothing more.
    #[must_use]
    pub fn checked_for(self, user: impl Into<String>) -> Self {
        let mut engine = self.acting_for(user);
        engine.checked = true;
        engine
    }

    /// Finishes each removal of a region that stopped before the region's namespace was
    /// dropped ([`RepoApi::remove_region`]): for each region whose namespace the store of
    /// objects holds and that the repository does not have, copies its contents where its
    /// files fall without it, as the log says where its folder was, then drops the
    /// namespace. Gives the regions dropped. A server runs it when it opens a repository.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if a store fails: what was done stays done, and running it again
    /// finishes.
    pub async fn finish_region_removals(&self) -> Result<Vec<RegionId>, Error> {
        crate::region_ops::finish(&self.in_bubble(None)).await
    }

    /// Runs the copy of the history of the folder of each region that is copying it, one
    /// region after the other, until none is: each copies the contents of every version of
    /// its folder's files, in every changeset the repository knows, into its namespace, then
    /// withdraws their public copies that no public path uses, then makes the region active.
    /// Gives the regions it made active. A server runs it in the background when it opens a
    /// repository, and again each time a region needs it ([`on_region_copy`](Self::on_region_copy)).
    ///
    /// Each copy goes on from where it stopped: what it did is kept as it goes, so a copy
    /// cut by a crash, a stop or a failure goes on at the next run. Two runs at once do no
    /// harm: one of them stops.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if a store fails: what was done stays done, and the next run goes
    /// on from there. [`Refusal::ChangedDuringCall`] if changesets kept being made known
    /// while the last step ran: the next run goes on.
    pub async fn copy_regions(&self) -> Result<Vec<RegionId>, Error> {
        // In the permanent store, whatever workspace this engine acts in.
        Box::pin(crate::region_copy::run_all(&self.in_bubble(None))).await
    }

    /// The same engine, calling `wake` each time it declares a region over a folder with
    /// files in history, whose copy then waits to run ([`copy_regions`](Self::copy_regions)).
    /// Clones of it call it too, as those acting for a caller.
    #[must_use]
    pub fn on_region_copy(mut self, wake: impl Fn() + Send + Sync + 'static) -> Self {
        self.wake = Some(Arc::new(wake));
        self
    }

    /// The same engine, telling `tell` of each move of a workspace it makes, once the
    /// transaction of the move committed: the workspace's name and the entry of its log, as
    /// [`RepoApi::workspace_moves`] reads it. Every way a workspace moves tells it: a making,
    /// a creation of changesets, a restore, a deletion, a land. A move that lost its race
    /// tells nothing. Clones of it tell too, as those acting for a caller.
    ///
    /// The moves of one workspace are told about in the order of their versions, but for
    /// moves that commit at nearly the same time, which another task may tell first: a
    /// reader of them that needs each version reads those it missed with
    /// [`RepoApi::workspace_moves`]. Over a store that defers durability, a move is told
    /// once applied, before a barrier makes it durable: what shows it waits for that.
    ///
    /// `tell` is called on the task that moved the workspace, and must not wait.
    #[must_use]
    pub fn on_workspace_move(
        mut self,
        tell: impl Fn(&WorkspaceName, &LogEntry) + Send + Sync + 'static,
    ) -> Self {
        self.told = Some(Arc::new(tell));
        self
    }

    /// Tells what [`on_workspace_move`](Self::on_workspace_move) gave of the move `moved` of
    /// the workspace `name`, which made version `version`.
    pub(crate) fn tell_move(&self, name: &WorkspaceName, version: u64, moved: &Move) {
        if let Some(told) = &self.told {
            told(
                name,
                &LogEntry {
                    version,
                    moved: moved.clone(),
                },
            );
        }
    }

    /// Tells each of `moves`, the moves of workspaces one transaction made, which made
    /// version `version`, as [`tell_move`](Self::tell_move) does.
    pub(crate) fn tell_moves(&self, version: u64, moves: &[(WorkspaceName, Move)]) {
        for (name, moved) in moves {
            self.tell_move(name, version, moved);
        }
    }

    /// The same engine, committing what it lands as `committer`: a server's identity,
    /// which its configuration names. An engine told none commits as
    /// [`default_committer`](crate::land::default_committer).
    ///
    /// The same identity commits the changesets the engine makes for others, as a graft
    /// keeps its author and is committed by the repository ([`RepoApi::graft`]).
    #[must_use]
    pub fn with_committer(mut self, committer: Person) -> Self {
        self.landing.committer = committer;
        self
    }

    /// Who commits the changesets it lands, and those it makes for others
    /// ([`with_committer`](Self::with_committer)).
    pub fn committer(&self) -> &Person {
        &self.landing.committer
    }

    /// The same engine, landing only stacks within `limits`.
    #[must_use]
    pub fn with_land_limits(mut self, limits: LandLimits) -> Self {
        self.landing.limits = limits;
        self
    }

    /// The same engine, merging each file that a stack and the ref both changed, with the
    /// syntax-tree merge that `merger` gives for each land, before it refuses a land: see
    /// [`land`](crate::land). An engine given none merges nothing: each such file is a
    /// conflict.
    #[must_use]
    pub fn with_merger(mut self, merger: Arc<dyn LandMerger>) -> Self {
        self.landing.merger = Some(merger);
        self
    }

    /// The same engine, handing each land to `lander`, which lands them in batches
    /// ([`land_batch`](Self::land_batch)). An engine given none lands each request alone.
    /// Clones of it, as those acting for a caller, hand theirs too.
    #[must_use]
    pub fn with_lander(mut self, lander: Arc<dyn Lander<E, O, M>>) -> Self {
        self.landing.lander = Some(lander);
        self
    }

    /// The same engine, remembering the conflicts of refused lands and keeping the
    /// resolutions it learns within `limits`, in place of [`KnownLimits::default`]: see
    /// [`learn`](Self::learn).
    #[must_use]
    pub fn with_known_limits(mut self, limits: KnownLimits) -> Self {
        self.landing.learning.limits = limits;
        self
    }

    /// The same engine, calling `wake` each time a land leaves something to learn
    /// ([`learn`](Self::learn)), once its transaction committed. Clones of it call it too,
    /// as those acting for a caller, and share what waits.
    #[must_use]
    pub fn on_learn(mut self, wake: impl Fn() + Send + Sync + 'static) -> Self {
        self.landing.learning.on_learn(Arc::new(wake));
        self
    }

    /// Learns from the lands that wait, for at most [`LEARN_TIME`](crate::LEARN_TIME): what
    /// a server runs in the background, each time [`on_learn`](Self::on_learn) tells it.
    ///
    /// An engine that merges ([`with_merger`](Self::with_merger)) remembers, for its
    /// workspace, each file a land was refused for, its merge having left conflicts in it;
    /// when that workspace lands those files settled onto the same ref, what took each
    /// conflict's place, where the landed file shows it for certain, becomes a resolution the
    /// ref keeps, and a later land onto that ref meeting the same conflict, in the same file,
    /// is settled by it, at step 5 of the ladder (see [`land`](crate::land)). Each land
    /// learned from is taken from what waits, learned or not: a store that fails loses it,
    /// and nothing else; each resolution is kept whole or not at all.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if a store fails, [`Error::Damaged`] if a value of the resolutions
    /// does not decode: the lands not reached wait for the next run.
    pub async fn learn(&self) -> Result<Learnt, Error> {
        Box::pin(crate::land::known::learn(self)).await
    }

    /// Lands `members`, requests onto the ref `onto`, in one transaction: each checked
    /// against the tip the members before it left, rebased onto it, and the ref moved once
    /// from its head to the last tip, with each member's log entry, workspace and land
    /// records. Gives each member its own answer, in their order: a member refused, or whose
    /// workspace moved, is answered so, and the others land without it; a member whose
    /// stack and the ref both changed a file, with an engine that merges, goes back to its
    /// caller to merge it outside the batch. A member back from that merge lands before the
    /// others ([`LandMember::came_back`]). What a [`Lander`] calls, with the members it took
    /// from its queue; this engine commits and bounds the lands, each member's engine checks
    /// its caller's rights.
    ///
    /// A member that lands onto another ref than `onto` is refused as one whose ref is
    /// not there.
    pub async fn land_batch(
        &self,
        onto: &RefName,
        members: Vec<LandMember<E, O, M>>,
    ) -> Vec<LandOutcome> {
        Box::pin(crate::land::land_batch(self, onto, members)).await
    }

    /// Tells what runs the copies that a region waits for one.
    pub(crate) fn wake_copies(&self) {
        if let Some(wake) = &self.wake {
            wake();
        }
    }

    /// The user whose access to regions it checks, if it checks it.
    pub(crate) fn checked_user(&self) -> Option<&str> {
        if self.checked { self.actor() } else { None }
    }

    /// The regions of the repository, with the version of their key: `None` while there
    /// was never a region.
    pub(crate) async fn read_regions(&self) -> Result<(RegionMap, Option<u64>), Error> {
        let read = self.meta.get(REGIONS_KEY).await.map_err(Error::meta)?;
        match read.value {
            None => Ok((RegionMap::new(), None)),
            Some(entry) => Ok((
                decode_regions(REGIONS_KEY, &entry.value)?,
                Some(entry.version),
            )),
        }
    }

    /// Refuses `ns` if it is the namespace of a region the repository does not have, or,
    /// for a checked engine, one its user may not read (or write, if `write`); gives the
    /// regions read for a region's namespace, and nothing for the public one.
    async fn check_namespace(
        &self,
        ns: &Namespace,
        write: bool,
    ) -> Result<Option<RegionMap>, Error> {
        let Some(region) = ns.region() else {
            return Ok(None);
        };
        let (regions, _) = self.read_regions().await?;
        if !regions.contains(region) {
            return Err(unknown_region(region));
        }
        let Some(user) = self.checked_user() else {
            return Ok(Some(regions));
        };
        let denied = if write {
            regions
                .may_write(user, region)
                .map_err(|denied| Refusal::NotWriter {
                    region: denied.id.clone(),
                })
        } else {
            regions
                .may_read(user, region)
                .map_err(|denied| Refusal::NotReader {
                    region: denied.id.clone(),
                })
        };
        denied.map_err(Error::Refused)?;
        Ok(Some(regions))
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

    /// The environment: its clock, and its threads that may block.
    pub(crate) fn env(&self) -> &E {
        &self.env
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

    /// Whether the repository knows changeset `id`, as this engine sees it: its index entry
    /// first, which is written only once a changeset is known; else its derived values, its
    /// tree and its graph record, which are written only once its object is stored.
    ///
    /// The entry of a changeset made in a workspace's bubble names the bubble: it is known
    /// only to an engine that reads the bubble (see [`Engine::sees_bubble`]), until a land
    /// promotes it and writes its entry anew, empty.
    pub(crate) async fn known(&self, id: ChangesetId) -> Result<Known, Error> {
        let key = index_key(id);
        let read = self.meta.get(&key).await.map_err(Error::meta)?;
        if let Some(entry) = read.value {
            let seen = match decode_index(&key, &entry.value)? {
                None => true,
                // Boxed: the way of a changeset of a bubble, which every call that names a
                // changeset would carry inline.
                Some(bubble) => Box::pin(self.sees_bubble(bubble, id)).await?,
            };
            return Ok(if seen { Known::Indexed } else { Known::No });
        }
        let tree = derived::<RootTree, _>(&self.objects, id)
            .await
            .map_err(Error::derive)?;
        if tree.is_none() {
            return Ok(Known::No);
        }
        let graph = derived::<GraphRecord, _>(&self.objects, id)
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
            Known::Unindexed => Ok(self.index(&[id]).await? == [true]),
            Known::No => Ok(false),
        }
    }

    /// Writes the index entries of `ids`, whose objects and derived values are stored but
    /// that have no entry (a creation stopped between the two, or lost a race to a change
    /// of the regions): each is checked again against the regions as they are now, which
    /// may have changed since it was checked. Gives whether each is known after: one whose
    /// contents are not where the regions want them stays without its entry, unknown.
    ///
    /// # Errors
    ///
    /// [`Refusal::ChangedDuringCall`] if the regions changed under each try.
    pub(crate) async fn index(&self, ids: &[ChangesetId]) -> Result<Vec<bool>, Error> {
        // Boxed: the check reads each changeset and its lists of changes, and runs only for
        // a changeset stored without its entry. Inline, its future would be part of that of
        // every call that names a changeset, which a deep stack pays for on each call.
        Box::pin(self.index_checked(ids)).await
    }

    /// What [`Engine::index`] does, its future unboxed.
    async fn index_checked(&self, ids: &[ChangesetId]) -> Result<Vec<bool>, Error> {
        for _ in 0..INDEX_ATTEMPTS {
            let (regions, version) = self.read_regions().await?;
            let mut passed = Vec::with_capacity(ids.len());
            for &id in ids {
                passed.push(regions.is_empty() || contents_in_regions(self, id, &regions).await?);
            }
            let indexed: Vec<ChangesetId> = ids
                .iter()
                .zip(&passed)
                .filter_map(|(&id, &passed)| passed.then_some(id))
                .collect();
            if indexed.is_empty() {
                return Ok(passed);
            }
            match self.index_under(&indexed, version).await {
                Err(Error::Refused(Refusal::ChangedDuringCall)) => {}
                done => return done.map(|()| passed),
            }
        }
        Err(Error::Refused(Refusal::ChangedDuringCall))
    }

    /// Writes the index entries of `ids`, which are known and were checked against the
    /// regions at `regions`, their version (`None`: there was never a region): one
    /// transaction, on the condition that the regions are still at that version, and on
    /// those of [`Engine::index_writes`]. It puts [`KNOWN_KEY`] too, whose version a new
    /// region is made on the condition of.
    ///
    /// # Errors
    ///
    /// [`Refusal::ChangedDuringCall`] if they are not: nothing is written.
    pub(crate) async fn index_under(
        &self,
        ids: &[ChangesetId],
        regions: Option<u64>,
    ) -> Result<(), Error> {
        let condition = match regions {
            None => Cond::Absent(REGIONS_KEY.to_vec()),
            Some(version) => Cond::VersionEq(REGIONS_KEY.to_vec(), version),
        };
        let (mut conds, mut writes) = self.index_writes(ids).await?;
        conds.insert(0, condition);
        writes.push(Write::Put(KNOWN_KEY.to_vec(), Vec::new()));
        match self
            .meta
            .txn(Txn::new(conds, writes))
            .await
            .map_err(Error::meta)?
        {
            Outcome::Committed { .. } => Ok(()),
            Outcome::Conflict { .. } => Err(Error::Refused(Refusal::ChangedDuringCall)),
        }
    }

    /// The version of [`KNOWN_KEY`]: it moves with every batch of changesets made known.
    /// `None` while none was.
    pub(crate) async fn known_generation(&self) -> Result<Option<u64>, Error> {
        let read = self.meta.get(KNOWN_KEY).await.map_err(Error::meta)?;
        Ok(read.value.map(|entry| entry.version))
    }

    /// The tree of changeset `id`, which is known.
    pub(crate) async fn tree_of(&self, id: ChangesetId) -> Result<TreeId, Error> {
        match derived::<RootTree, _>(&self.objects, id).await {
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
    pub(crate) async fn put_all(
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
        let ids: Vec<ContentId> = puts.iter().map(ContentPut::id).collect();
        // Whoever puts the bytes in the public namespace has them: a public copy withdrawn
        // is public again.
        if ns.is_public() {
            self.restore_public(&ids).await?;
        }
        Ok(ids)
    }
}

impl<E: Env, O: ObjectBackend, M: MetaBackend> RepoApi for Engine<E, O, M> {
    async fn has_contents(&self, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        self.has_contents_in(Namespace::PUBLIC, ids).await
    }

    async fn has_contents_in(&self, ns: &Namespace, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        check_ids(ids.len())?;
        let regions = self.check_namespace(ns, false).await?;
        let (Some(regions), Some(region)) = (regions, ns.region()) else {
            return self.public_has(ids).await;
        };
        let answers = join_all(ids.iter().map(|id| self.objects.has_in(ns, id.hash()))).await;
        let mut held = answers
            .into_iter()
            .map(|answer| answer.map_err(Error::objects))
            .collect::<Result<Vec<bool>, Error>>()?;
        if regions.is_copying(region) && held.iter().any(|&held| !held) {
            self.copied_from_has(&regions, region, ids, &mut held)
                .await?;
        }
        Ok(held)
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
        self.check_namespace(ns, true).await?;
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
        self.check_namespace(ns, true).await?;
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
        self.public_read(id).await
    }

    async fn read_content_in(
        &self,
        ns: &Namespace,
        id: ContentId,
    ) -> Result<Option<Vec<u8>>, Error> {
        let regions = self.check_namespace(ns, false).await?;
        let (Some(regions), Some(region)) = (regions, ns.region()) else {
            return self.public_read(id).await;
        };
        let read = self
            .objects
            .get_content_in(ns, id)
            .await
            .map_err(Error::objects)?;
        if read.is_none() && regions.is_copying(region) {
            return self.copied_from_read(&regions, region, id).await;
        }
        Ok(read)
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
        let regions = self.check_namespace(ns, false).await?;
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
        match (&regions, ns.region()) {
            (Some(regions), Some(region)) if regions.is_copying(region) => {
                for (&id, info) in ids.iter().zip(infos.iter_mut()) {
                    if info.is_none() {
                        *info = self.copied_from_info(regions, region, id).await?;
                    }
                }
            }
            (Some(_), Some(_)) => {}
            _ => {
                if infos.iter().any(Option::is_some) {
                    self.hide_withdrawn(ids, &mut infos, None).await?;
                }
            }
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
        let regions = self.check_namespace(ns, false).await?;
        let mut found = join_all(
            blobs
                .iter()
                .map(|&blob| blob_content_in(&self.objects, ns, blob)),
        )
        .await
        .into_iter()
        .map(|answer| answer.map_err(Error::content))
        .collect::<Result<Vec<_>, Error>>()?;
        match (&regions, ns.region()) {
            (Some(regions), Some(region)) if regions.is_copying(region) => {
                for (&blob, content) in blobs.iter().zip(found.iter_mut()) {
                    if content.is_none() {
                        *content = self.copied_from_blob(regions, region, blob).await?;
                    }
                }
            }
            (Some(_), Some(_)) => {}
            _ => {
                let contents: Vec<ContentId> = found.iter().flatten().copied().collect();
                if let Some(flags) = self.withdrawn_of(&contents, None).await? {
                    let mut flags = flags.into_iter();
                    for content in found.iter_mut().filter(|content| content.is_some()) {
                        if flags.next().unwrap_or(false) {
                            *content = None;
                        }
                    }
                }
            }
        }
        Ok(found)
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
        // Boxed, as each call that writes a workspace: it holds the engine of the
        // workspace, and reads why it is gone if it is.
        Box::pin(async move {
            let engine = self.for_workspace(workspace);
            let answer = crate::create::create(&engine, workspace, changesets, expected).await;
            self.or_dropped(workspace, answer).await
        })
        .await
    }

    async fn put_changesets(&self, changesets: Vec<Vec<u8>>) -> Result<Vec<ChangesetId>, Error> {
        check_batch(changesets.len())?;
        crate::create::put(self, changesets).await
    }

    fn caller(&self) -> impl Future<Output = Result<Option<String>, Error>> + Send {
        std::future::ready(Ok(self.actor().map(str::to_owned)))
    }

    async fn regions(&self) -> Result<RegionMap, Error> {
        crate::region_copy::with_progress(self, self.read_regions().await?.0).await
    }

    async fn withdrawn(&self, ids: &[ContentId]) -> Result<Option<Vec<bool>>, Error> {
        check_ids(ids.len())?;
        self.withdrawn_of(ids, None).await
    }

    async fn region_access(&self) -> Result<crate::RegionAccess, Error> {
        // Each region copying with how far it is, as `regions` gives them: a server lists
        // the regions from this.
        let map = self.regions().await?;
        Ok(crate::RegionAccess::of(map, self.checked_user()))
    }

    // A region's copies move what the permanent store holds: never into the bubble of the
    // workspace the caller acts in, whose objects stay there until they land.
    async fn set_region(&self, region: &Region) -> Result<Region, Error> {
        crate::region_ops::set(&self.in_bubble(None), region).await
    }

    async fn remove_region(&self, id: &RegionId) -> Result<(), Error> {
        crate::region_ops::remove(&self.in_bubble(None), id).await
    }

    async fn region_log(
        &self,
        region: Option<&RegionId>,
        after: Option<u64>,
        limit: usize,
    ) -> Result<RegionLogPage, Error> {
        crate::region_ops::log(self, region, after, limit).await
    }

    async fn make_workspace(
        &self,
        name: &WorkspaceName,
        base: Option<ChangesetId>,
        onto: Option<&RefName>,
    ) -> Result<WorkspaceInfo, Error> {
        crate::workspace::make(self, name, base, onto).await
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

    async fn workspace_moves(
        &self,
        name: &WorkspaceName,
        after: u64,
        limit: usize,
    ) -> Result<Option<MovesPage>, Error> {
        crate::workspace::moves(self, name, after, limit)
            .await
            .map(Some)
    }

    async fn restore_workspace(
        &self,
        name: &WorkspaceName,
        version: u64,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        Box::pin(async move {
            let answer = crate::workspace::restore(self, name, version, expected).await;
            self.or_dropped(name, answer).await
        })
        .await
    }

    async fn delete_workspace(&self, name: &WorkspaceName, expected: u64) -> Result<(), Error> {
        crate::workspace::delete(self, name, expected).await
    }

    async fn undelete_workspace(&self, name: &WorkspaceName) -> Result<WorkspaceInfo, Error> {
        crate::bubbles::undelete(self, name).await
    }

    async fn set_workspace_expiry(
        &self,
        name: &WorkspaceName,
        expires: Option<i64>,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        crate::bubbles::set_expiry(self, name, expires, expected).await
    }

    async fn set_workspace_onto(
        &self,
        name: &WorkspaceName,
        onto: Option<&RefName>,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        Box::pin(async move {
            let answer = crate::workspace::set_onto(self, name, onto, expected).await;
            self.or_dropped(name, answer).await
        })
        .await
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

    async fn set_ref_rules(
        &self,
        name: &RefName,
        rules: RefRules,
        expected: u64,
    ) -> Result<Ref, Error> {
        crate::refs::set_ref_rules(self, name, rules, expected).await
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
                Some(Entry::File { .. } | Entry::Conflict { .. }) | None => {
                    return Ok(Listing::default());
                }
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
        derive_with::<GitTree, _, GitIdCache>(&self.objects, at, &self.git_ids)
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

    async fn attest(
        &self,
        of: ChangesetId,
        about: crate::About,
        kind: &crate::AttestationKind,
        note: Option<&str>,
        expires: Option<i64>,
        agent: Option<&Agent>,
    ) -> Result<crate::Attestation, Error> {
        let said = (note, expires, agent);
        Box::pin(crate::attest::attest(self, of, about, kind, said)).await
    }

    async fn attestations(&self, of: ChangesetId) -> Result<crate::Attestations, Error> {
        Box::pin(crate::attest::attestations(self, of)).await
    }

    async fn revoke(
        &self,
        of: ChangesetId,
        about: crate::About,
        kind: &crate::AttestationKind,
        by: &str,
        agent: Option<&Agent>,
    ) -> Result<crate::Attestation, Error> {
        Box::pin(crate::attest::revoke(self, of, about, kind, (by, agent))).await
    }

    async fn attest_tree(
        &self,
        tree: TreeId,
        kind: &crate::AttestationKind,
        note: Option<&str>,
        expires: Option<i64>,
        agent: Option<&Agent>,
    ) -> Result<crate::Attestation, Error> {
        let said = (note, expires, agent);
        Box::pin(crate::attest::attest_tree(self, tree, kind, said)).await
    }

    async fn revoke_tree(
        &self,
        tree: TreeId,
        kind: &crate::AttestationKind,
        by: &str,
        agent: Option<&Agent>,
    ) -> Result<crate::Attestation, Error> {
        Box::pin(crate::attest::revoke_tree(self, tree, kind, (by, agent))).await
    }

    async fn attestation_log(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Result<crate::AttestationLogPage, Error> {
        crate::attest::log(self, after, limit).await
    }

    async fn land(&self, request: LandRequest) -> Result<Landed, Error> {
        Box::pin(async move {
            let name = request.workspace.clone();
            let answer = crate::land::land(self, request).await;
            self.or_dropped(&name, answer).await
        })
        .await
    }

    async fn commit_files(&self, call: CommitFiles) -> Result<crate::Committed, Error> {
        Box::pin(async move {
            let name = call.workspace.clone();
            let answer = crate::ops::commit_files(&self.for_workspace(&name), call).await;
            self.or_dropped(&name, answer).await
        })
        .await
    }

    async fn revert(&self, call: Revert) -> Result<Applied, Error> {
        Box::pin(async move {
            let name = call.workspace.clone();
            let answer = crate::ops::revert(&self.for_workspace(&name), call).await;
            self.or_dropped(&name, answer).await
        })
        .await
    }

    async fn graft(&self, call: Graft) -> Result<Applied, Error> {
        Box::pin(async move {
            let name = call.workspace.clone();
            let answer = crate::ops::graft(&self.for_workspace(&name), call).await;
            self.or_dropped(&name, answer).await
        })
        .await
    }

    async fn amend(&self, call: crate::Amend) -> Result<crate::Amended, Error> {
        Box::pin(async move {
            let name = call.workspace.clone();
            let answer = crate::amend::amend(&self.for_workspace(&name), call).await;
            self.or_dropped(&name, answer).await
        })
        .await
    }

    async fn sync(&self, call: crate::SyncRequest) -> Result<crate::Synced, Error> {
        Box::pin(async move {
            let name = call.workspace.clone();
            let answer = crate::land::sync::sync(&self.for_workspace(&name), call).await;
            self.or_dropped(&name, answer).await
        })
        .await
    }

    async fn read_conflict_in(
        &self,
        ns: &Namespace,
        id: urd_types::id::ConflictId,
    ) -> Result<Option<urd_types::conflict::Conflict>, Error> {
        self.check_namespace(ns, false).await?;
        self.objects
            .get_object_in(ns, id)
            .await
            .map_err(Error::objects)
    }

    async fn conflicts(&self, at: ChangesetId) -> Result<Vec<crate::ConflictAt>, Error> {
        crate::conflicted::conflicts(self, at).await
    }

    async fn change_versions(
        &self,
        change: urd_types::id::ChangeId,
        after: Option<u64>,
        limit: usize,
    ) -> Result<crate::VersionsPage, Error> {
        crate::amend::change_versions(self, change, after, limit).await
    }

    async fn set_attachment(
        &self,
        subject: &crate::AttachSubject,
        kind: &crate::AttachmentKind,
        name: &crate::AttachmentName,
        content: ContentId,
        expected: Option<u64>,
    ) -> Result<crate::Attachment, Error> {
        Box::pin(crate::attach::set(
            self, subject, kind, name, content, expected,
        ))
        .await
    }

    async fn attachment(
        &self,
        subject: &crate::AttachSubject,
        kind: &crate::AttachmentKind,
        name: &crate::AttachmentName,
    ) -> Result<Option<crate::Attachment>, Error> {
        crate::attach::get(self, subject, kind, name).await
    }

    async fn attachments(
        &self,
        subject: &crate::AttachSubject,
        kind: Option<&crate::AttachmentKind>,
    ) -> Result<Vec<crate::Attachment>, Error> {
        crate::attach::list(self, subject, kind).await
    }

    async fn remove_attachment(
        &self,
        subject: &crate::AttachSubject,
        kind: &crate::AttachmentKind,
        name: &crate::AttachmentName,
        expected: Option<u64>,
    ) -> Result<crate::Attachment, Error> {
        Box::pin(crate::attach::remove(self, subject, kind, name, expected)).await
    }

    async fn redact_attachment(
        &self,
        subject: &crate::AttachSubject,
        kind: &crate::AttachmentKind,
        name: &crate::AttachmentName,
        reason: &str,
    ) -> Result<crate::Redacted, Error> {
        Box::pin(crate::attach::redact(self, subject, kind, name, reason)).await
    }

    async fn attachment_log(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Result<crate::AttachmentLogPage, Error> {
        crate::attach::log(self, after, limit).await
    }

    async fn attachment_history(
        &self,
        subject: &crate::AttachSubject,
        kind: &crate::AttachmentKind,
        name: &crate::AttachmentName,
        before: Option<u64>,
        limit: usize,
    ) -> Result<crate::AttachmentHistoryPage, Error> {
        crate::attach::history(self, subject, kind, name, before, limit).await
    }

    async fn attachment_version(
        &self,
        subject: &crate::AttachSubject,
        kind: &crate::AttachmentKind,
        name: &crate::AttachmentName,
        version: u64,
    ) -> Result<crate::Attachment, Error> {
        crate::attach::version(self, subject, kind, name, version).await
    }
}
