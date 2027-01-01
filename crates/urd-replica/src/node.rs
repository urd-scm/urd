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
//! - **records** ([`StoreNode::set_records`]): one call of
//!   [`ObjectBackend::set_records`], which sets them in order, many in each transaction,
//!   each transaction committed durably after the one before: after a crash, a record set
//!   has every record before it set;
//! - **hints**: a write for another node (see [Hints](#hints)) is answered once both the
//!   objects or records and their hints are durable, the hints written after: a hint never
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
//! A writer whose write an owner of a key could not take writes it to another node, with a
//! hint that names the owner (see [`crate::replicated`]). The node keeps the object in the
//! same namespace, or the record, as its own, and the hint in the repository's metadata
//! store, under [`HINT_PREFIX`]:
//!
//! - an object: `hints/`, the owner's number (8 bytes, big-endian), `o`, the namespace
//!   (below), the object's id (32 bytes); an empty value;
//! - a record: `hints/`, the owner's number, `r`, the BLAKE3 hash of the record's key (32
//!   bytes); the key as value.
//!
//! A namespace is one byte, `0` for the public one, `1` for a region's, `2` for a bubble's
//! public part, `3` for a region's inside a bubble; then the bubble's id (16 bytes) if any,
//! then the region's id, its length first (1 byte), if any.
//!
//! [`hand_off`](StoreNode::hand_off) gives the hints back: for each owner that answers, it
//! writes to it what the hints name, read from the node's own stores, and deletes the hints
//! once the owner answered them durable. The records of one pass go to their owner in one
//! request, in the order of their hints, not the order they were set in: each is durable on
//! `W` nodes already (the node's copy among them), so the owner may take them in any order. A crash between leaves the hints, and the next
//! handoff writes again what the owner may hold already: writes are idempotent. What a
//! hint names that the node no longer holds (a region dropped, a bubble removed) has nothing
//! to give back, and its hint is deleted. The node keeps its own copies: nothing is ever
//! removed from a store but a namespace whole.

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
use crate::hints::{self, HINT_SCAN};
use crate::map::NodeId;

pub use crate::hints::HINT_PREFIX;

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
    /// The repositories open, by key. Opened under the lock, one at a time.
    repos: Mutex<BTreeMap<RepoKey, Local<E>>>,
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
                bug: Some(bug),
            }),
        }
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
        let mut repos = self.inner.repos.lock().await;
        if let Some(local) = repos.get(repo) {
            return Ok(Some(local.clone()));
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
        repos.insert(*repo, local.clone());
        Ok(Some(local))
    }

    /// Closes the repository `repo` if a call met a failure of its disk: its stores stop
    /// there, and only opening again finds what the disk holds.
    async fn after(&self, repo: &RepoKey, failed: bool) {
        if !failed {
            return;
        }
        let local = self.inner.repos.lock().await.remove(repo);
        if let Some(local) = local {
            // The failure to report is the call's.
            let _ = local.close().await;
        }
    }

    /// Closes every repository open.
    pub async fn close(&self) {
        let repos = std::mem::take(&mut *self.inner.repos.lock().await);
        for local in repos.into_values() {
            // Each store reports its own failures to the calls that met them.
            let _ = local.close().await;
        }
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
    matches!(result, Err(error) if !error.is_refusal())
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
        let Some(local) = self.repository(repo, true).await? else {
            return Err(StoreError::failed("the repository was not made"));
        };
        let puts = frames.iter().map(|frame| put_frame(&local, ns, frame));
        let mut answers = futures_util::future::join_all(puts).await;
        if let Some(absent) = hint {
            let hinted = hints::hint_objects(&local, absent, ns, frames, &answers).await;
            if let Err(error) = hinted {
                for answer in answers.iter_mut().filter(|answer| answer.is_ok()) {
                    *answer = Err(error.clone());
                }
            }
        }
        self.after(repo, answers.iter().any(failed)).await;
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
        let frames = futures_util::future::join_all(reads).await;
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
        let held = local.has_many_in(ns, ids).await;
        self.after(repo, failed(&held)).await;
        held
    }

    /// Sets `records` in `repo`, in order, for `hint` if given: what
    /// [`ObjectBackend::set_records`] answers, once durable, with the hints after.
    ///
    /// # Errors
    ///
    /// Those of [`ObjectBackend::set_records`].
    pub async fn set_records(
        &self,
        repo: &RepoKey,
        records: Vec<(Vec<u8>, Vec<u8>)>,
        hint: Option<NodeId>,
    ) -> Result<Vec<SetOnce>, StoreError> {
        let Some(local) = self.repository(repo, true).await? else {
            return Err(StoreError::failed("the repository was not made"));
        };
        let keys: Vec<Vec<u8>> = match hint {
            Some(_) => records.iter().map(|(key, _)| key.clone()).collect(),
            None => Vec::new(),
        };
        let mut set = local.set_records(records).await;
        if let (Some(absent), Ok(_)) = (hint, &set)
            && let Err(error) = hints::hint_records(&local, absent, &keys).await
        {
            set = Err(error);
        }
        self.after(repo, failed(&set)).await;
        set
    }

    /// The values of `keys` in `repo`.
    ///
    /// # Errors
    ///
    /// Those of [`ObjectBackend::records`], for each [`MAX_RECORDS_READ`] keys.
    pub async fn records(
        &self,
        repo: &RepoKey,
        keys: &[Vec<u8>],
    ) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        urd_store::check_keys(&keys[..keys.len().min(MAX_RECORDS_READ)])?;
        let Some(local) = self.repository(repo, false).await? else {
            return Ok(vec![None; keys.len()]);
        };
        let mut values = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(MAX_RECORDS_READ) {
            let read = local.records(chunk).await;
            self.after(repo, failed(&read)).await;
            values.extend(read?);
        }
        Ok(values)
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

/// Checks `bytes`, one whole frame, and stores its object in `ns` of `local`, keeping the
/// frame as it came if the store may.
async fn put_frame<E: Env>(
    local: &Local<E>,
    ns: &Namespace,
    bytes: &[u8],
) -> Result<Put, StoreError> {
    let (ty, id, object) = unframe(bytes)?;
    local.put_frame_in(ns, ty, id, object, bytes.to_vec()).await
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

impl<E: Env> StoreNode<E> {
    /// Drops the namespace of `region` in `repo`, whole.
    ///
    /// # Errors
    ///
    /// Those of [`ObjectBackend::drop_region`].
    pub async fn drop_region(&self, repo: &RepoKey, region: &RegionId) -> Result<(), StoreError> {
        let Some(local) = self.repository(repo, false).await? else {
            return Ok(());
        };
        let dropped = local.drop_region(region).await;
        self.after(repo, failed(&dropped)).await;
        dropped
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
