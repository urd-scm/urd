//! A repository's metadata store as a group: [`RaftMeta`].
//!
//! A group runs alone, as a server alone runs every repository's ([`Start::Alone`]), or as
//! one replica among the `meta` nodes of a cluster ([`Start::Members`], [`Start::Join`]),
//! reaching the others over the node's links ([`ClusterLinks`]). The reads and the writes
//! of a replica that does not lead go to the leader: see the module `serve`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use openraft::async_runtime::WatchReceiver as _;
use openraft::impls::ProgressResponder;
use openraft::raft::ClientWriteResult;
use openraft::storage::{LogState, RaftLogStorage as _, RaftStateMachine as _};
use openraft::type_config::alias::OneshotReceiverOf;
use openraft::{ChangeMembers, Config, Raft, ServerState, SnapshotPolicy};
use tokio::sync::mpsc;
use urd_env::{Env, Fs as _};
use urd_meta::{Limits, LocalMeta, LocalOptions, MetaError, Txn};

use crate::applied::{self, Applied};
#[cfg(feature = "bugs")]
use crate::bug::Bug;
use crate::clock;
use crate::links::{GroupId, Links};
use crate::log::{BeforeFlush, LogStore};
use crate::machine::StateMachine;
use crate::network::{Peers, SnapshotSending};
use crate::node::NodeInfo;
use crate::transfer::Receiver;
use crate::types::{GroupTypes, LogId, Membership, Request, Vote};

/// The name of the group's directory, in the store's directory.
pub const GROUP_DIR: &str = "raft";

/// How long an opening waits for the group to elect its one voter and catch up.
const READY_WAIT: Duration = Duration::from_secs(120);

/// The most transactions handed to the consensus at once.
const MAX_SUBMIT: usize = 4096;

/// The share of a leader's lease that a linearizable read on it trusts, in percent: a read
/// served on a quorum's acknowledgement older than this share of the lease asks a quorum
/// again, as `ReadIndex` does.
///
/// # The margin against the drift of clocks
///
/// A follower that took a heartbeat grants no vote to another candidate for the lease,
/// counted on its own clock from when the heartbeat came. The leader counts from when it
/// sent the heartbeat, on its own clock, which is earlier. If the leader's clock runs slow
/// by a fraction `ρl` and a follower's fast by `ρf`, the follower's promise lasts
/// `lease / (1 + ρf)` of real time and the leader's trust `share × lease / (1 − ρl)`; the
/// read is safe while `share ≤ (1 − ρl) / (1 + ρf)`. At 80%, clocks may each drift up to
/// 10% from real time ((1 − 0.1) / (1 + 0.1) ≈ 0.82), far beyond what a running machine's
/// clock does. The simulation skews clocks within that bound (see [`crate::Skew`]).
pub const LEASE_MARGIN: u32 = 80;

/// How a group starts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Start {
    /// A group of one voter, this node, as a server alone runs each repository's: made so
    /// if new, and opened once this node leads it and applied its log.
    #[default]
    Alone,
    /// A replica of a cluster's group whose first voters are these: a new replica writes
    /// them as its first entry (every one of them writes the same, at the same place), and
    /// opens without waiting for a leader.
    Members(BTreeMap<u64, NodeInfo>),
    /// A replica the group's leader adds: opened with no membership of its own, it waits
    /// for the leader to reach it.
    Join,
}

/// The links of a group's node to the other nodes of a cluster, and the group's id there.
#[derive(Clone)]
pub struct ClusterLinks {
    /// The node's links.
    pub links: Arc<dyn Links>,
    /// The group's id in the cluster.
    pub group: GroupId,
}

impl fmt::Debug for ClusterLinks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClusterLinks")
            .field("group", &self.group)
            .finish_non_exhaustive()
    }
}

/// The timers of the consensus, in milliseconds. A leader's lease is the longest election
/// timeout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    /// Between two heartbeats of a leader.
    pub heartbeat: u64,
    /// The shortest time without a leader's message before a follower stands for election.
    pub election_min: u64,
    /// The longest: also the leader's lease.
    pub election_max: u64,
}

impl Default for Timing {
    /// Heartbeats every 50 ms, elections after 150 to 300 ms.
    fn default() -> Self {
        Self {
            heartbeat: 50,
            election_min: 150,
            election_max: 300,
        }
    }
}

/// How a group is opened.
#[derive(Clone, Debug)]
pub struct GroupOptions {
    /// The node that a store converted now belongs to. A group made before keeps the node
    /// its log names.
    pub node: u64,
    /// What the membership says of this node: its address and roles. The unknown
    /// `NodeInfo` (the default) leaves the membership as it is.
    pub info: NodeInfo,
    /// The options of the store. It always defers durability: the log is what is durable.
    pub meta: LocalOptions,
    /// The entries applied between two snapshots. 10,000 by default.
    pub snapshot_every: u64,
    /// The entries kept in the log before the last snapshot: the log holds at most about
    /// `snapshot_every + keep_logs` entries. 1,000 by default.
    pub keep_logs: u64,
    /// How the group starts.
    pub start: Start,
    /// The links to the other nodes, for a group of a cluster.
    pub cluster: Option<ClusterLinks>,
    /// The timers of the consensus.
    pub timing: Timing,
    /// How snapshots are sent to nodes behind.
    pub sending: SnapshotSending,
    /// A deliberate bug, for the tests that check that the simulation catches it.
    #[cfg(feature = "bugs")]
    pub bug: Bug,
}

impl GroupOptions {
    /// The default options, for the node `node`.
    pub fn new(node: u64) -> Self {
        Self {
            node,
            info: NodeInfo::default(),
            meta: LocalOptions::default(),
            snapshot_every: 10_000,
            keep_logs: 1_000,
            start: Start::Alone,
            cluster: None,
            timing: Timing::default(),
            sending: SnapshotSending::default(),
            #[cfg(feature = "bugs")]
            bug: Bug::None,
        }
    }
}

/// A repository's metadata store as the state of a group that agrees on a log of its
/// transactions: see the [crate documentation](crate). Cheap to clone: clones share one
/// group.
pub struct RaftMeta<E: Env> {
    pub(crate) inner: Arc<Inner<E>>,
}

impl<E: Env> Clone for RaftMeta<E> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<E: Env> fmt::Debug for RaftMeta<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RaftMeta")
            .field("log", &self.inner.log)
            .finish_non_exhaustive()
    }
}

/// The answer of the consensus to a transaction submitted.
pub(crate) type Answered = OneshotReceiverOf<GroupTypes, ClientWriteResult<GroupTypes>>;

pub(crate) type Submission = (
    Request,
    ProgressResponder<GroupTypes, ClientWriteResult<GroupTypes>>,
);

pub(crate) struct Inner<E: Env> {
    pub(crate) env: E,
    pub(crate) raft: Raft<GroupTypes, StateMachine<E>>,
    pub(crate) meta: LocalMeta<E>,
    pub(crate) log: LogStore<E>,
    pub(crate) limits: Limits,
    converted: bool,
    addressed: bool,
    /// The group's directory.
    pub(crate) dir: PathBuf,
    /// The links to the other nodes, for a group of a cluster.
    pub(crate) cluster: Option<ClusterLinks>,
    /// What this node receives of a snapshot.
    pub(crate) receiver: Receiver,
    /// How long a linearizable read trusts a quorum's acknowledgement: see [`LEASE_MARGIN`].
    pub(crate) lease: Duration,
    /// What the group applied, for the reads that wait for it.
    pub(crate) applied: Arc<Applied>,
    /// The queue of the task that hands transactions to the consensus, in order: `None`
    /// once closed.
    pub(crate) queue: Mutex<Option<mpsc::UnboundedSender<Submission>>>,
    /// The end of that task, which the close awaits.
    submitter: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The answer of the close, once made.
    closed: tokio::sync::Mutex<Option<Result<(), MetaError>>>,
    #[cfg(feature = "bugs")]
    pub(crate) bug: Bug,
}

/// What a group is now, as this node sees it: for the reconciling of memberships, and for
/// the checks of the simulation.
#[derive(Clone, Debug)]
pub struct GroupStatus {
    /// This node.
    pub node: u64,
    /// The term this node is in.
    pub term: u64,
    /// The last vote made durable here: a leader is told apart by its term and its node
    /// (a term may see several, the greater one winning), and a replica's vote never goes
    /// back.
    pub vote: Vote,
    /// Whether this node leads the group.
    pub leading: bool,
    /// The leader this node knows, if any.
    pub leader: Option<u64>,
    /// The membership in effect on this node, and the entry that brought it.
    pub membership: Membership,
    /// The entry that brought it.
    pub membership_log_id: Option<LogId>,
    /// The last membership this node knows committed.
    pub committed_membership: Membership,
    /// The entry that brought it.
    pub committed_membership_log_id: Option<LogId>,
    /// The last entry applied here.
    pub applied: Option<LogId>,
    /// The index of the last entry of the log here.
    pub last_log_index: Option<u64>,
    /// On the leader: the last entry each other node is known to hold.
    pub matched: BTreeMap<u64, Option<LogId>>,
    /// Whether the consensus stopped.
    pub stopped: bool,
}

impl GroupStatus {
    /// The voters of the membership in effect, of every configuration of a joint one.
    pub fn voters(&self) -> BTreeSet<u64> {
        self.membership.voter_ids().collect()
    }

    /// Whether the membership in effect is joint: a change under way.
    pub fn joint(&self) -> bool {
        self.membership.get_joint_config().len() > 1
    }
}

impl<E: Env> RaftMeta<E> {
    /// Opens the store in `dir` as the state of its group, as `options.start` says: alone,
    /// a group of one voter, it converts a store that has no group yet in place, making its
    /// log beside it (in `dir/raft/`), and makes a new store if `dir` has none; it returns
    /// once the group elected its voter and applied every entry its log holds. A replica of
    /// a cluster's group returns once it runs, leader or not.
    ///
    /// A conversion moves no data: the store's state becomes the state before the first
    /// entry of the log. It is durable and whole or not at all (see
    /// [`LogStore::make_if_missing`]); a later opening finds the group and converts nothing.
    ///
    /// A group alone whose voter the membership does not know (the layout before nodes had
    /// addresses: see the crate's module `codec`) gets `options.info` as its voter's, if
    /// known: an entry of the log, the membership with that node, which the group commits
    /// and applies as any entry. A crash before it is durable leaves the membership as it
    /// was, and the next opening writes it again; after, nothing is written again.
    ///
    /// Spawns tasks with `tokio::spawn`: call it inside a tokio runtime.
    ///
    /// # Errors
    ///
    /// If the store or the log fails, or the group does not start.
    pub async fn open(env: E, dir: &Path, options: GroupOptions) -> Result<Self, MetaError> {
        let store = dir.join(urd_meta::LOCAL_FILE);
        let existed = exists(&env, &store).await.map_err(disk)?;
        let meta_options = LocalOptions {
            defer: true,
            ..options.meta.clone()
        };
        let meta = LocalMeta::open(env.clone(), dir, meta_options).await?;
        match Self::start(env, dir, &options, meta.clone(), existed).await {
            Ok(group) => Ok(group),
            Err(error) => {
                // The error to report is the first one; the store held nothing back.
                let _ = meta.close().await;
                Err(error)
            }
        }
    }

    /// Makes the log if the store has none, opens it, starts the consensus over the log
    /// and the store, and starts the group as `options.start` says.
    async fn start(
        env: E,
        dir: &Path,
        options: &GroupOptions,
        meta: LocalMeta<E>,
        existed: bool,
    ) -> Result<Self, MetaError> {
        let group_dir = dir.join(GROUP_DIR);
        let (fs, at, node) = (env.fs().clone(), group_dir.clone(), options.node);
        let made = env
            .blocking(move || LogStore::<E>::make_if_missing(&fs, &at, node))
            .await
            .map_err(disk)?;
        let log = LogStore::open(env.clone(), &group_dir)
            .await
            .map_err(disk)?;
        let mut machine = StateMachine::new(env.clone(), meta.clone(), group_dir.clone())
            .await
            .map_err(disk)?;
        // What a crash left of snapshots being received, of no use now, goes.
        let (applied, _) = machine.applied_state().await.map_err(disk)?;
        let (fs, at) = (env.fs().clone(), group_dir.clone());
        env.blocking(move || crate::transfer::tidy(&fs, &at, applied))
            .await
            .map_err(disk)?;
        #[cfg(feature = "bugs")]
        let machine = machine.with_bug(options.bug);
        let node = log.node();
        let config = Arc::new(config(options)?);
        let network = Peers::new(
            env.clone(),
            options
                .cluster
                .as_ref()
                .map(|cluster| cluster.links.clone()),
            options.cluster.as_ref().map_or(0, |cluster| cluster.group),
            options.sending,
        );
        // The seed of the consensus's randomness: the tasks it spawns draw from it.
        let seed = env.random_u64().map_err(disk)?;
        let started =
            clock::Runtime::scope(seed, Raft::new(node, config, network, log.clone(), machine));
        let raft = started.await.map_err(internal)?;
        let addressed = match begin(&raft, node, options).await {
            Ok(addressed) => addressed,
            Err(error) => {
                let _ = raft.shutdown().await;
                log.close().await;
                return Err(error);
            }
        };
        let (queue, submissions) = mpsc::unbounded_channel();
        let submitter = clock::spawn(submit_in_order(raft.clone(), submissions));
        // Once the group is ready, so that nothing else waits on the metrics with it.
        let applied = Arc::new(Applied::default());
        clock::spawn(applied::relay(raft.metrics(), applied.clone()));
        let lease = Duration::from_millis(options.timing.election_max) * LEASE_MARGIN / 100;
        Ok(Self {
            inner: Arc::new(Inner {
                env,
                raft,
                limits: options.meta.limits,
                meta,
                log,
                converted: made && existed,
                addressed,
                dir: group_dir,
                cluster: options.cluster.clone(),
                receiver: Receiver::default(),
                lease,
                applied,
                queue: Mutex::new(Some(queue)),
                submitter: tokio::sync::Mutex::new(Some(submitter)),
                closed: tokio::sync::Mutex::new(None),
                #[cfg(feature = "bugs")]
                bug: options.bug,
            }),
        })
    }

    /// Whether `dir`, a store's directory, holds a group.
    ///
    /// # Errors
    ///
    /// If the disk fails.
    pub fn is_group(env: &E, dir: &Path) -> io::Result<bool> {
        LogStore::<E>::exists_in(env.fs(), &dir.join(GROUP_DIR))
    }

    /// Whether this opening converted a store that had no group.
    pub fn converted(&self) -> bool {
        self.inner.converted
    }

    /// Whether this opening wrote this node's address and roles into the membership of a
    /// group alone whose voter it did not know (see [`RaftMeta::open`]).
    pub fn addressed(&self) -> bool {
        self.inner.addressed
    }

    /// What the store's committer was asked and did: for a caller that wants to say why the
    /// store stopped answering. Reads memory only.
    pub fn activity(&self) -> urd_meta::Activity {
        self.inner.meta.activity()
    }

    /// The node of this server in the group.
    pub fn node(&self) -> u64 {
        self.inner.log.node()
    }

    /// The group's id in its cluster: 0 for a group alone.
    pub fn group_id(&self) -> GroupId {
        self.inner
            .cluster
            .as_ref()
            .map_or(0, |cluster| cluster.group)
    }

    /// What the group is now, as this node sees it. Reads memory only.
    pub fn status(&self) -> GroupStatus {
        let metrics = self.inner.raft.metrics().borrow_watched().clone();
        GroupStatus {
            node: metrics.id,
            term: metrics.current_term,
            vote: metrics.vote,
            leading: metrics.state == ServerState::Leader,
            leader: metrics.current_leader,
            membership: metrics.membership_config.membership().clone(),
            membership_log_id: *metrics.membership_config.log_id(),
            committed_membership: metrics.committed_membership_config.membership().clone(),
            committed_membership_log_id: *metrics.committed_membership_config.log_id(),
            applied: metrics.last_applied,
            last_log_index: metrics.last_log_index,
            matched: metrics.replication.clone().unwrap_or_default(),
            stopped: metrics.running_state.is_err(),
        }
    }

    /// Sets what runs before entries of the log become durable: the sync of the objects
    /// that transactions may name, so that no durable entry names an object that a power
    /// cut could lose.
    pub fn set_before_flush(&self, hook: BeforeFlush) {
        self.inner.log.set_before_flush(Some(hook));
    }

    /// Makes durable every transaction answered before: each is durable in the log once
    /// answered, so it writes nothing and waits for nothing. It says whether the group still
    /// works, and fails once it stopped, as a store's barrier fails once a commit failed: a
    /// caller that holds answers back for a barrier then gives none that a lost write of
    /// the log could take back.
    ///
    /// # Errors
    ///
    /// - [`MetaError::Closed`] once closed;
    /// - [`MetaError::Poisoned`] once the log stopped: abandoned, or after a write that
    ///   failed, which stops it before it returns, so before the consensus hears of it (see
    ///   [`LogStore::stopped`]);
    /// - [`MetaError::Closed`] or [`MetaError::Poisoned`] once the store the group applies
    ///   to stopped ([`LocalMeta::check_running`]);
    /// - [`MetaError::Internal`] once the consensus stopped, as after any error of its
    ///   storage, once its metrics said so.
    pub fn barrier(&self) -> impl Future<Output = Result<(), MetaError>> + Send + use<E> {
        std::future::ready(self.running())
    }

    /// Whether the group still works, reading memory only: see [`RaftMeta::barrier`].
    fn running(&self) -> Result<(), MetaError> {
        let inner = &self.inner;
        if lock(&inner.queue).is_none() {
            return Err(MetaError::Closed);
        }
        if inner.log.stopped() {
            return Err(MetaError::Poisoned);
        }
        inner.meta.check_running()?;
        if inner.applied.stopped() {
            return Err(MetaError::Internal("the group stopped".to_owned()));
        }
        Ok(())
    }

    /// Stops the log from making anything more durable, touching nothing, and abandons the
    /// store: for a caller that could not sync objects that transactions answered before may
    /// name. The group stops at its next write.
    pub fn abandon(&self) {
        self.inner.log.abandon();
        self.inner.meta.abandon();
    }

    /// Closes the group: hands the transactions submitted before to the consensus, stops
    /// it, closes the log, then closes the store, which makes what it applied durable. Once
    /// it returns, nothing more is written; a second close answers as the first.
    ///
    /// # Errors
    ///
    /// If the consensus, the log or the store failed.
    pub async fn close(&self) -> Result<(), MetaError> {
        let mut closed = self.inner.closed.lock().await;
        if let Some(answer) = closed.as_ref() {
            return answer.clone();
        }
        drop(lock(&self.inner.queue).take());
        if let Some(submitter) = self.inner.submitter.lock().await.take() {
            // It ends once it handed over what was queued.
            let _ = submitter.await;
        }
        let stopped = self.inner.raft.shutdown().await.map_err(internal);
        self.inner.log.close().await;
        let answer = stopped.and(self.inner.meta.close().await);
        *closed = Some(answer.clone());
        answer
    }

    /// Asks for a snapshot now, and waits until one holds the last entry applied: for the
    /// tests, and for a caller that wants the log short. The metrics may lag the state
    /// machine, so the snapshot may hold entries past the one they named: any snapshot
    /// from that entry on will do.
    ///
    /// # Errors
    ///
    /// If the group stopped, or the snapshot did not come.
    pub async fn snapshot(&self) -> Result<(), MetaError> {
        let raft = &self.inner.raft;
        let applied = raft.metrics().borrow_watched().last_applied;
        raft.trigger().snapshot().await.map_err(internal)?;
        let Some(applied) = applied else {
            return Ok(());
        };
        raft.wait(Some(READY_WAIT))
            .metrics(
                |metrics| {
                    metrics
                        .snapshot
                        .is_some_and(|held| held.index >= applied.index)
                },
                "a snapshot of the last entry applied",
            )
            .await
            .map(drop)
            .map_err(internal)
    }

    /// The last entry purged from the log and the last it holds, as indexes.
    ///
    /// # Errors
    ///
    /// If the log fails.
    pub async fn log_state(&self) -> Result<(Option<u64>, Option<u64>), MetaError> {
        let LogState {
            last_purged_log_id,
            last_log_id,
        } = self.inner.log.clone().get_log_state().await.map_err(disk)?;
        Ok((
            last_purged_log_id.map(|id| id.index),
            last_log_id.map(|id| id.index),
        ))
    }

    /// Hands `txn` to the consensus of this node, in order: the answer comes once its entry
    /// is durable, committed and applied, or at once if this node does not lead.
    pub(crate) fn submit(&self, txn: Txn) -> Result<Answered, MetaError> {
        txn.validate(&self.inner.limits)
            .map_err(MetaError::Invalid)?;
        let (responder, answered) = ProgressResponder::complete_only();
        lock(&self.inner.queue)
            .as_ref()
            .ok_or(MetaError::Closed)?
            .send((Request(txn), responder))
            .map_err(|_| MetaError::Closed)?;
        Ok(answered)
    }
}

/// Starts the group as `options.start` says; says whether it wrote this node's address
/// into the membership of a group alone.
async fn begin<E: Env>(
    raft: &Raft<GroupTypes, StateMachine<E>>,
    node: u64,
    options: &GroupOptions,
) -> Result<bool, MetaError> {
    match &options.start {
        Start::Alone => {
            elect(raft, node, &options.info).await?;
            address(raft, node, &options.info).await
        }
        Start::Members(members) => {
            if !raft.is_initialized().await.map_err(internal)? {
                raft.initialize(members.clone()).await.map_err(internal)?;
            }
            stand_if_alone(raft, node).await?;
            Ok(false)
        }
        Start::Join => Ok(false),
    }
}

/// Writes the membership of one voter, `node`, if the group has none yet, then waits until
/// `node` leads and applied every entry its log held at the start.
///
/// The membership is the first entry of a new log. A crash before it is durable leaves a
/// log with no entry, and the next opening writes it again; after, the group is
/// initialized, and nothing is written again.
async fn elect<E: Env>(
    raft: &Raft<GroupTypes, StateMachine<E>>,
    node: u64,
    info: &NodeInfo,
) -> Result<(), MetaError> {
    if !raft.is_initialized().await.map_err(internal)? {
        raft.initialize(BTreeMap::from([(node, info.clone())]))
            .await
            .map_err(internal)?;
    }
    stand_if_alone(raft, node).await?;
    raft.wait(Some(READY_WAIT))
        .metrics(
            |metrics| metrics.state == ServerState::Leader && metrics.current_leader == Some(node),
            "the one voter leads",
        )
        .await
        .map_err(internal)?;
    raft.wait_for_recovery(Some(READY_WAIT))
        .await
        .map(drop)
        .map_err(internal)
}

/// Has `node` stand for election at once if it is the group's one voter and does not lead:
/// with no other voter to hear from, it waits for no election timeout, so that a group of
/// one, a server alone's directory and repositories included, leads as soon as it opens
/// again. An election changes nothing but the term, and is always safe to stand for.
async fn stand_if_alone<E: Env>(
    raft: &Raft<GroupTypes, StateMachine<E>>,
    node: u64,
) -> Result<(), MetaError> {
    // The membership the log holds, once the consensus loaded it; if it takes longer
    // than an election, the election timeout stands for it all the same.
    let loaded = raft
        .wait(Some(Duration::from_secs(1)))
        .metrics(
            |metrics| {
                metrics
                    .membership_config
                    .membership()
                    .voter_ids()
                    .next()
                    .is_some()
            },
            "the membership is loaded",
        )
        .await;
    let Ok(metrics) = loaded else {
        return Ok(());
    };
    let alone = {
        let voters: Vec<u64> = metrics.membership_config.membership().voter_ids().collect();
        voters == [node] && metrics.current_leader != Some(node)
    };
    if alone {
        raft.trigger().elect(false).await.map_err(internal)?;
    }
    Ok(())
}

/// Gives `node`, the one voter of a group alone, the address and roles of `info` in the
/// membership, if the membership does not know it and `info` is known: a membership entry
/// of the log, durable and applied once this returns. Says whether it wrote one.
async fn address<E: Env>(
    raft: &Raft<GroupTypes, StateMachine<E>>,
    node: u64,
    info: &NodeInfo,
) -> Result<bool, MetaError> {
    let unknown = {
        let metrics = raft.metrics().borrow_watched().clone();
        let membership = metrics.membership_config.membership();
        membership.get_node(&node).is_some_and(NodeInfo::is_unknown)
    };
    if !unknown || info.is_unknown() {
        return Ok(false);
    }
    let change = ChangeMembers::SetNodes(BTreeMap::from([(node, info.clone())]));
    raft.change_membership(change, false)
        .await
        .map_err(internal)?;
    Ok(true)
}

/// Whether `path` exists.
async fn exists<E: Env>(env: &E, path: &Path) -> io::Result<bool> {
    let (fs, path) = (env.fs().clone(), path.to_path_buf());
    env.blocking(move || match fs.metadata(&path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    })
    .await
}

/// The configuration of the consensus.
fn config(options: &GroupOptions) -> Result<Config, MetaError> {
    let timing = options.timing;
    Config {
        cluster_name: "urd".to_owned(),
        heartbeat_interval: timing.heartbeat,
        election_timeout_min: timing.election_min,
        election_timeout_max: timing.election_max,
        snapshot_policy: SnapshotPolicy::LogsSinceLast(options.snapshot_every.max(1)),
        max_in_snapshot_log_to_keep: options.keep_logs,
        purge_batch_size: 1,
        // A node cut off asks whether it could win before it stands: it then never raises
        // the term of a group that has a leader when it comes back.
        enable_pre_vote: Some(true),
        // How long one chunk of a snapshot waits for its reply, and each question that
        // asks the receiver whether it installed the snapshot, for `sending.install` at
        // most (see the module `transfer`).
        install_snapshot_timeout: (timing.election_max * 4).max(1_000),
        ..Config::default()
    }
    .validate()
    .map_err(internal)
}

/// Hands what `queue` brings to the consensus, in order, many at once; ends with the
/// queue. A transaction that the consensus refuses, stopped, is answered so by its
/// dropped responder.
async fn submit_in_order(
    raft: Raft<GroupTypes, StateMachine<impl Env>>,
    mut queue: mpsc::UnboundedReceiver<Submission>,
) {
    while let Some(first) = queue.recv().await {
        let mut writes = vec![(first.0, Some(first.1))];
        while writes.len() < MAX_SUBMIT {
            match queue.try_recv() {
                Ok((request, responder)) => writes.push((request, Some(responder))),
                Err(_) => break,
            }
        }
        let _ = raft.write_many(writes).await;
    }
}

pub(crate) fn disk(error: io::Error) -> MetaError {
    MetaError::Io(Arc::new(error))
}

pub(crate) fn internal(error: impl fmt::Display) -> MetaError {
    MetaError::Internal(error.to_string())
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use urd_env::RealEnv;
    use urd_meta::MetaBackend as _;

    fn is_send<T: Send>(_: &T) {}

    /// The futures of a group are `Send` for any lifetime of their arguments: a server
    /// spawns them on tasks of a runtime of many threads.
    #[allow(dead_code, reason = "only compiled")]
    fn futures_are_send(env: &RealEnv, dir: &Path, group: &RaftMeta<RealEnv>, key: &[u8]) {
        is_send(&RaftMeta::open(env.clone(), dir, GroupOptions::new(1)));
        is_send(&exists(env, dir));
        is_send(&group.get(key));
        is_send(&group.close());
        is_send(&group.snapshot());
    }

    #[allow(dead_code, reason = "only compiled")]
    fn elect_is_send(raft: &Raft<GroupTypes, StateMachine<RealEnv>>) {
        is_send(&elect(raft, 1, &NodeInfo::default()));
    }
}
