//! The move of what a store node holds to its new owners, when the map changes.
//!
//! When a node joins the placement, drains or leaves it, the owners of some keys change.
//! Writes go to the owners of the new map at once; what was written before sits on the
//! owners of the old one, whom readers still ask (see [Reading an
//! object](crate::replicated#reading-an-object)) while the old map is kept. Each store node
//! then moves what it holds: for each object and committed record whose owners changed,
//! every owner of the new map is asked whether it holds it, and given it if not. Once a
//! node moved everything, it records so in the directory, and once every node of the old
//! maps did, the old maps are dropped: every key held anywhere when the moves began, an
//! owner's copy or a copy kept for one, is then on every one of its new owners. A key whose
//! owners did not change keeps the copies it had, and the rounds between its owners go on.
//!
//! A write placed on the old map, in flight as the map changed, may land after a node
//! moved: the nodes wait a while after the change before they move, longer than a write
//! takes and than the nodes take to learn of the change.
//!
//! # Why a crash at any point is safe
//!
//! The move only copies: an object is put on its new owner, checked against its id there,
//! and a record is set committed, as a read repairs it. A copy made twice changes nothing.
//! A node records its move only once every copy is durable on its new owners; a crash
//! before leaves the move to be made again, whole, at its next pass.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;
use std::time::Duration;

use urd_env::Env;
use urd_local::Local;
use urd_store::{Namespace, StoreError};
use urd_types::Hash;

use crate::RepoKey;
use crate::held::{self, RepoRecords};
use crate::map::{Map, NodeId};
use crate::message::{Request, Response};
use crate::node::StoreNode;
use crate::place::{Key, Placement};
use crate::transport::Transport;

/// Records, each its key and value.
type Records = Vec<(Vec<u8>, Vec<u8>)>;

/// The ids listed at once.
const PAGE: usize = 4096;

/// The objects or records sent to one node in one call.
const BATCH: usize = 256;

/// The leaves of records read at once.
const LEAVES_AT_ONCE: u16 = 256;

/// What a move did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Moved {
    /// The epoch of the map it moved to.
    pub epoch: u64,
    /// The objects and records it looked at.
    pub looked: u64,
    /// The objects it gave a new owner that lacked them.
    pub objects: u64,
    /// The records it gave a new owner that lacked them.
    pub records: u64,
    /// The records a new owner holds with another value: left as they are.
    pub disagreements: u64,
}

/// The nodes a key goes to in a move, for the node that holds it.
struct Targets {
    placement: Placement,
    repo: RepoKey,
    replicas: usize,
    me: NodeId,
}

impl Targets {
    /// The owners of `key` in the map, but this node, if they are not its owners in every
    /// map before it; none if they are.
    fn of(&self, key: Key<'_>) -> Vec<NodeId> {
        let mut by_map = self
            .placement
            .owners_by_map(&self.repo, key, self.replicas)
            .into_iter();
        let now = by_map.next().unwrap_or_default();
        let same = |owners: Vec<NodeId>| {
            owners.len() == now.len() && owners.iter().all(|node| now.contains(node))
        };
        if by_map.all(same) {
            return Vec::new();
        }
        now.into_iter().filter(|node| *node != self.me).collect()
    }
}

/// The calls of a move: through `transport`, each within `timeout`.
struct Calls<'a, T> {
    transport: &'a T,
    timeout: Duration,
}

impl<T: Transport> Calls<'_, T> {
    /// Sends `request` to `node`, and gives its answer: a failure if it does not answer.
    async fn call(&self, node: NodeId, request: Request) -> Result<Response, StoreError> {
        match tokio::time::timeout(self.timeout, self.transport.call(node, request)).await {
            Ok(Ok(Response::Failed(error))) => Err(error),
            Ok(Ok(response)) => Ok(response),
            Ok(Err(unreachable)) => Err(StoreError::failed(unreachable)),
            Err(_) => Err(StoreError::failed(format!(
                "store node {node} did not answer in time"
            ))),
        }
    }
}

impl<E: Env> StoreNode<E> {
    /// Moves what the node holds to the owners of `map` that lack it, from the maps before
    /// it that `map` keeps, through `transport`, each call within `timeout`; `R` is
    /// `replicas`. Nothing to do if `map` keeps no map before it.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if a store of the node fails, or a new owner does not take
    /// what it lacks: the move is made again at the next pass.
    pub async fn move_to<T: Transport>(
        &self,
        map: &Map,
        transport: &T,
        (replicas, timeout): (usize, Duration),
    ) -> Result<Moved, StoreError> {
        let mut moved = Moved {
            epoch: map.epoch,
            ..Moved::default()
        };
        if map.before.is_empty() {
            return Ok(moved);
        }
        let calls = Calls { transport, timeout };
        for repo in self.repositories().await? {
            let Some((local, held)) = self.opened(&repo, false).await? else {
                continue;
            };
            let targets = Targets {
                placement: Placement::new(map),
                repo,
                replicas,
                me: self.id(),
            };
            for ns in local.namespaces().await? {
                self.move_objects(&calls, &targets, &local, &ns, &mut moved)
                    .await?;
            }
            move_records(&calls, &targets, (&local, &held), &mut moved).await?;
        }
        Ok(moved)
    }

    /// Moves the objects of `ns` the node holds to their new owners that lack them.
    async fn move_objects<T: Transport>(
        &self,
        calls: &Calls<'_, T>,
        targets: &Targets,
        local: &Local<E>,
        ns: &Namespace,
        moved: &mut Moved,
    ) -> Result<(), StoreError> {
        let mut waiting: BTreeMap<NodeId, Vec<Hash>> = BTreeMap::new();
        let mut start = Bound::Unbounded;
        loop {
            let listed = local.ids_in(ns, start, Bound::Unbounded, PAGE).await?;
            for id in &listed.ids {
                moved.looked += 1;
                for node in targets.of(Key::Object(*id)) {
                    let batch = waiting.entry(node).or_default();
                    batch.push(*id);
                    if batch.len() >= BATCH {
                        let batch = std::mem::take(batch);
                        moved.objects += self
                            .move_batch(calls, targets.repo, ns, node, batch)
                            .await?;
                    }
                }
            }
            match listed.next {
                Some(next) => start = Bound::Excluded(next),
                None => break,
            }
        }
        for (node, batch) in waiting {
            if !batch.is_empty() {
                moved.objects += self
                    .move_batch(calls, targets.repo, ns, node, batch)
                    .await?;
            }
        }
        Ok(())
    }

    /// Gives `node` the objects of `ids` in `ns` of `repo` it lacks: gives how many.
    async fn move_batch<T: Transport>(
        &self,
        calls: &Calls<'_, T>,
        repo: RepoKey,
        ns: &Namespace,
        node: NodeId,
        ids: Vec<Hash>,
    ) -> Result<u64, StoreError> {
        let asked = Request::Has {
            repo,
            ns: ns.clone(),
            ids: ids.clone(),
        };
        let Response::Held(held) = calls.call(node, asked).await? else {
            return Err(StoreError::failed(format!(
                "store node {node} answered out of turn"
            )));
        };
        let lacking: Vec<Hash> = ids
            .into_iter()
            .zip(held)
            .filter_map(|(id, held)| (!held).then_some(id))
            .collect();
        if lacking.is_empty() {
            return Ok(0);
        }
        let mut frames: Vec<Arc<[u8]>> = Vec::new();
        for frame in self.get(&repo, ns, &lacking).await? {
            // Gone since it was listed: dropped with its namespace.
            if let Some(frame) = frame? {
                frames.push(frame.into());
            }
        }
        let count = u64::try_from(frames.len()).unwrap_or(u64::MAX);
        let put = Request::Put {
            repo,
            ns: ns.clone(),
            frames,
            hint: None,
        };
        let Response::Put(answers) = calls.call(node, put).await? else {
            return Err(StoreError::failed(format!(
                "store node {node} answered out of turn"
            )));
        };
        for answer in answers {
            answer?;
        }
        Ok(count)
    }
}

/// Moves the committed records the node holds to their new owners that lack them.
async fn move_records<E: Env, T: Transport>(
    calls: &Calls<'_, T>,
    targets: &Targets,
    (local, held): (&Local<E>, &RepoRecords),
    moved: &mut Moved,
) -> Result<(), StoreError> {
    let mut first: u16 = 0;
    loop {
        let last = first.saturating_add(LEAVES_AT_ONCE - 1);
        let leaves = held::in_leaves(local, held, &[(first, last)]).await?;
        let mut waiting: BTreeMap<NodeId, Records> = BTreeMap::new();
        for (key, value) in leaves.into_values().flatten() {
            moved.looked += 1;
            for node in targets.of(Key::Record(&key)) {
                waiting
                    .entry(node)
                    .or_default()
                    .push((key.clone(), value.clone()));
            }
        }
        for (node, records) in waiting {
            for batch in records.chunks(BATCH) {
                give_records(calls, targets.repo, node, batch.to_vec(), moved).await?;
            }
        }
        if last == u16::MAX {
            return Ok(());
        }
        first = last + 1;
    }
}

/// Gives `node` the records of `records` of `repo` it does not hold committed.
async fn give_records<T: Transport>(
    calls: &Calls<'_, T>,
    repo: RepoKey,
    node: NodeId,
    records: Vec<(Vec<u8>, Vec<u8>)>,
    moved: &mut Moved,
) -> Result<(), StoreError> {
    let asked = Request::GetRecords {
        repo,
        keys: records.iter().map(|(key, _)| key.clone()).collect(),
    };
    let Response::Records(found) = calls.call(node, asked).await? else {
        return Err(StoreError::failed(format!(
            "store node {node} answered out of turn"
        )));
    };
    let mut lacking = Vec::new();
    for ((key, value), found) in records.into_iter().zip(found) {
        match found {
            Some(held) if !held.provisional && held.value == value => {}
            Some(held) if !held.provisional => moved.disagreements += 1,
            _ => lacking.push((key, value)),
        }
    }
    let mut rest = lacking.as_slice();
    while !rest.is_empty() {
        let set = Request::SetRecords {
            repo,
            records: rest.to_vec(),
            provisional: false,
        };
        let count = u64::try_from(rest.len()).unwrap_or(u64::MAX);
        match calls.call(node, set).await? {
            Response::Set(Ok(_)) => {
                moved.records += count;
                return Ok(());
            }
            // Set since it was read, with another value: left as it is, and the records
            // after it set.
            Response::Set(Err(StoreError::RecordConflict { key, .. })) => {
                moved.disagreements += 1;
                let at = rest.iter().position(|(k, _)| *k == key).ok_or_else(|| {
                    StoreError::failed(format!("store node {node} refused a record not given"))
                })?;
                moved.records += u64::try_from(at).unwrap_or(u64::MAX);
                rest = &rest[at + 1..];
            }
            Response::Set(Err(error)) => return Err(error),
            _ => {
                return Err(StoreError::failed(format!(
                    "store node {node} answered out of turn"
                )));
            }
        }
    }
    Ok(())
}
