//! Anti-entropy: each store node brings every owner of what it holds to the full set, in
//! the background, as Dynamo, Cassandra and Riak do with trees of digests.
//!
//! A write answers once `W` of its `R` owners hold it; hinted handoff and read repair bring
//! the others along, but an owner that was down past its hints, lost its disk, or holds a
//! damaged copy stays short until something reads that very object. Objects are immutable
//! and named by their hash, so two copies never disagree on bytes, and bringing two nodes
//! together is a union of sets, with no versions and no conflicts.
//!
//! # Digests
//!
//! Each node keeps, for each repository, each set ([`Set`]: the objects of a namespace, or
//! its records) and each other store node it shares owners with, a tree of digests of what
//! both should hold (see [`crate::digest`]): the objects of that set of which both are
//! owners in the map, less the copies it found damaged. Two nodes in sync agree at the
//! root; where they differ, a few levels of the tree find the leaves that do.
//!
//! The trees are kept up to date from what the stores list: a write that stores an object
//! marks its leaf stale, and before the trees are compared, each stale leaf is computed
//! again from the store's listing of its range of ids. The listing is the one truth: a
//! digest is never more than a cache of it, so no put can count twice, and a write that
//! stored nothing changes nothing.
//!
//! # Rounds
//!
//! A round is run by one node, with one peer ([`StoreNode::round`]):
//!
//! 1. it asks the peer for the roots of the sets it holds live, for this node
//!    ([`Request::Sets`]), and compares them with its own;
//! 2. for each set whose roots differ, it asks for the digests of the children of the nodes
//!    that differ, level after level ([`Request::Digest`]), down to the leaves that differ;
//! 3. it asks for what the peer holds in those leaves ([`Request::Ids`]) and lists its own;
//! 4. it pulls what it lacks, in batches, with the store service's reads, checks each
//!    object's hash, and keeps it once durable; then it asks the peer to do the same from
//!    it ([`Request::Pull`]). Nothing is pushed unasked: each node takes only what it
//!    checked itself.
//!
//! What a round sends is bounded by the differences: the roots of the sets, the digests of
//! the levels above the leaves that differ, and the ids of those leaves, not the ids of all.
//!
//! Records are compared the same way, each a term of its key and its value. A record one
//! node lacks is copied to it, set once like any record; a key that holds two values on two
//! nodes is never overwritten: the round notes it, counts it and leaves it.
//!
//! # Namespaces
//!
//! A round covers only the namespaces both nodes hold live: the public namespace of every
//! repository, which is never dropped, and each region or bubble both hold and neither
//! dropped, put in the trash or removed. A pull checks again, under the repository's gate,
//! that its namespace is live before it keeps anything, so that a drop that comes in the
//! middle of a round is never undone. A node that missed a drop keeps its copy; which
//! namespaces are live is the directory's to say, later.
//!
//! # Damaged copies
//!
//! A scrubber re-reads each object a node holds, slowly, and re-hashes it; a read of the
//! store service that meets a damaged copy says so too. A damaged copy is marked, durably,
//! in the repository's metadata store, under [`DAMAGED_PREFIX`]: the node no longer serves
//! it nor counts it in its digests, so the next round pulls a good copy, and the store
//! replaces the damaged frame with it. The mark goes once a good copy is back.
//!
//! # A crash at any point
//!
//! The objects and records a round pulls are kept as any write is, each durable before it
//! counts: a crash in the middle of a round leaves what was kept, and the next round pulls
//! the rest. A damaged mark is durable before the copy leaves the digests; a crash before
//! it leaves the copy to be found again.
//!
//! The trees live in memory. A node that closes a repository cleanly writes them to its
//! metadata store, and the mark that they are whole last ([`CLEAN_KEY`]); opening the
//! repository reads them, and deletes that mark, durably, before any write. So after a
//! crash the mark is absent, the trees are built again by a scan of the stores, and no
//! digest a node compares ever disagrees with what it holds.
//!
//! # Budget
//!
//! Rounds run one at a time on each node, with each peer at an interval
//! ([`Entropy::every`]), the lower node of each pair first, each a little early or late so
//! that nodes do not fall into step. Pulls, and the scrubber's reads, are paced by token
//! buckets of their own, in bytes and objects per second ([`Entropy`]), so that reads and
//! writes in the foreground keep their latency.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::RwLock;
use tokio::time::Instant;
use urd_env::Env;

use crate::RepoKey;
use crate::bucket::Bucket;
use crate::digest::Secret;
use crate::map::{ClusterMap, Map, NodeId};
use crate::message::{Request, Response};
use crate::node::StoreNode;
use crate::sets::Sets;
use crate::transport::{Transport, Unreachable};

pub use crate::message::{Pulled, Set};

/// What every key of a node's anti-entropy in a repository's metadata store starts with.
pub const ENTROPY_PREFIX: &[u8] = b"entropy/";

/// What the key of a damaged copy starts with: then its namespace, encoded as a hint's
/// (see [`crate::node`]), then its id (32 bytes). An empty value.
pub const DAMAGED_PREFIX: &[u8] = b"entropy/damaged/";

/// What the keys of the trees a node wrote at a clean close start with: then the set (a
/// byte, 0 for objects and 1 for records, and its namespace), the peer's number (8 bytes,
/// big-endian) and the part (2 bytes, big-endian). The value: the leaves of that part, as
/// [`crate::digest::Tree::encode`] writes them.
pub const TREE_PREFIX: &[u8] = b"entropy/tree/";

/// The key of the mark that the trees written are whole: the epoch of the map they were
/// computed in (8 bytes, big-endian), the check of the secret (8 bytes) and `R` (8 bytes).
pub const CLEAN_KEY: &[u8] = b"entropy/clean";

/// How a node runs its anti-entropy.
#[derive(Clone, Debug)]
pub struct Entropy {
    /// The secret of the cluster, which keys the digests: the same on every node.
    pub secret: Secret,
    /// `R`: the owners of each key, as the writers place them. 3 by default.
    pub replicas: usize,
    /// How often a node runs a round with each peer. 10 minutes by default.
    pub every: Duration,
    /// How long a call of a round waits for the peer's answer. 30 s by default.
    pub timeout: Duration,
    /// The bytes per second a node pulls at most. 32 MiB by default.
    pub pull_bytes: u64,
    /// The objects per second a node pulls at most. 4,000 by default.
    pub pull_objects: u64,
    /// The bytes per second the scrubber reads at most. 8 MiB by default.
    pub scrub_bytes: u64,
    /// The objects per second the scrubber reads at most. 1,000 by default.
    pub scrub_objects: u64,
    /// How long the scrubber rests after a pass over every object. As [`every`](Self::every)
    /// by default.
    pub scrub_rest: Duration,
    /// Whether the scrubber runs. Yes by default.
    pub scrub: bool,
}

impl Entropy {
    /// The defaults, with the secret `secret`.
    pub fn new(secret: Secret) -> Self {
        Self {
            secret,
            replicas: 3,
            every: Duration::from_mins(10),
            timeout: Duration::from_secs(30),
            pull_bytes: 32 << 20,
            pull_objects: 4000,
            scrub_bytes: 8 << 20,
            scrub_objects: 1000,
            scrub_rest: Duration::from_mins(10),
            scrub: true,
        }
    }
}

/// What a node's anti-entropy did since it started.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Metrics {
    /// The rounds it ran.
    pub rounds: u64,
    /// The rounds that ended with both nodes holding the same, but for records that hold
    /// two values.
    pub clean_rounds: u64,
    /// The rounds that failed: the peer did not answer, or a store failed.
    pub failed_rounds: u64,
    /// The leaves that differed, over all rounds.
    pub leaves_differing: u64,
    /// The objects it pulled and kept.
    pub objects_pulled: u64,
    /// The bytes of their frames.
    pub bytes_pulled: u64,
    /// The frames it pulled that failed their check, and were not kept.
    pub pulls_refused: u64,
    /// The frames it pulled of a type this version does not know, as a node of a newer
    /// version sends them: not damage, and not kept.
    pub pulls_foreign: u64,
    /// The frames a pull handed to the store that the store refused: none, as each is
    /// checked first.
    pub store_refused: u64,
    /// The records it copied from a peer.
    pub records_copied: u64,
    /// The keys it found holding two values, each once, over all rounds.
    pub record_disagreements: u64,
    /// The last of them, for the eyes of people.
    pub disagreements: Vec<String>,
    /// The damaged copies it found, by the scrubber or by reads.
    pub damaged_found: u64,
    /// The damaged copies a good copy replaced.
    pub damaged_healed: u64,
    /// The objects the scrubber read.
    pub objects_scrubbed: u64,
    /// The passes of the scrubber over every object.
    pub scrub_passes: u64,
    /// The trees it built by a scan, as after a crash.
    pub rebuilds: u64,
    /// The records its refreshes of the trees read again: those of the leaves that
    /// records set since changed, not every record.
    pub records_reread: u64,
    /// The bytes of the messages of its rounds, beyond the frames of the objects.
    pub exchanged: u64,
    /// For each peer with which a round was ever clean, how long ago the last one ended.
    pub since_clean: Vec<(NodeId, Duration)>,
    /// The bytes the trees of digests take in memory now.
    pub tree_bytes: u64,
    /// The leaves of those trees that hold something, over all sets and peers.
    pub tree_leaves: u64,
}

/// The most disagreements of records [`Metrics::disagreements`] keeps.
const DISAGREEMENTS_KEPT: usize = 64;

/// The most records found holding two values a node remembers, to count each once: past
/// them, no more are counted.
const DISAGREEING_KEPT: usize = 65_536;

/// What one round did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Round {
    /// The sets both nodes hold live, compared.
    pub sets: u64,
    /// Those whose roots differed.
    pub sets_differing: u64,
    /// The leaves that differed.
    pub leaves_differing: u64,
    /// What the node pulled from the peer.
    pub pulled: Pulled,
    /// What the peer pulled from the node, as it answered.
    pub pushed: Pulled,
    /// The bytes of the messages of the round, the peer's pulls with them, beyond the
    /// frames of the objects.
    pub exchanged: u64,
}

impl Round {
    /// Whether it ended with both nodes holding the same, but for records that hold two
    /// values: nothing was refused nor missed on either side.
    pub fn is_clean(&self) -> bool {
        let clean = |p: &Pulled| p.refused == 0 && p.missed == 0;
        clean(&self.pulled) && clean(&self.pushed)
    }
}

/// A transport, as a node keeps it: calls boxed, so that the node's type does not name it.
pub(crate) trait Caller: Send + Sync {
    fn send(
        &self,
        node: NodeId,
        request: Request,
    ) -> Pin<Box<dyn Future<Output = Result<Response, Unreachable>> + Send + '_>>;
}

impl<T: Transport> Caller for T {
    fn send(
        &self,
        node: NodeId,
        request: Request,
    ) -> Pin<Box<dyn Future<Output = Result<Response, Unreachable>> + Send + '_>> {
        Box::pin(self.call(node, request))
    }
}

/// A node's anti-entropy: its settings, how it reaches the map and its peers, its trees,
/// and what it did.
pub(crate) struct Keeper {
    pub(crate) config: Entropy,
    map: Box<dyn Fn() -> Arc<Map> + Send + Sync>,
    caller: Box<dyn Caller>,
    pub(crate) sets: Sets,
    metrics: Mutex<Counts>,
    pub(crate) pulls: Bucket,
    pub(crate) scrubs: Bucket,
    /// The gate of each repository: writes pass it shared, a drop of a namespace and a
    /// clean close alone.
    gates: Mutex<BTreeMap<RepoKey, Arc<RwLock<()>>>>,
    /// Where the scrubber goes on.
    pub(crate) scrub_at: Mutex<Option<crate::scrub::Cursor>>,
}

/// What a node's anti-entropy did, as it counts it.
#[derive(Default)]
struct Counts {
    metrics: Metrics,
    last_clean: BTreeMap<NodeId, Instant>,
    /// The records found holding two values, each counted once.
    disagreeing: BTreeSet<(RepoKey, Vec<u8>)>,
}

impl Keeper {
    pub(crate) fn new<M: ClusterMap, T: Transport>(map: M, transport: T, config: Entropy) -> Self {
        Self {
            pulls: Bucket::new(config.pull_bytes, config.pull_objects),
            scrubs: Bucket::new(config.scrub_bytes, config.scrub_objects),
            config,
            map: Box::new(move || map.current()),
            caller: Box::new(transport),
            sets: Sets::default(),
            metrics: Mutex::default(),
            gates: Mutex::default(),
            scrub_at: Mutex::default(),
        }
    }

    /// The map now.
    pub(crate) fn map(&self) -> Arc<Map> {
        (self.map)()
    }

    /// Sends `request` to `node`, within the time limit of a round's calls.
    pub(crate) async fn call(
        &self,
        node: NodeId,
        request: Request,
    ) -> Result<Response, Unreachable> {
        let call = self.caller.send(node, request);
        match tokio::time::timeout(self.config.timeout, call).await {
            Ok(answer) => answer,
            Err(_) => Err(Unreachable {
                node,
                why: "no answer in time".to_owned(),
            }),
        }
    }

    /// The gate of `repo`.
    pub(crate) fn gate(&self, repo: &RepoKey) -> Arc<RwLock<()>> {
        let mut gates = self.gates.lock().unwrap_or_else(PoisonError::into_inner);
        gates.entry(*repo).or_default().clone()
    }

    /// Counts what `count` says, under the lock.
    pub(crate) fn count(&self, count: impl FnOnce(&mut Metrics)) {
        count(&mut self.counts().metrics);
    }

    /// Notes the record `key` of `repo` found holding two values, said as `what`: counted
    /// once for each key, whichever rounds meet it. Whether it was not noted before.
    pub(crate) fn disagreement(&self, repo: &RepoKey, key: &[u8], what: String) -> bool {
        let mut counts = self.counts();
        if counts.disagreeing.len() >= DISAGREEING_KEPT
            || !counts.disagreeing.insert((*repo, key.to_vec()))
        {
            return false;
        }
        let metrics = &mut counts.metrics;
        metrics.record_disagreements += 1;
        if metrics.disagreements.len() == DISAGREEMENTS_KEPT {
            metrics.disagreements.remove(0);
        }
        metrics.disagreements.push(what);
        true
    }

    /// Notes the round with `peer` that ended as `round` says.
    pub(crate) fn note_round(&self, peer: NodeId, round: Option<&Round>) {
        let mut counts = self.counts();
        counts.metrics.rounds += 1;
        match round {
            Some(round) => {
                let metrics = &mut counts.metrics;
                metrics.leaves_differing += round.leaves_differing;
                metrics.exchanged += round.exchanged;
                if round.is_clean() {
                    metrics.clean_rounds += 1;
                    counts.last_clean.insert(peer, Instant::now());
                }
            }
            None => counts.metrics.failed_rounds += 1,
        }
    }

    /// What it did so far.
    pub(crate) fn metrics(&self) -> Metrics {
        let counts = self.counts();
        let mut metrics = counts.metrics.clone();
        let now = Instant::now();
        metrics.since_clean = counts
            .last_clean
            .iter()
            .map(|(peer, at)| (*peer, now.saturating_duration_since(*at)))
            .collect();
        let (bytes, leaves) = self.sets.size();
        metrics.tree_bytes = bytes as u64;
        metrics.tree_leaves = leaves as u64;
        metrics
    }

    fn counts(&self) -> MutexGuard<'_, Counts> {
        self.metrics.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// When a node runs its first round with `peer`, after it starts: the lower of the two
/// first, a quarter of the interval in, the other at three quarters, each jittered.
fn first_round(me: NodeId, peer: NodeId, every: Duration) -> Duration {
    let base = if me < peer { every / 4 } else { every * 3 / 4 };
    jittered(base, me, peer, 0)
}

/// `base`, moved by up to a tenth of it either way, by a digest of the pair and of `n`:
/// the same from run to run, and different for each pair and each round.
fn jittered(base: Duration, me: NodeId, peer: NodeId, n: u64) -> Duration {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"urd entropy jitter\0");
    hasher.update(&me.get().to_le_bytes());
    hasher.update(&peer.get().to_le_bytes());
    hasher.update(&n.to_le_bytes());
    let bytes = hasher.finalize();
    let draw = u64::from_le_bytes(bytes.as_bytes()[..8].try_into().unwrap_or_default());
    // In thousandths of the base, from 900 to 1,100.
    let thousandths = 900 + u32::try_from(draw % 201).unwrap_or(0);
    base * thousandths / 1000
}

impl<E: Env> StoreNode<E> {
    /// Runs the node's anti-entropy until the future is dropped: rounds with each peer at
    /// the interval of its settings, and the scrubber. Does nothing on a node without
    /// anti-entropy ([`StoreNode::with_entropy`]).
    pub async fn run_entropy(self) {
        let Some(keeper) = self.keeper().cloned() else {
            return;
        };
        let rounds = self.rounds(&keeper);
        let scrub = self.scrub_forever(&keeper);
        futures_util::future::join(rounds, scrub).await;
    }

    /// Runs rounds with each peer in turn, each at its time, one at a time.
    async fn rounds(&self, keeper: &Keeper) {
        let every = keeper.config.every;
        let start = Instant::now();
        let mut next: BTreeMap<NodeId, Instant> = BTreeMap::new();
        let mut n = 0u64;
        loop {
            let placement = crate::place::Placement::new(&keeper.map());
            let peers: Vec<NodeId> = placement.nodes().filter(|p| *p != self.id()).collect();
            next.retain(|peer, _| peers.contains(peer));
            for peer in &peers {
                next.entry(*peer)
                    .or_insert_with(|| start + first_round(self.id(), *peer, every));
            }
            let Some((peer, at)) = next
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(p, a)| (*p, *a))
            else {
                tokio::time::sleep(every).await;
                continue;
            };
            tokio::time::sleep_until(at).await;
            // A failed round is counted; the next comes at its time.
            let _ = self.round(peer).await;
            n += 1;
            next.insert(peer, Instant::now() + jittered(every, self.id(), peer, n));
        }
    }

    /// What the node's anti-entropy did so far; `None` on a node without it.
    pub fn entropy_metrics(&self) -> Option<Metrics> {
        self.keeper().map(|keeper| keeper.metrics())
    }
}
