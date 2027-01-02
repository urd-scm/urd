//! A store node's engine: the local store a server keeps, one for each repository.
//!
//! A store node keeps each repository in a repository of `urd-local` ([`Local`]) of its own,
//! in `<root>/repos/<key>/`: the same segments, index and records as a single server keeps,
//! each namespace (the public one, regions, bubbles) in its own store of objects, as there.
//! A repository is made by the first write that names it; a read of one never made finds
//! nothing, and makes nothing.
//!
//! # When a write is durable
//!
//! Every write is answered once it is durable on the node's disk, never before, so that a
//! crash of the node, or of its machine, at any point loses nothing it answered:
//!
//! - **objects** ([`StoreNode::put`]): each frame is checked (it decodes, whole, and its
//!   object hashes to its id) and stored with [`ObjectBackend::put_frame_in`], which answers
//!   once its segment is synced. The frames of one request are stored at once, so that the
//!   segment store's group commit makes them durable with one sync;
//! - **records** ([`StoreNode::set_records`]): set in order, provisional or committed (see
//!   [`crate::held`]), many in each transaction, each transaction committed durably after
//!   the one before: after a crash, a record set has every record before it set;
//! - **hints**: a write of objects for another node (see [Hints](#hints)) is answered once
//!   both the objects and their hints are durable, the hints written after: a hint never
//!   names what the node lacks;
//! - the drops and removals of namespaces are those of [`Local`], each durable before its
//!   answer.
//!
//! A write that fails on the disk leaves the repository's store stopped, as `urd-local`'s
//! stores stop: the node closes it, and the next call opens it again, which finds what the
//! disk holds.
//!
//! # Hints
//!
//! A writer whose write of objects an owner could not take writes it to another node, with
//! a hint that names the owner (see [`crate::replicated`]). The node keeps the object in
//! the same namespace as its own, and the hint in the repository's metadata store, under
//! [`HINT_PREFIX`]: `hints/`, the owner's number (8 bytes, big-endian), `o`, the namespace
//! (below), the object's id (32 bytes); an empty value. Records never go to a node that
//! does not own them, so they have no hints; a hint of a record an older version wrote
//! (`r` in place of `o`) is deleted by the next handoff.
//!
//! A namespace is one byte, `0` for the public one, `1` for a region's, `2` for a bubble's
//! public part, `3` for a region's inside a bubble; then the bubble's id (16 bytes) if any,
//! then the region's id, its length first (1 byte), if any.
//!
//! [`hand_off`](StoreNode::hand_off) gives the hints back: for each owner that answers, it
//! writes to it what the hints name, read from the node's own stores, and deletes the hints
//! once the owner answered them durable. A crash between leaves the hints, and the next
//! handoff writes again what the owner may hold already: writes are idempotent. What a
//! hint names that the node no longer holds (a region dropped, a bubble removed) has nothing
//! to give back, and its hint is deleted. The node keeps its own copies: nothing is ever
//! removed from a store but a namespace whole.
//!
//! # Anti-entropy
//!
//! A node built [`with_entropy`](StoreNode::with_entropy) also keeps digests of what it
//! holds, runs rounds with its peers, and scrubs its stores (see [`crate::entropy`]). Its
//! writes then pass each repository's gate shared, which a drop of a namespace and a clean
//! close pass alone; each object stored marks its leaf of the digests stale, once durable;
//! and the copies it found damaged are neither served nor counted.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::Mutex;
use urd_env::{Env, Fs};
use urd_local::{Local, OpenError, Options};
use urd_meta::{KeyRange, MetaBackend, Txn, Write};
use urd_store::{
    BubbleId, MAX_RECORDS_READ, Namespace, ObjectBackend, Put, RegionId, SetOnce, StoreError,
};
use urd_types::Hash;
use urd_types::frame;
use urd_types::object::ObjectType;

use crate::RepoKey;
use crate::entropy::{Entropy, Keeper};
use crate::held::{self, Held, RepoRecords};
use crate::hints::{self, HINT_SCAN};
use crate::map::{ClusterMap, NodeId};
use crate::transport::Transport;

pub use crate::hints::HINT_PREFIX;

/// A repository open, with its provisional records.
type Opened<E> = (Local<E>, Arc<RepoRecords>);

/// The name of the folder of the repositories in a store node's root.
pub const REPOS_DIR: &str = "repos";

/// A store node's engine: see the [module documentation](self).
///
/// Cheap to clone: clones share the node.
pub struct StoreNode<E: Env> {
    inner: Arc<NodeInner<E>>,
}

impl<E: Env> Clone for StoreNode<E> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

struct NodeInner<E: Env> {
    env: E,
    id: NodeId,
    root: PathBuf,
    options: Options,
    /// The repositories open, by key, each with its provisional records. Opened under the
    /// lock, one at a time.
    repos: Mutex<BTreeMap<RepoKey, Opened<E>>>,
    /// The node's anti-entropy, if it runs one.
    entropy: Option<Arc<Keeper>>,
    /// The deliberate bug, if any.
    #[cfg(feature = "bugs")]
    bug: Option<crate::Bug>,
}

impl<E: Env> StoreNode<E> {
    /// The store node numbered `id`, whose repositories live under `root`: makes
    /// `<root>/repos/` if it is not there, durably. Each repository is opened with
    /// `options`, at the first call that names it.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the folders can't be made.
    pub async fn open(
        env: E,
        id: NodeId,
        root: &Path,
        options: Options,
    ) -> Result<Self, StoreError> {
        let (fs, at) = (env.fs().clone(), root.to_path_buf());
        env.blocking(move || make_root(&fs, &at))
            .await
            .map_err(StoreError::failed)?;
        Ok(Self {
            inner: Arc::new(NodeInner {
                env,
                id,
                root: root.to_path_buf(),
                options,
                repos: Mutex::new(BTreeMap::new()),
                entropy: None,
                #[cfg(feature = "bugs")]
                bug: None,
            }),
        })
    }

    /// The same node, with the deliberate bug `bug` (feature `bugs`, for tests only).
    #[cfg(feature = "bugs")]
    #[must_use]
    pub fn with_bug(self, bug: crate::Bug) -> Self {
        let inner = &self.inner;
        Self {
            inner: Arc::new(NodeInner {
                env: inner.env.clone(),
                id: inner.id,
                root: inner.root.clone(),
                options: inner.options.clone(),
                repos: Mutex::new(BTreeMap::new()),
                entropy: inner.entropy.clone(),
                bug: Some(bug),
            }),
        }
    }

    /// The same node, running anti-entropy with `config` (see [`crate::entropy`]): it reads
    /// the owners of each key from `map`, and reaches its peers through `transport`, whose
    /// calls come from it. [`StoreNode::run_entropy`] runs its rounds and its scrubber.
    #[must_use]
    pub fn with_entropy<M: ClusterMap, T: Transport>(
        self,
        map: M,
        transport: T,
        config: Entropy,
    ) -> Self {
        let inner = &self.inner;
        Self {
            inner: Arc::new(NodeInner {
                env: inner.env.clone(),
                id: inner.id,
                root: inner.root.clone(),
                options: inner.options.clone(),
                repos: Mutex::new(BTreeMap::new()),
                entropy: Some(Arc::new(Keeper::new(map, transport, config))),
                #[cfg(feature = "bugs")]
                bug: inner.bug,
            }),
        }
    }

    /// The node's anti-entropy, if it runs one.
    pub(crate) fn keeper(&self) -> Option<&Arc<Keeper>> {
        self.inner.entropy.as_ref()
    }

    /// The deliberate bug, if any.
    #[cfg(feature = "bugs")]
    pub(crate) fn bug(&self) -> Option<crate::Bug> {
        self.inner.bug
    }

    /// Whether a round adds to namespaces that are not live: the deliberate bug
    /// [`Bug::Resurrects`](crate::Bug::Resurrects).
    #[cfg_attr(
        not(feature = "bugs"),
        expect(
            clippy::unused_self,
            reason = "bugs are planted with the feature `bugs` alone"
        )
    )]
    pub(crate) fn resurrects(&self) -> bool {
        planted!(self.inner.bug, Resurrects)
    }

    /// Whether a handoff deletes its hints before the owner answered: the deliberate bug
    /// [`Bug::HintDroppedEarly`](crate::Bug::HintDroppedEarly).
    #[cfg_attr(
        not(feature = "bugs"),
        expect(
            clippy::unused_self,
            reason = "bugs are planted with the feature `bugs` alone"
        )
    )]
    pub(crate) fn drops_hints_early(&self) -> bool {
        planted!(self.inner.bug, HintDroppedEarly)
    }

    /// Its number.
    pub fn id(&self) -> NodeId {
        self.inner.id
    }

    /// The folder of `repo`.
    fn dir(&self, repo: &RepoKey) -> PathBuf {
        self.inner.root.join(REPOS_DIR).join(repo.to_string())
    }

    /// The repository `repo`, opened if it is not, made if `make` asks and it was never
    /// made: `None` for one never made, unless `make` asks.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if it does not open.
    pub async fn repository(
        &self,
        repo: &RepoKey,
        make: bool,
    ) -> Result<Option<Local<E>>, StoreError> {
        let opened = self.opened(repo, make).await?;
        Ok(opened.map(|(local, _)| local))
    }

    /// The repository `repo` with its provisional records, as
    /// [`repository`](Self::repository) opens it.
    pub(crate) async fn opened(
        &self,
        repo: &RepoKey,
        make: bool,
    ) -> Result<Option<Opened<E>>, StoreError> {
        let mut repos = self.inner.repos.lock().await;
        if let Some((local, held)) = repos.get(repo) {
            return Ok(Some((local.clone(), held.clone())));
        }
        let (env, dir, options) = (&self.inner.env, self.dir(repo), &self.inner.options);
        let opened = match Local::open(env.clone(), &dir, options.clone()).await {
            Err(OpenError::NotARepository { .. }) if make => {
                Local::init(env.clone(), &dir, options.clone()).await
            }
            Err(OpenError::NotARepository { .. }) => return Ok(None),
            opened => opened,
        };
        let local = opened.map_err(StoreError::failed)?;
        let held = match held::open(&local).await {
            Ok(held) => Arc::new(held),
            Err(error) => {
                // The failure to report is the opening's.
                let _ = local.close().await;
                return Err(error);
            }
        };
        if let Some(keeper) = self.keeper()
            && let Err(error) = self.load_trees(keeper, repo, &local).await
        {
            // The failure to report is the load's.
            let _ = local.close().await;
            return Err(error);
        }
        repos.insert(*repo, (local.clone(), held.clone()));
        Ok(Some((local, held)))
    }

    /// Closes the repository `repo` if a call met a failure of its disk: its stores stop
    /// there, and only opening again finds what the disk holds.
    pub(crate) async fn after(&self, repo: &RepoKey, failed: bool) {
        if !failed {
            return;
        }
        if let Some(keeper) = self.keeper() {
            keeper.sets.forget(repo);
        }
        let local = self.inner.repos.lock().await.remove(repo);
        if let Some((local, _)) = local {
            // The failure to report is the call's.
            let _ = local.close().await;
        }
    }

    /// Closes every repository open: on a node that runs anti-entropy, each behind its
    /// gate, once its digests are written (see [`crate::entropy`]).
    pub async fn close(&self) {
        let repos = std::mem::take(&mut *self.inner.repos.lock().await);
        for (repo, (local, held)) in repos {
            if let Some(keeper) = self.keeper() {
                let gate = keeper.gate(&repo);
                let _alone = gate.write().await;
                // Digests not written are built again at the next opening.
                let _ = self.save_trees(keeper, &repo, (&local, &held)).await;
                keeper.sets.forget(&repo);
                let _ = local.close().await;
                continue;
            }
            // Each store reports its own failures to the calls that met them.
            let _ = local.close().await;
        }
    }

    /// The gate of `repo`, passed shared, on a node that runs anti-entropy.
    async fn shared(&self, repo: &RepoKey) -> Option<tokio::sync::OwnedRwLockReadGuard<()>> {
        let gate = self.keeper()?.gate(repo);
        Some(gate.read_owned().await)
    }

    /// The gate of `repo`, passed alone, on a node that runs anti-entropy.
    async fn alone(&self, repo: &RepoKey) -> Option<tokio::sync::OwnedRwLockWriteGuard<()>> {
        let gate = self.keeper()?.gate(repo);
        Some(gate.write_owned().await)
    }

    /// The keys of the repositories on the node's disk, in their order.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the folder can't be read.
    pub async fn repositories(&self) -> Result<Vec<RepoKey>, StoreError> {
        let (fs, dir) = (self.inner.env.fs().clone(), self.inner.root.join(REPOS_DIR));
        let entries = self
            .inner
            .env
            .blocking(move || fs.read_dir(&dir))
            .await
            .map_err(StoreError::failed)?;
        let mut keys: Vec<RepoKey> = entries
            .iter()
            .filter_map(|entry| entry.name.to_str()?.parse().ok())
            .collect();
        keys.sort();
        Ok(keys)
    }
}

/// Makes `<root>/repos/`, and the entries of the folders it made durable.
fn make_root<F: Fs>(fs: &F, root: &Path) -> std::io::Result<()> {
    let repos = root.join(REPOS_DIR);
    fs.create_dir_all(&repos)?;
    fs.sync_dir(root)?;
    match root.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => fs.sync_dir(parent),
        _ => Ok(()),
    }
}

/// Whether `result` failed as a store fails, not as a refusal.
fn failed<T>(result: &Result<T, StoreError>) -> bool {
    matches!(result, Err(error) if !error.is_refusal() && held::other_provisional(error).is_none())
}

impl<E: Env> StoreNode<E> {
    /// Keeps the objects of `frames` in `ns` of `repo`, for `hint` if given (see the
    /// [module documentation](self)): for each, what was done once durable, or why not.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the repository does not open.
    pub async fn put(
        &self,
        repo: &RepoKey,
        ns: &Namespace,
        frames: &[Arc<[u8]>],
        hint: Option<NodeId>,
    ) -> Result<Vec<Result<Put, StoreError>>, StoreError> {
        let _shared = self.shared(repo).await;
        let Some(local) = self.repository(repo, true).await? else {
            return Err(StoreError::failed("the repository was not made"));
        };
        let kept = self.store_frames(&local, repo, ns, frames).await;
        // A frame refused is the writer's fault, not the store's: the store stays open.
        let mut failure = kept.iter().any(|kept| matches!(kept, Kept::Failed(_)));
        let mut answers: Vec<Result<Put, StoreError>> =
            kept.into_iter().map(Kept::answer).collect();
        if let Some(absent) = hint {
            let hinted = hints::hint_objects(&local, absent, ns, frames, &answers).await;
            if let Err(error) = hinted {
                failure |= !error.is_refusal();
                for answer in answers.iter_mut().filter(|answer| answer.is_ok()) {
                    *answer = Err(error.clone());
                }
            }
        }
        self.after(repo, failure).await;
        Ok(answers)
    }

    /// The frames of `ids` in `ns` of `repo`, as the node keeps them.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the repository does not open.
    pub async fn get(
        &self,
        repo: &RepoKey,
        ns: &Namespace,
        ids: &[Hash],
    ) -> Result<Vec<Result<Option<Vec<u8>>, StoreError>>, StoreError> {
        let Some(local) = self.repository(repo, false).await? else {
            return Ok(ids.iter().map(|_| Ok(None)).collect());
        };
        let reads = ids.iter().map(|id| local.frame_in(ns, *id));
        let mut frames = futures_util::future::join_all(reads).await;
        if let Some(keeper) = self.keeper() {
            self.mind_damage(keeper, repo, &local, ns, ids, &mut frames)
                .await;
        }
        Ok(frames)
    }

    /// Whether the node holds each of `ids` in `ns` of `repo`.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the repository does not open, or its store fails.
    pub async fn has(
        &self,
        repo: &RepoKey,
        ns: &Namespace,
        ids: &[Hash],
    ) -> Result<Vec<bool>, StoreError> {
        let Some(local) = self.repository(repo, false).await? else {
            return Ok(vec![false; ids.len()]);
        };
        let mut held = local.has_many_in(ns, ids).await;
        self.after(repo, failed(&held)).await;
        if let (Some(keeper), Ok(held)) = (self.keeper(), &mut held) {
            self.load_damaged(keeper, repo, &local).await?;
            for (id, yes) in ids.iter().zip(held.iter_mut()) {
                *yes &= keeper.sets.is_damaged(repo, ns, *id) != Some(true);
            }
        }
        held
    }

    /// Sets `records` in `repo`, in order, provisional if `provisional` asks, else
    /// committed, as [`crate::held`] says: what was done of each, once durable, or the
    /// first refusal.
    ///
    /// # Errors
    ///
    /// Those of [`ObjectBackend::set_records`], and [`held::OtherProvisional`] for a
    /// provisional record that holds another value, provisional.
    pub async fn set_records(
        &self,
        repo: &RepoKey,
        records: Vec<(Vec<u8>, Vec<u8>)>,
        provisional: bool,
    ) -> Result<Vec<SetOnce>, StoreError> {
        let _shared = self.shared(repo).await;
        let Some((local, held)) = self.opened(repo, true).await? else {
            return Err(StoreError::failed("the repository was not made"));
        };
        let set = self
            .store_records(&local, &held, repo, records, provisional)
            .await;
        self.after(repo, failed(&set)).await;
        set
    }

    /// The records of `keys` in `repo`, each with whether it is provisional.
    ///
    /// # Errors
    ///
    /// Those of [`ObjectBackend::records`], for each [`MAX_RECORDS_READ`] keys.
    pub async fn records(
        &self,
        repo: &RepoKey,
        keys: &[Vec<u8>],
    ) -> Result<Vec<Option<Held>>, StoreError> {
        urd_store::check_keys(&keys[..keys.len().min(MAX_RECORDS_READ)])?;
        let Some((local, held)) = self.opened(repo, false).await? else {
            return Ok(vec![None; keys.len()]);
        };
        let read = held::read(&local, &held, keys).await;
        self.after(repo, failed(&read)).await;
        read
    }

    /// How many hints the node holds for each owner, in every repository on its disk.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if a repository does not open, or its store fails.
    pub async fn hints(&self) -> Result<BTreeMap<NodeId, u64>, StoreError> {
        let mut counts = BTreeMap::new();
        for repo in self.repositories().await? {
            let Some(local) = self.repository(&repo, false).await? else {
                continue;
            };
            let mut range = KeyRange::prefix(HINT_PREFIX);
            loop {
                let found = local.meta().scan(range.clone(), HINT_SCAN).await;
                let found = found.map_err(StoreError::failed)?.value;
                let Some((last, _)) = found.last() else {
                    break;
                };
                for (key, _) in &found {
                    if let Some(absent) = hints::owner_of(key) {
                        *counts.entry(absent).or_insert(0) += 1;
                    }
                }
                range = KeyRange::new(std::ops::Bound::Excluded(last.clone()), range.end);
            }
        }
        Ok(counts)
    }
}

/// A frame read: the type, the id and the bytes of its object, or why not.
type Unframed = Result<(ObjectType, Hash, Vec<u8>), StoreError>;

/// What became of a frame a write or a pull handed to [`StoreNode::store_frames`].
pub(crate) enum Kept {
    /// Stored, or there already: durable.
    Put(Put),
    /// Refused: the frame does not decode whole, or its object hashes to another id. The
    /// store is not at fault.
    Bad(StoreError),
    /// The store failed: its disk, or its copy is damaged still.
    Failed(StoreError),
}

impl Kept {
    /// As a put answers it.
    fn answer(self) -> Result<Put, StoreError> {
        match self {
            Self::Put(put) => Ok(put),
            Self::Bad(error) | Self::Failed(error) => Err(error),
        }
    }
}

impl<E: Env> StoreNode<E> {
    /// Checks each of `frames`, each one whole frame, and stores its object in `ns` of
    /// `local`, keeping the frame as it came if the store may, all at once, so that one
    /// sync makes them durable. On a node that runs anti-entropy, each object stored marks
    /// its leaf stale, once durable, and one whose copy was found damaged is first handed
    /// to the index, so that the store checks the copy it holds and replaces it, then read
    /// back whole: its mark goes once the copy checks.
    pub(crate) async fn store_frames(
        &self,
        local: &Local<E>,
        repo: &RepoKey,
        ns: &Namespace,
        frames: &[Arc<[u8]>],
    ) -> Vec<Kept> {
        let parsed: Vec<Unframed> = frames.iter().map(|frame| unframe(frame)).collect();
        let keeper = self.keeper();
        let mut healing = Vec::new();
        if let Some(keeper) = keeper {
            if let Err(error) = self.load_damaged(keeper, repo, local).await {
                return frames.iter().map(|_| Kept::Failed(error.clone())).collect();
            }
            healing = parsed
                .iter()
                .filter_map(|p| p.as_ref().ok().map(|(_, id, _)| *id))
                .filter(|id| keeper.sets.is_damaged(repo, ns, *id) == Some(true))
                .collect();
            if !healing.is_empty()
                && let Err(error) = local.index_now(ns).await
            {
                let refused = error.is_refusal();
                let kept = |error: StoreError| {
                    if refused {
                        Kept::Bad(error)
                    } else {
                        Kept::Failed(error)
                    }
                };
                return frames.iter().map(|_| kept(error.clone())).collect();
            }
        }
        let puts = parsed
            .into_iter()
            .zip(frames)
            .map(|(parsed, frame)| async move {
                let (ty, id, object) = parsed.map_err(Kept::Bad)?;
                match local.put_frame_in(ns, ty, id, object, frame.to_vec()).await {
                    Ok(put) => Ok((id, put)),
                    Err(error) if error.is_refusal() => Err(Kept::Bad(error)),
                    Err(error) => Err(Kept::Failed(error)),
                }
            });
        let answers = futures_util::future::join_all(puts).await;
        let Some(keeper) = keeper else {
            return answers
                .into_iter()
                .map(|a| a.map_or_else(|k| k, |(_, put)| Kept::Put(put)))
                .collect();
        };
        let stored: Vec<Hash> = answers
            .iter()
            .filter_map(|answer| match answer {
                Ok((id, Put::Stored)) => Some(*id),
                _ => None,
            })
            .collect();
        if !planted!(self.inner.bug, DigestNotUpdated) {
            keeper.sets.mark_objects(repo, ns, &stored);
        }
        let mut kept = Vec::with_capacity(answers.len());
        for answer in answers {
            kept.push(match answer {
                Ok((id, put)) if healing.contains(&id) => {
                    self.heal(keeper, repo, local, ns, id, put).await
                }
                Ok((_, put)) => Kept::Put(put),
                Err(kept) => kept,
            });
        }
        kept
    }

    /// Reads back whole the object `id` of `ns` a write stored over a damaged copy, and
    /// takes its mark away if it checks.
    async fn heal(
        &self,
        keeper: &Keeper,
        repo: &RepoKey,
        local: &Local<E>,
        ns: &Namespace,
        id: Hash,
        put: Put,
    ) -> Kept {
        match local.get_in(ns, id).await {
            Ok(Some(_)) => match self.clear_damaged(keeper, repo, local, ns, id).await {
                Ok(()) => Kept::Put(put),
                Err(error) => Kept::Failed(error),
            },
            Ok(None) => Kept::Failed(StoreError::failed("the object stored is not found")),
            Err(error) => Kept::Failed(error),
        }
    }

    /// Sets `records` in `local`, whose provisional records `held` knows, in order,
    /// provisional if `provisional` asks: on a node that runs anti-entropy, each record
    /// committed marks its leaf stale, once durable.
    pub(crate) async fn store_records(
        &self,
        local: &Local<E>,
        held: &RepoRecords,
        repo: &RepoKey,
        records: Vec<(Vec<u8>, Vec<u8>)>,
        provisional: bool,
    ) -> Result<Vec<SetOnce>, StoreError> {
        let wrote = held::write(local, held, records, provisional).await;
        if let Some(keeper) = self.keeper()
            && !planted!(self.inner.bug, DigestNotUpdated)
        {
            // A failed call may have committed its first records: marked too.
            keeper.sets.mark_records(repo, &wrote.committed);
        }
        match wrote.error {
            Some(error) => Err(error),
            None => Ok(wrote.answers),
        }
    }

    /// Answers "absent" for the copies of `ids` found damaged, and marks damaged those a
    /// read of `frames` found so.
    async fn mind_damage(
        &self,
        keeper: &Keeper,
        repo: &RepoKey,
        local: &Local<E>,
        ns: &Namespace,
        ids: &[Hash],
        frames: &mut [Result<Option<Vec<u8>>, StoreError>],
    ) {
        if self.load_damaged(keeper, repo, local).await.is_err() {
            return;
        }
        for (id, frame) in ids.iter().zip(frames.iter_mut()) {
            if keeper.sets.is_damaged(repo, ns, *id) == Some(true) {
                *frame = Ok(None);
            } else if let Err(error) = frame
                && urd_local::is_damage(error)
            {
                // A mark not written leaves the copy for the scrubber to find.
                let _ = self.mark_damaged(keeper, repo, local, ns, *id).await;
            }
        }
    }
}

/// The type, the id and the bytes of the object of `bytes`, one whole frame, as given: its
/// hash is the store's to check.
///
/// # Errors
///
/// [`StoreError::Failed`] if `bytes` is not one whole frame, of a known type, whose payload
/// gives the object.
pub(crate) fn unframe(bytes: &[u8]) -> Result<(ObjectType, Hash, Vec<u8>), StoreError> {
    let (frame, len) =
        frame::decode(bytes).map_err(|e| StoreError::failed(format!("a frame: {e}")))?;
    if len != bytes.len() {
        return Err(StoreError::failed("more than one frame"));
    }
    let ty = frame
        .object_type()
        .ok_or_else(|| StoreError::failed(format!("a frame of unknown tag {}", frame.tag)))?;
    let object = frame
        .unpack()
        .map_err(|e| StoreError::failed(format!("the payload of a frame: {e}")))?;
    Ok((ty, frame.id, object.into_owned()))
}

/// The tag of `bytes` if it is one whole frame of the object `id` of a type this version
/// does not know: an object of a newer version, which only a node of that version checks.
pub(crate) fn foreign(bytes: &[u8], id: Hash) -> Option<u8> {
    let (frame, len) = frame::decode(bytes).ok()?;
    let foreign = len == bytes.len() && frame.id == id && frame.object_type().is_none();
    foreign.then_some(frame.tag)
}

impl<E: Env> StoreNode<E> {
    /// Drops the namespace of `region` in `repo`, whole.
    ///
    /// # Errors
    ///
    /// Those of [`ObjectBackend::drop_region`].
    pub async fn drop_region(&self, repo: &RepoKey, region: &RegionId) -> Result<(), StoreError> {
        let _alone = self.alone(repo).await;
        let Some(local) = self.repository(repo, false).await? else {
            return Ok(());
        };
        let dropped = local.drop_region(region).await;
        self.after(repo, failed(&dropped)).await;
        dropped
    }

    /// The namespaces of `repo` that are live on the node: none if it holds no store of
    /// it.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the repository does not open, or its store fails.
    pub async fn namespaces(&self, repo: &RepoKey) -> Result<Vec<Namespace>, StoreError> {
        match self.repository(repo, false).await? {
            Some(local) => local.namespaces().await,
            None => Ok(Vec::new()),
        }
    }

    /// The regions that hold something in `repo` on the node.
    ///
    /// # Errors
    ///
    /// Those of [`ObjectBackend::regions_held`].
    pub async fn regions_held(&self, repo: &RepoKey) -> Result<Vec<RegionId>, StoreError> {
        match self.repository(repo, false).await? {
            Some(local) => local.regions_held().await,
            None => Ok(Vec::new()),
        }
    }

    /// Makes ready the store of `bubble` in `repo`.
    ///
    /// # Errors
    ///
    /// Those of [`ObjectBackend::make_bubble`].
    pub async fn make_bubble(&self, repo: &RepoKey, bubble: &BubbleId) -> Result<(), StoreError> {
        let Some(local) = self.repository(repo, true).await? else {
            return Err(StoreError::failed("the repository was not made"));
        };
        local.make_bubble(bubble).await
    }

    /// Opens ahead the stores of `bubbles` in `repo`.
    ///
    /// # Errors
    ///
    /// Those of [`ObjectBackend::open_bubbles`].
    pub async fn open_bubbles(
        &self,
        repo: &RepoKey,
        bubbles: &[BubbleId],
    ) -> Result<(), StoreError> {
        match self.repository(repo, false).await? {
            Some(local) => local.open_bubbles(bubbles).await,
            None => Ok(()),
        }
    }

    /// Puts `bubbles` of `repo` in the trash: in a repository never made, which holds none
    /// of them, too, so that the trash refuses every later write in their namespaces.
    ///
    /// # Errors
    ///
    /// Those of [`ObjectBackend::drop_bubbles`].
    pub async fn drop_bubbles(
        &self,
        repo: &RepoKey,
        bubbles: &[BubbleId],
    ) -> Result<(), StoreError> {
        let _alone = self.alone(repo).await;
        let Some(local) = self.repository(repo, true).await? else {
            return Err(StoreError::failed("the repository was not made"));
        };
        let dropped = local.drop_bubbles(bubbles).await;
        self.after(repo, failed(&dropped)).await;
        dropped
    }

    /// Brings `bubble` of `repo` back from the trash.
    ///
    /// # Errors
    ///
    /// Those of [`ObjectBackend::restore_bubble`].
    pub async fn restore_bubble(
        &self,
        repo: &RepoKey,
        bubble: &BubbleId,
    ) -> Result<bool, StoreError> {
        match self.repository(repo, false).await? {
            Some(local) => local.restore_bubble(bubble).await,
            None => Ok(false),
        }
    }

    /// Removes `bubbles` of `repo` in the trash for good.
    ///
    /// # Errors
    ///
    /// Those of [`ObjectBackend::remove_bubbles`].
    pub async fn remove_bubbles(
        &self,
        repo: &RepoKey,
        bubbles: &[BubbleId],
    ) -> Result<(), StoreError> {
        let _alone = self.alone(repo).await;
        let Some(local) = self.repository(repo, false).await? else {
            return Ok(());
        };
        let removed = local.remove_bubbles(bubbles).await;
        self.after(repo, failed(&removed)).await;
        removed
    }

    /// The bubbles of `repo` in the trash.
    ///
    /// # Errors
    ///
    /// Those of [`ObjectBackend::bubbles_in_trash`].
    pub async fn bubbles_in_trash(&self, repo: &RepoKey) -> Result<Vec<BubbleId>, StoreError> {
        match self.repository(repo, false).await? {
            Some(local) => local.bubbles_in_trash().await,
            None => Ok(Vec::new()),
        }
    }

    /// The bytes the objects of `bubble` of `repo` take on the node.
    ///
    /// # Errors
    ///
    /// Those of [`ObjectBackend::bubble_bytes`].
    pub async fn bubble_bytes(&self, repo: &RepoKey, bubble: &BubbleId) -> Result<u64, StoreError> {
        match self.repository(repo, false).await? {
            Some(local) => local.bubble_bytes(bubble).await,
            None => Ok(0),
        }
    }

    /// Deletes `keys` from the metadata store of `local`, in one transaction.
    pub(crate) async fn delete_keys(
        &self,
        local: &Local<E>,
        keys: Vec<Vec<u8>>,
    ) -> Result<(), StoreError> {
        if keys.is_empty() {
            return Ok(());
        }
        let deletes = keys.into_iter().map(Write::Delete).collect();
        local
            .meta()
            .txn(Txn::new(Vec::new(), deletes))
            .await
            .map(drop)
            .map_err(StoreError::failed)
    }
}
