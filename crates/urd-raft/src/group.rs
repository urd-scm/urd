//! A repository's metadata store as a group: [`RaftMeta`].

use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use openraft::async_runtime::WatchReceiver as _;
use openraft::impls::ProgressResponder;
use openraft::raft::ClientWriteResult;
use openraft::storage::{LogState, RaftLogStorage as _};
use openraft::{Config, Raft, ReadPolicy, ServerState, SnapshotPolicy};
use tokio::sync::mpsc;
use urd_env::{Env, Fs as _};
use urd_meta::{
    Entry, Key, KeyRange, Limits, LocalMeta, LocalOptions, MetaBackend, MetaError, Outcome, Read,
    Txn,
};

use crate::applied::{self, Applied};
use crate::log::{BeforeFlush, LogStore};
use crate::machine::StateMachine;
use crate::network::NoPeers;
use crate::types::{GroupTypes, Request, Runtime};

/// The name of the group's directory, in the store's directory.
pub const GROUP_DIR: &str = "raft";

/// How long an opening waits for the group to elect its one voter and catch up.
const READY_WAIT: Duration = Duration::from_secs(120);

/// The most transactions handed to the consensus at once.
const MAX_SUBMIT: usize = 4096;

/// How a group is opened.
#[derive(Clone, Debug)]
pub struct GroupOptions {
    /// The node that a store converted now belongs to. A group made before keeps the node
    /// its log names.
    pub node: u64,
    /// The options of the store. It always defers durability: the log is what is durable.
    pub meta: LocalOptions,
    /// The entries applied between two snapshots. 10,000 by default.
    pub snapshot_every: u64,
    /// The entries kept in the log before the last snapshot: the log holds at most about
    /// `snapshot_every + keep_logs` entries. 1,000 by default.
    pub keep_logs: u64,
}

impl GroupOptions {
    /// The default options, for the node `node`.
    pub fn new(node: u64) -> Self {
        Self {
            node,
            meta: LocalOptions::default(),
            snapshot_every: 10_000,
            keep_logs: 1_000,
        }
    }
}

/// A repository's metadata store as the state of a group that agrees on a log of its
/// transactions: see the [crate documentation](crate). Cheap to clone: clones share one
/// group.
pub struct RaftMeta<E: Env> {
    inner: Arc<Inner<E>>,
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

type Submission = (
    Request,
    ProgressResponder<GroupTypes, ClientWriteResult<GroupTypes>>,
);

struct Inner<E: Env> {
    raft: Raft<GroupTypes, StateMachine<E>>,
    meta: LocalMeta<E>,
    log: LogStore<E>,
    limits: Limits,
    converted: bool,
    /// What the group applied, for the reads that wait for it.
    applied: Arc<Applied>,
    /// The queue of the task that hands transactions to the consensus, in order: `None`
    /// once closed.
    queue: Mutex<Option<mpsc::UnboundedSender<Submission>>>,
    /// The end of that task, which the close awaits.
    submitter: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The answer of the close, once made.
    closed: tokio::sync::Mutex<Option<Result<(), MetaError>>>,
}

impl<E: Env> RaftMeta<E> {
    /// Opens the store in `dir` as the state of its group, a group of one voter: converts a
    /// store that has no group yet in place, making its log beside it (in `dir/raft/`), and
    /// makes a new store if `dir` has none. Returns once the group elected its voter and
    /// applied every entry its log holds.
    ///
    /// A conversion moves no data: the store's state becomes the state before the first
    /// entry of the log. It is durable and whole or not at all (see
    /// [`LogStore::make_if_missing`]); a later opening finds the group and converts nothing.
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
    /// and the store, writes the membership of one voter if the group is new, and waits
    /// until the voter leads and applied its log.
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
        let machine = StateMachine::new(env.clone(), meta.clone(), group_dir)
            .await
            .map_err(disk)?;
        let node = log.node();
        let config = Arc::new(config(options)?);
        // The seed of the consensus's randomness: the tasks it spawns draw from it.
        let seed = env.random_u64().map_err(disk)?;
        let started = Runtime::scope(seed, Raft::new(node, config, NoPeers, log.clone(), machine));
        let raft = started.await.map_err(internal)?;
        if let Err(error) = elect(&raft, node).await {
            let _ = raft.shutdown().await;
            log.close().await;
            return Err(error);
        }
        let (queue, submissions) = mpsc::unbounded_channel();
        let submitter = tokio::spawn(submit_in_order(raft.clone(), submissions));
        // Once the group is ready, so that nothing else waits on the metrics with it.
        let applied = Arc::new(Applied::default());
        tokio::spawn(applied::relay(raft.metrics(), applied.clone()));
        Ok(Self {
            inner: Arc::new(Inner {
                raft,
                limits: options.meta.limits,
                meta,
                log,
                converted: made && existed,
                applied,
                queue: Mutex::new(Some(queue)),
                submitter: tokio::sync::Mutex::new(Some(submitter)),
                closed: tokio::sync::Mutex::new(None),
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

    /// What the store's committer was asked and did: for a caller that wants to say why the
    /// store stopped answering. Reads memory only.
    pub fn activity(&self) -> urd_meta::Activity {
        self.inner.meta.activity()
    }

    /// The node of this server in the group.
    pub fn node(&self) -> u64 {
        self.inner.log.node()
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
    /// tests, and for a caller that wants the log short.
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
            .snapshot(applied, "a snapshot of the last entry applied")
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

    /// Hands `txn` to the consensus, in order: the answer comes once its entry is durable,
    /// committed and applied.
    fn submit(
        &self,
        txn: Txn,
    ) -> Result<impl Future<Output = Result<Outcome, MetaError>> + Send + use<E>, MetaError> {
        txn.validate(&self.inner.limits)
            .map_err(MetaError::Invalid)?;
        let (responder, answered) = ProgressResponder::complete_only();
        lock(&self.inner.queue)
            .as_ref()
            .ok_or(MetaError::Closed)?
            .send((Request(txn), responder))
            .map_err(|_| MetaError::Closed)?;
        Ok(async move {
            match answered.await {
                Ok(Ok(response)) => response.data.0,
                Ok(Err(refused)) => Err(MetaError::Internal(format!(
                    "the group refused the transaction: {refused}"
                ))),
                // The consensus stopped: the transaction may or may not be applied.
                Err(_) => Err(MetaError::Closed),
            }
        })
    }

    /// Waits until a read sees every transaction answered before it was asked: the group
    /// confirms its leadership, says which entry it last committed, and the read waits
    /// until that entry is applied.
    async fn linearize(&self) -> Result<(), MetaError> {
        let stopped = || {
            if lock(&self.inner.queue).is_none() {
                MetaError::Closed
            } else {
                MetaError::Internal("the group stopped".to_owned())
            }
        };
        // On the heap: the consensus's future is large, and every read would carry it.
        let asked = Box::pin(self.inner.raft.get_read_linearizer(ReadPolicy::ReadIndex));
        let linearizer = match asked.await {
            Ok(linearizer) => linearizer,
            Err(_) if lock(&self.inner.queue).is_none() => return Err(MetaError::Closed),
            Err(error) => return Err(internal(error)),
        };
        let wanted = *linearizer.read_log_id().log_id();
        self.inner
            .applied
            .wait_for(&wanted)
            .await
            .map_err(|applied::Stopped| stopped())
    }
}

impl<E: Env> MetaBackend for RaftMeta<E> {
    /// A write of the group: the transaction is validated, then handed to the consensus
    /// when this is called; answered once applied, its entry durable in the log.
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        let submitted = self.submit(txn);
        async move { submitted?.await }
    }

    /// A linearizable read: it sees every transaction answered before it was asked.
    async fn get(&self, key: &[u8]) -> Result<Read<Option<Entry>>, MetaError> {
        self.linearize().await?;
        self.inner.meta.get(key).await
    }

    /// A linearizable read of many keys, from one revision.
    async fn get_many(&self, keys: Vec<Key>) -> Result<Read<Vec<Option<Entry>>>, MetaError> {
        self.linearize().await?;
        self.inner.meta.get_many(keys).await
    }

    /// A listing, read from the store as applied: it sees every transaction this server
    /// answered, without asking the group.
    async fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> Result<Read<Vec<(Key, Entry)>>, MetaError> {
        self.inner.meta.scan(range, limit).await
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
) -> Result<(), MetaError> {
    if !raft.is_initialized().await.map_err(internal)? {
        raft.initialize(BTreeSet::from([node]))
            .await
            .map_err(internal)?;
    }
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
    Config {
        cluster_name: "urd".to_owned(),
        snapshot_policy: SnapshotPolicy::LogsSinceLast(options.snapshot_every.max(1)),
        max_in_snapshot_log_to_keep: options.keep_logs,
        purge_batch_size: 1,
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

fn disk(error: io::Error) -> MetaError {
    MetaError::Io(Arc::new(error))
}

fn internal(error: impl fmt::Display) -> MetaError {
    MetaError::Internal(error.to_string())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use urd_env::RealEnv;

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
        is_send(&elect(raft, 1));
    }
}
