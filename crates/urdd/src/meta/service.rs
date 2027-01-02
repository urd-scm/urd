//! The service `urd.meta.v1.Meta`, as a meta node serves it: see the [module](super).

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use connectrpc::{
    ConnectError, ErrorCode, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use futures_util::stream;
use tokio::time::Instant;
use urd_ca::{Peer, Role};
use urd_env::Env;
use urd_meta::{Entry, Key, KeyRange, MetaBackend as _, MetaError, Read};
use urd_raft::directory::DIRECTORY;
use urd_raft::{MetaNode, RaftMeta, Roles, WriteError};

use super::{Directory, convert, pb};

/// How long a call waits for the node's directory to open.
const OPENING_WAIT: Duration = Duration::from_secs(10);

/// How long a stale read waits for its replica to apply the revision it asks.
const STALE_WAIT: Duration = Duration::from_secs(10);

/// How long a watch waits for an entry before it looks again whether its caller is there.
const WATCH_LOOK: Duration = Duration::from_secs(30);

/// The most keys a watch follows unless it asks fewer.
const WATCH_LIMIT: usize = 10_000;

/// The service of a node whose replica of the directory is `directory`, and of the groups
/// it runs.
pub struct Service<E: Env> {
    directory: Arc<Directory<E>>,
}

impl<E: Env> Service<E> {
    /// The service of the node whose directory is `directory`.
    pub fn new(directory: Arc<Directory<E>>) -> Self {
        Self { directory }
    }

    /// The replica of `group` this node runs, once its directory is open, for a caller
    /// `peer` that may ask: a node of the cluster that serves or holds metadata; or, for
    /// the directory, which only reads serve, any node that keeps or derives from objects
    /// too, as the store nodes read their map there.
    async fn replica(&self, peer: Option<&Peer>, group: u64) -> Result<RaftMeta<E>, ConnectError> {
        if group == DIRECTORY {
            reads_directory(peer)?;
        } else {
            allowed(peer)?;
        }
        let node = self.directory.wait(OPENING_WAIT).await?;
        if group == DIRECTORY {
            return Ok(node.directory().clone());
        }
        node.group(group).ok_or_else(|| {
            ConnectError::not_found(format!("this node runs no replica of the group {group}"))
        })
    }
}

/// Refuses a caller that is no node of the cluster with the role `api` or `meta`.
fn allowed(peer: Option<&Peer>) -> Result<(), ConnectError> {
    let peer =
        peer.ok_or_else(|| ConnectError::unauthenticated("the metadata is served on links"))?;
    if peer.roles.contains(Role::Meta) || peer.roles.contains(Role::Api) {
        Ok(())
    } else {
        Err(ConnectError::permission_denied(
            "the metadata is served to the nodes with the role api or meta",
        ))
    }
}

/// Refuses a caller that is no node of the cluster with the role `api`, `meta`, `store` or
/// `derive`: the readers of the directory.
fn reads_directory(peer: Option<&Peer>) -> Result<(), ConnectError> {
    let peer =
        peer.ok_or_else(|| ConnectError::unauthenticated("the metadata is served on links"))?;
    if [Role::Api, Role::Meta, Role::Store, Role::Derive]
        .iter()
        .any(|&role| peer.roles.contains(role))
    {
        Ok(())
    } else {
        Err(ConnectError::permission_denied(
            "the directory is served to the nodes with the role api, meta, store or derive",
        ))
    }
}

/// The leader of `group` its replica here knows, as answered.
fn leader<E: Env>(
    group: &RaftMeta<E>,
) -> buffa::MessageField<pb::Leader, buffa::Inline<pb::Leader>> {
    group
        .leader()
        .map(|(node, info)| pb::Leader {
            node: convert::node(node),
            address: info.addr,
            ..Default::default()
        })
        .into()
}

/// A failure of the store or the group, as answered: `unavailable`, as the group may answer
/// once it has a leader again, or the node once it opened the group.
fn failed(error: &MetaError) -> ConnectError {
    match error {
        MetaError::Closed => ConnectError::unavailable("the group is closed on this node"),
        error => ConnectError::unavailable(error.to_string()),
    }
}

#[allow(
    refining_impl_trait,
    reason = "each answer is of the call's own message"
)]
impl<E: Env> pb::Meta for Service<E> {
    fn txn(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::TxnRequest>,
    ) -> impl Future<Output = ServiceResult<pb::TxnResponse>> + Send {
        let peer = ctx.extensions().get::<Peer>().cloned();
        let request = request.to_owned_message();
        async move {
            let group = request.group;
            if group == DIRECTORY {
                return Err(ConnectError::permission_denied(
                    "the directory is changed by its nodes alone",
                ));
            }
            // A directory not open yet took nothing: the caller may try again.
            let replica = self.replica(peer.as_ref(), group).await.map_err(|error| {
                if error.code == ErrorCode::Unavailable {
                    ConnectError::new(ErrorCode::Aborted, error.message.unwrap_or_default())
                } else {
                    error
                }
            })?;
            let txn = convert::txn_of(request)?;
            let outcome = match replica.write(txn).await {
                Ok(outcome) => convert::outcome(&outcome),
                Err(
                    WriteError::NotApplied(MetaError::Invalid(why))
                    | WriteError::Unknown(MetaError::Invalid(why)),
                ) => convert::invalid(&why),
                Err(WriteError::NotApplied(error)) => {
                    return Err(ConnectError::new(
                        ErrorCode::Aborted,
                        format!("no leader took the transaction, nothing is applied: {error}"),
                    ));
                }
                Err(WriteError::Unknown(error)) => {
                    return Err(ConnectError::new(
                        ErrorCode::Unknown,
                        format!("the transaction may be applied, once: {error}"),
                    ));
                }
            };
            Response::ok(pb::TxnResponse {
                outcome: Some(outcome),
                leader: leader(&replica),
                ..Default::default()
            })
        }
    }

    fn get(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::GetRequest>,
    ) -> impl Future<Output = ServiceResult<pb::GetResponse>> + Send {
        let peer = ctx.extensions().get::<Peer>().cloned();
        let request = request.to_owned_message();
        async move {
            let replica = self.replica(peer.as_ref(), request.group).await?;
            let read = if request.consistency.as_known() == Some(pb::Consistency::Stale) {
                let keys = request.keys.clone();
                stale(&replica, request.min_revision, || {
                    replica.get_stale(keys.clone())
                })
                .await?
            } else {
                replica
                    .get_many(request.keys)
                    .await
                    .map_err(|e| failed(&e))?
            };
            let found = read
                .value
                .iter()
                .map(|entry| pb::Found {
                    entry: entry.as_ref().map(convert::entry).into(),
                    ..Default::default()
                })
                .collect();
            Response::ok(pb::GetResponse {
                revision: read.revision,
                found,
                leader: leader(&replica),
                ..Default::default()
            })
        }
    }

    fn scan(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::ScanRequest>,
    ) -> impl Future<Output = ServiceResult<pb::ScanResponse>> + Send {
        let peer = ctx.extensions().get::<Peer>().cloned();
        let request = request.to_owned_message();
        async move {
            let replica = self.replica(peer.as_ref(), request.group).await?;
            let range = convert::range_of(request.range.as_option());
            let limit = match request.limit {
                0 => usize::MAX,
                limit => limit as usize,
            };
            let read = if request.consistency.as_known() == Some(pb::Consistency::Stale) {
                let scanned = || replica.scan_stale(range.clone(), limit);
                stale(&replica, request.min_revision, scanned).await?
            } else {
                replica
                    .scan_linearizable(range, limit)
                    .await
                    .map_err(|e| failed(&e))?
            };
            Response::ok(pb::ScanResponse {
                revision: read.revision,
                entries: key_entries(&read.value),
                leader: leader(&replica),
                ..Default::default()
            })
        }
    }

    fn watch(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::WatchRequest>,
    ) -> impl Future<Output = ServiceResult<ServiceStream<pb::WatchResponse>>> + Send {
        let peer = ctx.extensions().get::<Peer>().cloned();
        let request = request.to_owned_message();
        async move {
            let replica = self.replica(peer.as_ref(), request.group).await?;
            let limit = match request.limit {
                0 => WATCH_LIMIT,
                limit => limit as usize,
            };
            let watch = Watch {
                replica,
                range: convert::range_of(request.range.as_option()),
                limit,
                seen: None,
                applied: None,
            };
            Response::ok(Box::pin(watch.parts()) as ServiceStream<pb::WatchResponse>)
        }
    }

    fn group(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::GroupRequest>,
    ) -> impl Future<Output = ServiceResult<pb::GroupResponse>> + Send {
        let peer = ctx.extensions().get::<Peer>().cloned();
        let request = request.to_owned_message();
        async move {
            allowed(peer.as_ref())?;
            let node = self.directory.wait(OPENING_WAIT).await?;
            let group = if request.make {
                made(&node, &request.repository).await?
            } else {
                let map = node.fresh_map().await.map_err(|e| failed(&e))?;
                map.repos.get(&request.repository).copied().unwrap_or(0)
            };
            Response::ok(pb::GroupResponse {
                group,
                ..Default::default()
            })
        }
    }

    fn status(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::StatusRequest>,
    ) -> impl Future<Output = ServiceResult<pb::StatusResponse>> + Send {
        let peer = ctx.extensions().get::<Peer>().cloned();
        let request = request.to_owned_message();
        async move {
            // The status of the directory alone is for its readers: a client learns there
            // where the group's replicas are.
            if request.groups.iter().all(|&group| group == DIRECTORY) && !request.groups.is_empty()
            {
                reads_directory(peer.as_ref())?;
            } else {
                allowed(peer.as_ref())?;
            }
            let node = self.directory.wait(OPENING_WAIT).await?;
            Response::ok(pb::StatusResponse {
                groups: statuses(&node, &request.groups),
                ..Default::default()
            })
        }
    }
}

/// The group of `repository`, made if it has none: once the directory of `node` has a meta
/// member to hold it, as it has within a pass of its founding. A making that fails once the
/// directory was seen with one fails for another reason, and says it.
async fn made<E: Env>(node: &MetaNode<E>, repository: &[u8]) -> Result<u64, ConnectError> {
    let deadline = Instant::now() + OPENING_WAIT;
    let mut founded = false;
    loop {
        let error = match node.make_group(repository).await {
            Ok(group) => return Ok(group),
            Err(error) => error,
        };
        if founded || Instant::now() >= deadline {
            return Err(failed(&error));
        }
        founded = node
            .fresh_map()
            .await
            .map_err(|e| failed(&e))?
            .members
            .values()
            .any(|member| member.info.roles.contains(Roles::META) && !member.leaving);
        if !founded {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// The status of each group of `groups` that `node` runs, or of every group it runs, the
/// directory first, if `groups` is empty.
pub(crate) fn statuses<E: Env>(node: &MetaNode<E>, groups: &[u64]) -> Vec<pb::GroupStatus> {
    let mut replicas: Vec<(u64, RaftMeta<E>)> = vec![(DIRECTORY, node.directory().clone())];
    replicas.extend(node.groups());
    replicas
        .into_iter()
        .filter(|(id, _)| groups.is_empty() || groups.contains(id))
        .map(|(id, replica)| group_status(id, &replica))
        .collect()
}

/// What the replica `replica` of the group `group` sees of it.
fn group_status<E: Env>(group: u64, replica: &RaftMeta<E>) -> pb::GroupStatus {
    let status = replica.status();
    let membership = &status.membership;
    let matched = status
        .matched
        .iter()
        .map(|(&node, last)| pb::Match {
            node: convert::node(node),
            known: last.is_some(),
            index: last.map_or(0, |id| id.index),
            ..Default::default()
        })
        .collect();
    let nodes = membership
        .nodes()
        .map(|(&node, info)| pb::Leader {
            node: convert::node(node),
            address: info.addr.clone(),
            ..Default::default()
        })
        .collect();
    pb::GroupStatus {
        group,
        node: convert::node(status.node),
        leader: status.leader.map_or_else(String::new, convert::node),
        voters: membership.voter_ids().map(convert::node).collect(),
        learners: membership
            .non_write_voter_ids()
            .map(convert::node)
            .collect(),
        last_index: status.last_log_index.unwrap_or(0),
        applied: status.applied.map_or(0, |id| id.index),
        matched,
        term: status.term,
        nodes,
        ..Default::default()
    }
}

/// A stale read of `replica` by `read`, once the replica applied the revision `min` at
/// least: read again each time it applies an entry, until [`STALE_WAIT`] has passed.
async fn stale<E, T, F, Fut>(
    replica: &RaftMeta<E>,
    min: u64,
    read: F,
) -> Result<Read<T>, ConnectError>
where
    E: Env,
    F: Fn() -> Fut,
    Fut: Future<Output = Result<urd_raft::Stale<T>, MetaError>>,
{
    let deadline = Instant::now() + STALE_WAIT;
    loop {
        let stale = read().await.map_err(|e| failed(&e))?;
        if stale.read.revision >= min {
            return Ok(stale.read);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ConnectError::unavailable(format!(
                "this replica did not apply the revision {min} in time: it is at {}",
                stale.read.revision
            )));
        }
        replica
            .applied_after(stale.applied, left)
            .await
            .map_err(|e| failed(&e))?;
    }
}

fn key_entries(entries: &[(Key, Entry)]) -> Vec<pb::KeyEntry> {
    entries
        .iter()
        .map(|(key, entry)| pb::KeyEntry {
            key: key.clone(),
            entry: Some(convert::entry(entry)).into(),
            ..Default::default()
        })
        .collect()
}

/// A watch of a range of a group, on this node's replica.
struct Watch<E: Env> {
    replica: RaftMeta<E>,
    range: KeyRange,
    limit: usize,
    /// What the last part showed of the range; none before the first.
    seen: Option<BTreeMap<Key, Entry>>,
    /// The last entry the replica had applied at the last part.
    applied: Option<u64>,
}

impl<E: Env> Watch<E> {
    /// The parts of the watch: the range whole, then each change of it, until the replica
    /// closes or its range grows past the limit.
    fn parts(
        self,
    ) -> impl futures_util::Stream<Item = Result<pb::WatchResponse, ConnectError>> + Send {
        stream::unfold(Some(self), |watch| async move {
            let mut watch = watch?;
            match watch.next().await {
                Ok(part) => Some((Ok(part), Some(watch))),
                Err(error) => Some((Err(error), None)),
            }
        })
    }

    /// The next part: at once the first time, else once the replica applied an entry that
    /// changed the range.
    async fn next(&mut self) -> Result<pb::WatchResponse, ConnectError> {
        loop {
            if self.seen.is_some() {
                self.replica
                    .applied_after(self.applied, WATCH_LOOK)
                    .await
                    .map_err(|e| failed(&e))?;
            }
            // One more than the limit, to see a range past it.
            let limit = self.limit.saturating_add(1);
            let stale = self
                .replica
                .scan_stale(self.range.clone(), limit)
                .await
                .map_err(|e| failed(&e))?;
            if stale.read.value.len() > self.limit {
                return Err(ConnectError::resource_exhausted(format!(
                    "the range watched holds more than {} keys",
                    self.limit
                )));
            }
            self.applied = stale.applied;
            let now: BTreeMap<Key, Entry> = stale.read.value.into_iter().collect();
            let changes = match &self.seen {
                None => now
                    .iter()
                    .map(|(key, entry)| change(key, Some(entry)))
                    .collect(),
                Some(before) => changed(before, &now),
            };
            let first = self.seen.is_none();
            self.seen = Some(now);
            if first || !changes.is_empty() {
                return Ok(pb::WatchResponse {
                    revision: stale.read.revision,
                    changes,
                    ..Default::default()
                });
            }
        }
    }
}

fn change(key: &[u8], entry: Option<&Entry>) -> pb::Change {
    pb::Change {
        key: key.to_vec(),
        entry: entry.map(convert::entry).into(),
        ..Default::default()
    }
}

/// The changes from `before` to `now`, in key order.
fn changed(before: &BTreeMap<Key, Entry>, now: &BTreeMap<Key, Entry>) -> Vec<pb::Change> {
    let mut keys: Vec<&Key> = before.keys().chain(now.keys()).collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .filter(|key| before.get(*key) != now.get(*key))
        .map(|key| change(key, now.get(key)))
        .collect()
}
