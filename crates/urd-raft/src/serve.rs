//! What a replica answers: the writes and reads of its callers, on the leader or through
//! it, and the messages of the other nodes of its group.
//!
//! # Writes
//!
//! A write is handed to this node's consensus. If this node does not lead, the consensus
//! refuses it before it enters the log, naming the leader it knows, and the write is
//! **forwarded to the leader once**, over the link to its node; the leader's answer is
//! relayed. A leader that changes meanwhile answers that it does not lead, and the write
//! fails unapplied ([`WriteError::NotApplied`]), as it does if the leader could not be
//! reached or refused it unhandled: the caller tries again, with the same conditions. A
//! write whose fate is unknown (the leader stopped after taking it, no answer came in
//! time, or one came that does not decode) fails so ([`WriteError::Unknown`]): it may be
//! applied, once. A
//! transaction is conditional, so a caller that tries it again after an unknown failure
//! either applies it once or is answered the conflict its first try made.
//!
//! # Linearizable reads
//!
//! A read sees every write answered before it was asked.
//!
//! - **On the leader**, by its lease: the consensus confirms that a quorum acknowledged this
//!   leader recently enough ([`crate::LEASE_MARGIN`] of its lease, against the drift of
//!   clocks), or else asks a quorum now, as `ReadIndex` does; it answers the entry committed
//!   then, and the read waits until this node applied it.
//! - **On a follower**, the follower asks the leader for that entry, over the link, and
//!   waits until it applied it itself: one request per read, asked after the read came, so
//!   that no read reuses an older one's answer.
//!
//! # Stale reads
//!
//! A listing reads the store as this replica applied it, without asking anyone: it may miss
//! writes answered elsewhere. The revision a read answers says how far it sees: every
//! replica that applied the same entries has the same revision.
//!
//! # The messages of other nodes
//!
//! Only a node with the `meta` role may send a group's messages: the link says who sent
//! one. The messages of the consensus go to it as they are; a snapshot's chunks to the
//! receiver (see [`crate::transfer`]); a read's request for its index, and a forwarded
//! write, are answered only by the leader, which forwards neither further.

use std::fmt;
use std::time::Duration;

use openraft::LinearizerOption;
use openraft::error::ClientWriteError;
use urd_env::Env;
use urd_meta::{Entry, Key, KeyRange, MetaBackend, MetaError, Outcome, Read, Txn};

use crate::group::{RaftMeta, internal, lock};
use crate::links::{LinkError, Peer};
use crate::node::Roles;
use crate::snapshot::SnapshotFile;
use crate::transfer::Received;
use crate::types::LogId;
use crate::wire::{self, Reply, Request};

/// Why a write failed.
#[derive(Clone, Debug)]
pub enum WriteError {
    /// It was applied nowhere, and will not be: no leader took it. Trying again is safe.
    NotApplied(MetaError),
    /// It may or may not be applied: a leader took it, and its answer was lost.
    Unknown(MetaError),
}

impl WriteError {
    /// The error of the store, as [`MetaBackend::txn`] answers it.
    pub fn into_meta(self) -> MetaError {
        match self {
            Self::NotApplied(error) | Self::Unknown(error) => error,
        }
    }
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotApplied(error) => write!(f, "not applied: {error}"),
            Self::Unknown(error) => write!(f, "may or may not be applied: {error}"),
        }
    }
}

impl std::error::Error for WriteError {}

/// A stale read: what a replica's store held, and how far the replica had applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stale<T> {
    /// The index of the last entry the replica had applied when it read, if any.
    pub applied: Option<u64>,
    /// What it read.
    pub read: Read<T>,
}

/// What the local consensus made of a write.
enum Local {
    Answered(Result<Outcome, MetaError>),
    /// Not this node's to take: the leader it knows.
    NotLeader(Option<u64>),
    Unknown(MetaError),
}

/// How long a read waits for this replica to apply what it must see: a replica cut off
/// from its leader fails its reads rather than hold them.
const READ_WAIT: Duration = Duration::from_secs(10);

fn no_leader() -> MetaError {
    MetaError::Internal("the group has no leader now".to_owned())
}

impl<E: Env> RaftMeta<E> {
    /// Applies `txn` through the group's leader: this node's consensus if it leads, else
    /// the leader's, once, over the link to it. See the [module documentation](self).
    ///
    /// # Errors
    ///
    /// [`WriteError::NotApplied`] if no leader took it, [`WriteError::Unknown`] if one did
    /// and its answer was lost.
    pub async fn write(&self, txn: Txn) -> Result<Outcome, WriteError> {
        let answered = self.submit(txn.clone()).map_err(WriteError::NotApplied)?;
        match local(answered).await {
            Local::Answered(answer) => answer.map_err(WriteError::Unknown),
            Local::Unknown(error) => Err(WriteError::Unknown(error)),
            Local::NotLeader(None) => Err(WriteError::NotApplied(no_leader())),
            Local::NotLeader(Some(leader)) => self.forward(leader, txn).await,
        }
    }

    /// Forwards `txn` to `leader`, and relays its answer.
    async fn forward(&self, leader: u64, txn: Txn) -> Result<Outcome, WriteError> {
        match self.ask(leader, &Request::Write(txn)).await {
            Ok(Reply::Written(outcome)) => Ok(outcome),
            Ok(Reply::NotLeader(_)) => Err(WriteError::NotApplied(no_leader())),
            Ok(Reply::Failed(why)) => Err(WriteError::Unknown(MetaError::Internal(why))),
            Ok(other) => Err(WriteError::Unknown(internal(format!(
                "an unexpected reply: {other:?}"
            )))),
            // The leader may have taken it.
            Err(error @ (LinkError::Timeout | LinkError::BadReply(_))) => {
                Err(WriteError::Unknown(internal(error)))
            }
            // It never reached the leader's group.
            Err(error @ (LinkError::Unreachable(_) | LinkError::Refused(_))) => {
                Err(WriteError::NotApplied(internal(error)))
            }
        }
    }

    /// Calls `node`, a member of the group, over the link to it, with `request`.
    async fn ask(&self, node: u64, request: &Request) -> Result<Reply, LinkError> {
        let Some(cluster) = &self.inner.cluster else {
            return Err(LinkError::Unreachable("a group alone".to_owned()));
        };
        let addr = {
            let status = self.status();
            let known = status.membership.get_node(&node).cloned();
            known.map_or_else(String::new, |info| info.addr)
        };
        let timeout = self.inner.lease * 4;
        let bytes = wire::encode_request(request);
        let reply = cluster
            .links
            .call(node, &addr, cluster.group, bytes, timeout)
            .await?;
        wire::decode_reply(&reply).map_err(|error| LinkError::BadReply(error.to_string()))
    }

    /// The entry a linearizable read on this node must wait for, asked of this node's
    /// consensus: `Err(leader)` if this node does not lead.
    async fn read_index_here(&self) -> Result<Result<LogId, Option<u64>>, MetaError> {
        let option = LinearizerOption::new(Some(self.inner.lease), true);
        // On the heap: the consensus's future is large, and every read would carry it.
        let asked = Box::pin(self.inner.raft.get_read_linearizer(option));
        match asked.await {
            Ok(linearizer) => Ok(Ok(*linearizer.read_log_id().log_id())),
            Err(error) => match error.forward_to_leader() {
                Some(forward) => Ok(Err(forward.leader_id)),
                None if lock(&self.inner.queue).is_none() => Err(MetaError::Closed),
                None => Err(internal(error)),
            },
        }
    }

    /// Waits until a read sees every transaction answered before it was asked: see the
    /// [module documentation](self).
    async fn linearize(&self) -> Result<(), MetaError> {
        let (wanted, follower) = match self.read_index_here().await? {
            Ok(wanted) => (wanted, false),
            Err(leader) => {
                #[cfg(feature = "bugs")]
                if self.inner.bug == crate::Bug::FollowerReadsOwnState {
                    return Ok(());
                }
                (Box::pin(self.read_index_of(leader)).await?, true)
            }
        };
        let applying = self.inner.applied.wait_for(&wanted);
        // The leader holds what it waits for, and applies it: only a follower may wait for
        // entries it does not have.
        let outcome = if follower {
            tokio::time::timeout(READ_WAIT, applying).await
        } else {
            Ok(applying.await)
        };
        match outcome {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) if lock(&self.inner.queue).is_none() => Err(MetaError::Closed),
            Ok(Err(_)) => Err(MetaError::Internal("the group stopped".to_owned())),
            Err(_) => Err(MetaError::Internal(
                "this replica did not apply what the read must see in time".to_owned(),
            )),
        }
    }

    /// The entry a linearizable read must wait for, asked of `leader`.
    async fn read_index_of(&self, leader: Option<u64>) -> Result<LogId, MetaError> {
        let leader = leader.ok_or_else(no_leader)?;
        match self.ask(leader, &Request::ReadIndex).await {
            Ok(Reply::ReadIndex { read, .. }) => Ok(read),
            Ok(Reply::NotLeader(_)) => Err(no_leader()),
            Ok(other) => Err(internal(format!("an unexpected reply: {other:?}"))),
            Err(error) => Err(internal(error)),
        }
    }

    /// Reads `keys` from the store as this replica applied it, without asking the group:
    /// a stale read, which may miss writes answered elsewhere. It says the index of the last
    /// entry this replica had applied when it read: it sees every entry up to it.
    ///
    /// # Errors
    ///
    /// If the store fails.
    pub async fn get_stale(&self, keys: Vec<Key>) -> Result<Stale<Vec<Option<Entry>>>, MetaError> {
        let applied = self.status().applied.map(|id| id.index);
        let read = self.inner.meta.get_many(keys).await?;
        Ok(Stale { applied, read })
    }

    /// Reads the first `limit` keys of `range` as a linearizable read: it sees every
    /// transaction answered before it was asked.
    ///
    /// # Errors
    ///
    /// If the group has no leader to ask, or the store fails.
    pub async fn scan_linearizable(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> Result<Read<Vec<(Key, Entry)>>, MetaError> {
        self.linearize().await?;
        self.inner.meta.scan(range, limit).await
    }

    /// Reads the first `limit` keys of `range` from the store as this replica applied it,
    /// without asking the group: a stale read, as [`RaftMeta::get_stale`].
    ///
    /// # Errors
    ///
    /// If the store fails.
    pub async fn scan_stale(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> Result<Stale<Vec<(Key, Entry)>>, MetaError> {
        let applied = self.status().applied.map(|id| id.index);
        let read = self.inner.meta.scan(range, limit).await?;
        Ok(Stale { applied, read })
    }

    /// Waits until this replica applied an entry after the one of index `index` (any
    /// entry, if `None`), or `timeout` passed; gives the index of the last entry applied
    /// then, as it was when this was called if the time ran out.
    ///
    /// # Errors
    ///
    /// If the group stopped, or is closed.
    pub async fn applied_after(
        &self,
        index: Option<u64>,
        timeout: Duration,
    ) -> Result<Option<u64>, MetaError> {
        let now = self.status().applied.map(|id| id.index);
        match tokio::time::timeout(timeout, self.inner.applied.wait_past(index)).await {
            Ok(Ok(last)) => Ok(last),
            Ok(Err(_)) if lock(&self.inner.queue).is_none() => Err(MetaError::Closed),
            Ok(Err(_)) => Err(MetaError::Internal("the group stopped".to_owned())),
            Err(_) => Ok(now),
        }
    }

    /// The leader of the group this replica knows, if any, and what its membership says of
    /// it: its address and roles.
    pub fn leader(&self) -> Option<(u64, crate::NodeInfo)> {
        let status = self.status();
        let leader = status.leader?;
        let info = status
            .membership
            .get_node(&leader)
            .cloned()
            .unwrap_or_default();
        Some((leader, info))
    }

    /// Answers `request`, a message of the group from `from`, encoded: see the
    /// [module documentation](self).
    pub async fn handle(&self, from: Peer, request: &[u8]) -> Vec<u8> {
        let reply = if from.roles.contains(Roles::META) {
            match wire::decode_request(request) {
                Ok(request) => self.answer(request).await,
                Err(error) => Reply::Failed(format!("a request this node can't read: {error}")),
            }
        } else {
            Reply::Failed("only a meta node sends the messages of a group".to_owned())
        };
        wire::encode_reply(&reply)
    }

    async fn answer(&self, request: Request) -> Reply {
        let raft = &self.inner.raft;
        let failed = |error: &dyn fmt::Display| Reply::Failed(error.to_string());
        match request {
            Request::Append(rpc) => match raft.append_entries(rpc).await {
                Ok(result) => Reply::Append(result),
                Err(error) => failed(&error),
            },
            Request::Vote(rpc) => match raft.vote(rpc).await {
                Ok(response) => Reply::Vote(response),
                Err(error) => failed(&error),
            },
            Request::PreVote(rpc) => match raft.pre_vote(rpc).await {
                Ok(response) => Reply::Vote(response),
                Err(error) => failed(&error),
            },
            Request::Chunk(chunk) => self.take_chunk(chunk).await,
            Request::ReadIndex => match self.read_index_here().await {
                Ok(Ok(read)) => Reply::ReadIndex {
                    leader: self.node(),
                    read,
                },
                Ok(Err(leader)) => Reply::NotLeader(leader),
                Err(error) => failed(&error),
            },
            Request::Write(txn) => match self.submit(txn) {
                Err(error) => failed(&error),
                Ok(answered) => match local(answered).await {
                    Local::Answered(Ok(outcome)) => Reply::Written(outcome),
                    Local::Answered(Err(error)) | Local::Unknown(error) => failed(&error),
                    Local::NotLeader(leader) => Reply::NotLeader(leader),
                },
            },
        }
    }

    /// Takes a chunk of a snapshot, and installs the snapshot once whole.
    async fn take_chunk(&self, chunk: wire::Chunk) -> Reply {
        let vote = chunk.vote;
        #[cfg(feature = "bugs")]
        let trust_all = self.inner.bug == crate::Bug::InstallBeforeWhole;
        #[cfg(not(feature = "bugs"))]
        let trust_all = false;
        let inner = &self.inner;
        let install = |path, header: crate::snapshot::Header| async move {
            let snapshot = openraft::Snapshot {
                meta: header.meta(),
                snapshot: SnapshotFile::new(path),
            };
            match inner.raft.install_full_snapshot(vote, snapshot).await {
                Ok(response) => Ok(response.vote),
                Err(error) => Err(error.to_string()),
            }
        };
        let received = inner
            .receiver
            .receive(&inner.env, &inner.dir, chunk, trust_all, install)
            .await;
        match received {
            Ok(Received::Have(have)) => Reply::Have(have),
            Ok(Received::Installed(vote)) => Reply::Installed(vote),
            Err(why) => Reply::Failed(why),
        }
    }
}

/// What this node's consensus answered to a write submitted.
async fn local(answered: crate::group::Answered) -> Local {
    match answered.await {
        Ok(Ok(response)) => Local::Answered(response.data.0),
        Ok(Err(ClientWriteError::ForwardToLeader(forward))) => Local::NotLeader(forward.leader_id),
        Ok(Err(refused)) => Local::Unknown(MetaError::Internal(format!(
            "the group refused the transaction: {refused}"
        ))),
        // The consensus stopped: the transaction may or may not be applied.
        Err(_) => Local::Unknown(MetaError::Closed),
    }
}

impl<E: Env> MetaBackend for RaftMeta<E> {
    /// A write of the group: the transaction is validated, then handed to this node's
    /// consensus when this is called; answered once applied, its entry durable in the log.
    /// On a node that does not lead, it is forwarded to the leader (see the
    /// [module documentation](self)): the writes of one caller keep their order only if it
    /// waits for each answer.
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        // A group alone always leads: it keeps no copy to forward.
        let copy = self.inner.cluster.is_some().then(|| txn.clone());
        let submitted = self.submit(txn);
        let group = self.clone();
        async move {
            match local(submitted?).await {
                Local::Answered(answer) => answer,
                Local::Unknown(error) => Err(error),
                // On the heap: the rare path would make every write's future larger.
                Local::NotLeader(leader) => match (leader, copy) {
                    (Some(leader), Some(txn)) => Box::pin(group.forward(leader, txn))
                        .await
                        .map_err(WriteError::into_meta),
                    _ => Err(no_leader()),
                },
            }
        }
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

    /// A listing, read from the store as applied: it sees every transaction this node
    /// answered, without asking the group.
    async fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> Result<Read<Vec<(Key, Entry)>>, MetaError> {
        self.inner.meta.scan(range, limit).await
    }
}
