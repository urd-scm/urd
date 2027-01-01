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
//! # Records
//!
//! A record lives on the owners of its key, as an object does on those of its id, but on
//! them alone: never on a fallback. A call of [`set_records`](ObjectBackend::set_records)
//! cuts its records into **runs**: the longest stretches of records, in their order, whose
//! keys have the same owners. Each run is written in three steps:
//!
//! 1. its keys are read from its owners, all at once, until `R − W + 1` of them answered
//!    (and [`Config::grace`] more for the others). A record acknowledged is durable on `W`
//!    owners, so at least one of any `R − W + 1` owners holds it: if one holds a key with
//!    another value, the run stops before that record, which answers
//!    [`StoreError::RecordConflict`]. Fewer answers, and the call fails: no value could be
//!    known to be absent;
//! 2. the records before that are written to the run's **decider**, the owner with the
//!    lowest number (or, if it fails, the next): one request, which stores each record in
//!    order or finds it set, and stops at the first that holds another value;
//! 3. then to the other owners at once, with the records the decider set, until `W`
//!    copies, the decider's among them, are durable. An owner that fails is left out, with
//!    no fallback and no hint: a record on a fallback could be missed by the first step's
//!    reads. So a record is acknowledged only with `W` owners up; it reaches an owner that
//!    lacked it when a read finds it on `W` others (below).
//!
//! The next run starts only once the one before is durable on `W` owners. So the promise of
//! `set_records` holds across nodes: **no record is durable on any node before every record
//! before it is durable on `W` owners.** Within a run, each node sets the run's records in
//! order, each of its transactions durable after the one before, so a node holds a record
//! only with the records before it. A reader that finds a record on an owner finds each
//! record before it too, as long as fewer than `W` of its owners are lost.
//!
//! A value acknowledged is never answered otherwise, and another value for its key is
//! refused: step 1 meets it. The decider settles races between writers of two values at
//! once: each asks the same decider first, which takes one value and refuses the others; a
//! writer refused writes nothing else. What this does not settle: a writer that stopped
//! between steps 2 and 3, its call failed, may leave a value on the decider alone; if the
//! decider is then down while another writer sets another value for the key, two values
//! are stored, one of them never acknowledged, and a read that meets both fails rather
//! than choose. Records carry facts that recomputing gives again, so two values for a key
//! are a bug elsewhere.
//!
//! A read of records asks the first owner of each key, all keys of one node in one request;
//! then, for the keys not found, every other owner of each at once. When two owners answer
//! a value, the values are compared. A key found nowhere is absent only if fewer than `W`
//! of its owners did not answer: then `R − W + 1` answered without it, and a record
//! acknowledged is on `W` owners.
//!
//! A value found on `W` owners or more, after an owner said it lacked it, is written back
//! to that owner; a value found on fewer is not. Such a record may be one of a run that a
//! writer left on its decider alone when it stopped, and writing it elsewhere without the
//! records before it would break the order: once on `W` owners, every record before it is
//! on `W` owners too, and the repair loses nothing of the order.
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
                #[cfg(feature = "bugs")]
                bug: None,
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
            Some(placement) if placement.epoch() == map.epoch => placement.clone(),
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
