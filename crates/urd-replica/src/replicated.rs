//! [`ReplicatedObjects`]: a store of objects whose keys live on several store nodes, written
//! to a quorum of their owners.
//!
//! Each object and each record of a repository has `R` owners among the store nodes of the
//! map, and `F` fallbacks after them ([`crate::place`]). A write is answered once `W` nodes
//! said it durable; a read asks the owners in their order, and the fallbacks after them.
//! Objects are immutable and named by their hash, and records are set once, so no copy can
//! be newer than another: a copy is there, or not yet. That is why no consensus is needed.
//!
//! # Writing an object
//!
//! A put sends the object, in a frame, to its `R` owners at once. Each answers once the
//! object is durable on its disk ([`crate::node`]). An owner that fails, is unreachable, or
//! does not answer within [`Config::timeout`], has its write sent to the next fallback not
//! tried yet, **with a hint** naming it: the fallback keeps the object and the hint durably,
//! and gives the object back to the owner once it answers again ([`StoreNode::hand_off`]).
//! A fallback that fails passes the same owner's write to the next one.
//!
//! **Durable** means: at least `W` nodes, owners or fallbacks holding a hint, answered that
//! the object is on their disk. The put answers once there are `W` such copies, and the first
//! owner answered too (or failed, or [`Config::grace`] passed since the `W`-th copy): its
//! answer says whether the object was there already ([`Put::AlreadyThere`]), so that of many
//! puts at once, the one it stored first says [`Put::Stored`]. It fails if fewer than `W`
//! copies can be made, whatever it did. The calls still under way go on once it answered, on
//! a task of their own, fallbacks included.
//!
//! So nothing acknowledged is lost when at most `W − 1` of the nodes that answered are lost
//! for good, whenever that happens: each copy answered was durable before its answer. With
//! `R = 3` and `W = 2`, any one node may be lost. A crash of a node, or of the writer, at any
//! point loses nothing acknowledged: a node answers only what is durable, and the writer
//! acknowledges only what nodes answered. A put that fails may have left copies anywhere:
//! they are whole objects, named by their hash, that nothing names yet.
//!
//! # Reading an object
//!
//! A read asks the first owner. If no answer came after a delay, the 95th percentile of that
//! node's last reads within [`Config::hedge_low`] and [`Config::hedge_high`], it asks the next
//! node too (a **hedged** read), and so on; a node whose median read took longer than
//! `hedge_high` is slow, and the next node is asked with it at once. An absent answer, a failure or a copy that fails
//! its check moves on to the next node at once: the owners in their order, then the
//! fallbacks, which may hold a hinted copy. The first copy that checks is the answer.
//!
//! Every copy is checked before it is answered: its frame decodes whole, names the id asked
//! for, and its object hashes to that id under its type. A copy that fails is never answered.
//!
//! A read answers "absent" only if fewer than `W` of the nodes asked did not answer: an
//! acknowledged object is on `W` of them, so one of those that answered would hold it.
//! Otherwise it fails. A copy found after an owner said it was absent, or sent a damaged
//! copy, is written back to that owner on a task of its own (**read repair**); a damaged copy
//! is replaced there, as the local store replaces a copy that fails its checks.
//!
//! # When the map changes
//!
//! A map may keep the maps before it whose keys are still moving
//! ([`Map::before`](crate::Map::before)): as a
//! node joins, drains or leaves, writes go to the owners of the new map at once, and the
//! store nodes move what they hold to them ([`crate::moving`]). Until the old maps are
//! dropped, a read asks a key's owners in the new map, then its owners in each old map,
//! then the fallbacks; and it answers "absent" only if, in each map, fewer than `W` of the
//! key's owners did not answer: a key acknowledged under any of them is found.
//!
//! # Records
//!
//! A record lives on the owners of its key, as an object does on those of its id, but on
//! them alone: never on a fallback. A node holds each record **provisional** or
//! **committed** ([`crate::held`]): a committed value is never replaced, a provisional one
//! gives way to a committed one, and a node takes a provisional value only while it holds
//! no other. A call of [`set_records`](ObjectBackend::set_records) cuts its records into
//! **runs**: the longest stretches of records, in their order, whose keys have the same
//! owners. Then:
//!
//! 1. the keys of every run are read from its owners, all at once, until `R − W + 1` of
//!    them answered (and [`Config::grace`] more for the others). A record acknowledged is
//!    committed on `W` owners, so at least one of any `R − W + 1` owners holds it: if one
//!    holds a key committed with another value, its run stops before that record, which
//!    answers [`StoreError::RecordConflict`]. Fewer answers, and the call fails;
//! 2. each run in turn is set provisional: on its **decider**, the owner with the lowest
//!    number (or, if it fails, the next), in one request that stores each record in order
//!    or finds it set, and stops at the first that holds another value committed; then on
//!    the other owners at once until `W` copies are durable. An owner that fails is left
//!    out, with no fallback and no hint: a record on a fallback could be missed by step 1.
//!    A decider that holds another value provisional is asked again for [`Config::grace`]
//!    (a writer of that value may be under way, and its commit makes the refusal a
//!    conflict); past that the value is taken for one a failed write left, and the next
//!    owner decides;
//! 3. each run, once provisional on `W` owners, is committed on its owners, until `W`
//!    answered, while the next run is set provisional; a run is committed only once the
//!    run before it is. The call answers once its last run is committed.
//!
//! So the promise of `set_records` holds across nodes: **no record is committed on any
//! node before every record before it is committed on `W` owners.** Within a run, each
//! node sets the run's records in order, each of its transactions durable after the one
//! before. At most one value of a key is ever held by `W` owners (two would share a node,
//! which holds one value at a time), and a writer commits only a value held by `W`: a
//! committed value is the one value of its key. So a value a failed write left on its
//! decider alone, provisional, never wins over one acknowledged: a reader skips it, a
//! round never copies it, and the committed value replaces it wherever it comes.
//!
//! A read of records asks the first owner of each key, all keys of one node in one
//! request; then, for the keys it does not hold committed, every other owner of each at
//! once. A committed value is the answer; two committed values for one key fail the read,
//! as only a bug could make them. A key committed nowhere is absent if fewer than `W` of
//! its owners did not answer: then `R − W + 1` answered without it, and a record
//! acknowledged is committed on `W` owners.
//!
//! A value found committed on `W` owners or more is written back, committed, to the
//! owners that lacked it or held it provisional; a value found on fewer is not: it may be
//! one of a run whose commit stopped, and writing it elsewhere without the records before
//! it would break the order.
//!
//! # Regions and bubbles
//!
//! A namespace lives on every node, as its objects do: a drop or a removal of a namespace,
//! and the trash of a bubble, go to every store node, and answer once every node did them,
//! durably. If a node does not answer, they fail, and doing them again finishes.
//!
//! [`StoreNode::hand_off`]: crate::StoreNode::hand_off

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use urd_store::{BubbleId, Namespace, ObjectBackend, Put, RegionId, SetOnce, StoreError, Stored};
use urd_types::Hash;
use urd_types::object::ObjectType;

use crate::RepoKey;
use crate::latency::Latencies;
use crate::map::{ClusterMap, NodeId};
use crate::place::{Key, Placed, Placement};
use crate::spaces::SpaceLog;
use crate::transport::Transport;

/// How a [`ReplicatedObjects`] writes and reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// `R`: the owners of each key. 3 by default; fewer if there are fewer store nodes.
    pub replicas: usize,
    /// `W`: the durable copies a write needs before it answers. 2 by default; at most `R`.
    pub writes: usize,
    /// `F`: the nodes after the owners that take a write an owner could not, with a hint,
    /// and that a read asks after the owners. 2 by default.
    pub fallbacks: usize,
    /// The least delay before a hedged read. 1 ms by default.
    pub hedge_low: Duration,
    /// The longest delay before a hedged read. 2 ms by default.
    pub hedge_high: Duration,
    /// How long a call waits for a node's answer. 30 s by default.
    pub timeout: Duration,
    /// How long a write with its `W` copies waits for its first owner's answer. 100 ms by
    /// default.
    pub grace: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            replicas: 3,
            writes: 2,
            fallbacks: 2,
            hedge_low: Duration::from_millis(1),
            hedge_high: Duration::from_millis(2),
            timeout: Duration::from_secs(30),
            grace: Duration::from_millis(100),
        }
    }
}

/// A store of the objects and records of one repository, kept on the store nodes of a
/// cluster: see the [module documentation](self). Cheap to clone: clones share one store.
pub struct ReplicatedObjects<T: Transport, M: ClusterMap> {
    pub(crate) inner: Arc<Inner<T, M>>,
}

impl<T: Transport, M: ClusterMap> Clone for ReplicatedObjects<T, M> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

pub(crate) struct Inner<T: Transport, M: ClusterMap> {
    pub(crate) repo: RepoKey,
    pub(crate) transport: T,
    map: M,
    pub(crate) config: Config,
    placement: Mutex<Option<Arc<Placement>>>,
    pub(crate) latencies: Latencies,
    /// Where the changes of namespaces are recorded first, on a cluster.
    pub(crate) log: Option<SpaceLog>,
    #[cfg(feature = "bugs")]
    pub(crate) bug: Option<crate::Bug>,
}

/// A write answered, and the copies it had made by then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written {
    /// What the write answered.
    pub put: Put,
    /// The nodes that answered a durable copy before it answered: each with the owner it
    /// holds it for, if it is not one.
    pub copies: Vec<(NodeId, Option<NodeId>)>,
}

impl<T: Transport, M: ClusterMap> ReplicatedObjects<T, M> {
    /// The store of the repository `repo`, on the store nodes of `map`, reached through
    /// `transport`.
    pub fn new(repo: RepoKey, transport: T, map: M, config: Config) -> Self {
        Self {
            inner: Arc::new(Inner {
                repo,
                transport,
                map,
                config,
                placement: Mutex::new(None),
                latencies: Latencies::default(),
                log: None,
                #[cfg(feature = "bugs")]
                bug: None,
            }),
        }
    }

    /// The same store, recording each change of a namespace in `log` before it sends it to
    /// the store nodes (see [`crate::spaces`]).
    #[must_use]
    pub fn with_space_log(self, log: SpaceLog) -> Self {
        let inner = &self.inner;
        Self {
            inner: Arc::new(Inner {
                repo: inner.repo,
                transport: inner.transport.clone(),
                map: inner.map.clone(),
                config: inner.config.clone(),
                placement: Mutex::new(None),
                latencies: Latencies::default(),
                log: Some(log),
                #[cfg(feature = "bugs")]
                bug: inner.bug,
            }),
        }
    }

    /// The same store, with the deliberate bug `bug` (feature `bugs`, for tests only).
    #[cfg(feature = "bugs")]
    #[must_use]
    pub fn with_bug(self, bug: crate::Bug) -> Self {
        let inner = &self.inner;
        Self {
            inner: Arc::new(Inner {
                repo: inner.repo,
                transport: inner.transport.clone(),
                map: inner.map.clone(),
                config: inner.config.clone(),
                placement: Mutex::new(None),
                latencies: Latencies::default(),
                log: inner.log.clone(),
                bug: Some(bug),
            }),
        }
    }

    /// The repository.
    pub fn repo(&self) -> RepoKey {
        self.inner.repo
    }

    /// The placement on the map now: made again when the map's epoch changed.
    pub fn placement(&self) -> Arc<Placement> {
        let map = self.inner.map.current();
        let mut cached = self
            .inner
            .placement
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match &*cached {
            Some(placement) if placement.epochs() == map.epochs() => placement.clone(),
            _ => {
                let placement = Arc::new(Placement::new(&map));
                *cached = Some(placement.clone());
                placement
            }
        }
    }

    /// `R` and `W` on `placement`: at most as many owners as store nodes, and at most as
    /// many copies as owners.
    pub(crate) fn quorum(&self, placement: &Placement) -> (usize, usize) {
        let replicas = self.inner.config.replicas.min(placement.len()).max(1);
        let writes = self.inner.config.writes.clamp(1, replicas);
        (replicas, writes)
    }

    /// The owners and fallbacks of `key` on `placement`.
    pub(crate) fn placed(&self, placement: &Placement, key: Key<'_>) -> Placed {
        let (replicas, _) = self.quorum(placement);
        placement.place(&self.inner.repo, key, replicas, self.inner.config.fallbacks)
    }

    /// The owners of `key` in the maps before `placement`'s whose keys are still moving,
    /// that are not its owners now.
    pub(crate) fn old_owners(&self, placement: &Placement, key: Key<'_>) -> Vec<NodeId> {
        if placement.before().is_empty() || planted!(self.inner.bug, OldOwnersForgotten) {
            return Vec::new();
        }
        placement.old_owners(&self.inner.repo, key, self.inner.config.replicas)
    }

    /// How many owners of `key` did not answer, among `silent`, in the first map before
    /// `placement`'s where `W` or more of them did not: a key found nowhere may have been
    /// acknowledged on them. `None` if there is none.
    pub(crate) fn silent_before(
        &self,
        placement: &Placement,
        key: Key<'_>,
        silent: &[NodeId],
    ) -> Option<usize> {
        if placement.before().is_empty() || planted!(self.inner.bug, OldOwnersForgotten) {
            return None;
        }
        let by_map = placement.owners_by_map(&self.inner.repo, key, self.inner.config.replicas);
        by_map.iter().skip(1).find_map(|owners| {
            let writes = self.inner.config.writes.clamp(1, owners.len().max(1));
            let count = owners.iter().filter(|o| silent.contains(o)).count();
            (count >= writes).then_some(count)
        })
    }

    /// Fails if there is no store node.
    pub(crate) fn check_nodes(placement: &Placement) -> Result<(), StoreError> {
        if placement.is_empty() {
            return Err(StoreError::failed("the map holds no store node"));
        }
        Ok(())
    }
}

impl<T: Transport, M: ClusterMap> ObjectBackend for ReplicatedObjects<T, M> {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        let written = self.write(Namespace::PUBLIC, ty, id, bytes, None).await?;
        Ok(written.put)
    }

    async fn put_frame(
        &self,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Vec<u8>,
    ) -> Result<Put, StoreError> {
        let written = self
            .write(Namespace::PUBLIC, ty, id, bytes, Some(frame))
            .await?;
        Ok(written.put)
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        self.read(Namespace::PUBLIC, id)
            .await
            .map(|found| found.map(|f| f.stored))
    }

    async fn frame(&self, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.read(Namespace::PUBLIC, id)
            .await
            .map(|found| found.map(|f| f.frame))
    }

    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        let held = self.holds(Namespace::PUBLIC, &[id]).await?;
        Ok(held.first().copied().unwrap_or(false))
    }

    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        let set = self.set_all(vec![(key, value)]).await?;
        set.into_iter()
            .next()
            .ok_or_else(|| StoreError::failed("no answer for the record"))
    }

    async fn set_records(
        &self,
        records: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<SetOnce>, StoreError> {
        self.set_all(records).await
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        urd_store::check_key(key)?;
        self.read_record(key).await
    }

    async fn records(&self, keys: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        urd_store::check_keys(keys)?;
        self.read_records(keys).await
    }

    async fn put_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> Result<Put, StoreError> {
        Ok(self.write(ns, ty, id, bytes, None).await?.put)
    }

    async fn put_frame_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Vec<u8>,
    ) -> Result<Put, StoreError> {
        Ok(self.write(ns, ty, id, bytes, Some(frame)).await?.put)
    }

    async fn get_in(&self, ns: &Namespace, id: Hash) -> Result<Option<Stored>, StoreError> {
        self.read(ns, id).await.map(|found| found.map(|f| f.stored))
    }

    async fn frame_in(&self, ns: &Namespace, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.read(ns, id).await.map(|found| found.map(|f| f.frame))
    }

    async fn has_in(&self, ns: &Namespace, id: Hash) -> Result<bool, StoreError> {
        let held = self.holds(ns, &[id]).await?;
        Ok(held.first().copied().unwrap_or(false))
    }

    async fn has_many_in(&self, ns: &Namespace, ids: &[Hash]) -> Result<Vec<bool>, StoreError> {
        self.holds(ns, ids).await
    }

    async fn regions_held(&self) -> Result<Vec<RegionId>, StoreError> {
        self.all_regions().await
    }

    async fn drop_region(&self, region: &RegionId) -> Result<(), StoreError> {
        self.drop_region_everywhere(region).await
    }

    async fn make_bubble(&self, bubble: &BubbleId) -> Result<(), StoreError> {
        self.make_bubble_everywhere(bubble).await
    }

    async fn open_bubbles(&self, bubbles: &[BubbleId]) -> Result<(), StoreError> {
        self.open_bubbles_everywhere(bubbles).await;
        Ok(())
    }

    async fn drop_bubbles(&self, bubbles: &[BubbleId]) -> Result<(), StoreError> {
        self.drop_bubbles_everywhere(bubbles).await
    }

    async fn restore_bubble(&self, bubble: &BubbleId) -> Result<bool, StoreError> {
        self.restore_bubble_everywhere(bubble).await
    }

    async fn remove_bubbles(&self, bubbles: &[BubbleId]) -> Result<(), StoreError> {
        self.remove_bubbles_everywhere(bubbles).await
    }

    async fn bubbles_in_trash(&self) -> Result<Vec<BubbleId>, StoreError> {
        self.all_in_trash().await
    }

    async fn bubble_bytes(&self, bubble: &BubbleId) -> Result<u64, StoreError> {
        self.all_bubble_bytes(bubble).await
    }
}
