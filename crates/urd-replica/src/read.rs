//! Reads of objects through [`ReplicatedObjects`]: see [Reading an
//! object](crate::replicated#reading-an-object).
//!
//! A read of one object asks the nodes of its id one after the other, in their order: the
//! owners, then its owners in the maps before whose keys are still moving, then the
//! fallbacks. It asks the next when the last one asked answered without a copy that
//! checks, or did not answer within its hedge delay. A read of many objects, or of whether
//! they are there, asks each node once for all the ids it is first for, then every other
//! node of the ids not settled yet at once.
//!
//! An object found nowhere is absent only if, in every map, fewer than `W` of its owners
//! did not answer: it was acknowledged on `W` owners of the map it was written under.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tokio::time::Instant;
use urd_store::{Namespace, StoreError, Stored};
use urd_types::Hash;

use crate::map::{ClusterMap, NodeId};
use crate::message::{Request, Response};
use crate::node::{foreign, unframe};
use crate::place::Key;
use crate::replicated::ReplicatedObjects;
use crate::transport::Transport;

/// An object found, with the frame it came in.
pub(crate) struct Found {
    pub(crate) stored: Stored,
    pub(crate) frame: Vec<u8>,
}

/// What a node answered about one object.
enum Answer {
    /// A copy that checks.
    Good(Found),
    /// No copy.
    Absent,
    /// A copy that fails its checks.
    Damaged,
    /// A whole frame of the object, of a type this version does not know (its tag): an
    /// object of a newer version. Not damage: it can't be checked here, only there.
    Foreign(u8),
    /// No answer: the node failed, or is out of reach.
    Unanswered,
    /// A refusal, which every node would give: a bubble in the trash.
    Refused(StoreError),
}

type Asked = Pin<Box<dyn Future<Output = (NodeId, Instant, Answer)> + Send>>;

/// A read of one object under way: the nodes to ask, in their order, and what they said.
struct Reading {
    candidates: Vec<NodeId>,
    owners: usize,
    next: usize,
    calls: FuturesUnordered<Asked>,
    /// The owners that answered without a good copy: to repair.
    lacking: Vec<NodeId>,
    unanswered: usize,
    /// The nodes that did not answer, or gave a damaged copy.
    silent: Vec<NodeId>,
    /// The tag of a copy of a type this version does not know, if a node sent one.
    foreign: Option<u8>,
}

impl Reading {
    /// Whether a node is left to ask.
    fn more(&self) -> bool {
        self.next < self.candidates.len()
    }
}

impl<T: Transport, M: ClusterMap> ReplicatedObjects<T, M> {
    /// The object `id` in `ns`, checked; `None` if it is absent.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if no node gave a copy that checks and `W` or more of the
    /// nodes of `id` did not answer: an acknowledged object may be on them.
    pub(crate) async fn read(&self, ns: &Namespace, id: Hash) -> Result<Option<Found>, StoreError> {
        let placement = self.placement();
        Self::check_nodes(&placement)?;
        let (_, writes) = self.quorum(&placement);
        let placed = self.placed(&placement, Key::Object(id));
        let owners = placed.owners.len();
        let old = self.old_owners(&placement, Key::Object(id));
        let mut reading = Reading {
            candidates: placed.owners.into_iter().chain(old).collect(),
            owners,
            next: 0,
            calls: FuturesUnordered::new(),
            lacking: Vec::new(),
            unanswered: 0,
            silent: Vec::new(),
            foreign: None,
        };
        let fallbacks = placed.fallbacks.into_iter();
        let fallbacks: Vec<NodeId> = fallbacks
            .filter(|n| !reading.candidates.contains(n))
            .collect();
        reading.candidates.extend(fallbacks);
        let request = Request::Get {
            repo: self.inner.repo,
            ns: ns.clone(),
            ids: vec![id],
        };
        self.ask(&mut reading, &request, id);
        while let Some((node, asked, answer)) = self.next_answer(&mut reading, &request, id).await {
            self.inner.latencies.note(node, asked.elapsed());
            let owner = reading.candidates[..reading.owners].contains(&node);
            match answer {
                Answer::Good(found) => {
                    self.repair(ns, &reading.lacking, &found.frame);
                    self.finish_aside(ns, reading, &found.frame);
                    return Ok(Some(found));
                }
                Answer::Absent => {
                    if owner {
                        reading.lacking.push(node);
                    }
                }
                // A damaged copy is no answer; the owner that holds it is repaired.
                Answer::Damaged => {
                    reading.unanswered += 1;
                    reading.silent.push(node);
                    if owner {
                        reading.lacking.push(node);
                    }
                }
                Answer::Foreign(tag) => reading.foreign = Some(tag),
                Answer::Unanswered => {
                    reading.unanswered += 1;
                    reading.silent.push(node);
                }
                Answer::Refused(error) => return Err(error),
            }
            self.ask(&mut reading, &request, id);
        }
        if let Some(tag) = reading.foreign {
            return Err(StoreError::failed(format!(
                "{id} is an object of a type this version does not know (tag {tag:#04x})"
            )));
        }
        let before = self.silent_before(&placement, Key::Object(id), &reading.silent);
        if reading.unanswered < writes && before.is_none() {
            Ok(None)
        } else {
            Err(StoreError::failed(format!(
                "{} of the nodes of {id} did not answer, or gave a damaged copy",
                before.unwrap_or(reading.unanswered)
            )))
        }
    }

    /// Asks the next node of `reading`, if one is left.
    fn ask(&self, reading: &mut Reading, request: &Request, id: Hash) {
        let Some(&node) = reading.candidates.get(reading.next) else {
            return;
        };
        reading.next += 1;
        let (transport, request) = (self.inner.transport.clone(), request.clone());
        let timeout = self.inner.config.timeout;
        let unverified = planted!(self.inner.bug, Unverified);
        reading.calls.push(Box::pin(async move {
            let asked = Instant::now();
            let call = transport.call(node, request);
            let copy = match tokio::time::timeout(timeout, call).await {
                Ok(Ok(Response::Frames(frames))) if frames.len() == 1 => {
                    match frames.into_iter().next() {
                        Some(Ok(Some(frame))) => match foreign(&frame, id) {
                            Some(tag) => Answer::Foreign(tag),
                            None => match verify(frame, id, unverified) {
                                Some(found) => Answer::Good(found),
                                None => Answer::Damaged,
                            },
                        },
                        Some(Ok(None)) => Answer::Absent,
                        Some(Err(error)) if error.is_refusal() => Answer::Refused(error),
                        // The node could not read its copy: damaged, as far as we know.
                        Some(Err(_)) => Answer::Damaged,
                        None => Answer::Unanswered,
                    }
                }
                Ok(Ok(Response::Failed(error))) if error.is_refusal() => Answer::Refused(error),
                _ => Answer::Unanswered,
            };
            (node, asked, copy)
        }));
    }

    /// The next answer of `reading`: asks the next node each time the last one asked takes
    /// longer than its hedge delay. `None` once every node answered.
    async fn next_answer(
        &self,
        reading: &mut Reading,
        request: &Request,
        id: Hash,
    ) -> Option<(NodeId, Instant, Answer)> {
        let config = &self.inner.config;
        loop {
            if !reading.more() {
                return reading.calls.next().await;
            }
            let last = reading.candidates[reading.next - 1];
            let delay = self
                .inner
                .latencies
                .hedge_delay(last, config.hedge_low, config.hedge_high);
            // Not even a timer's tick, a millisecond, for a node known to be slow.
            if delay.is_zero() {
                self.ask(reading, request, id);
                continue;
            }
            tokio::select! {
                biased;
                answer = reading.calls.next() => match answer {
                    Some(answer) => return Some(answer),
                    None => self.ask(reading, request, id),
                },
                () = tokio::time::sleep(delay) => self.ask(reading, request, id),
            }
        }
    }

    /// Lets the calls of `reading` still under way end on a task of their own, once the read
    /// has its answer: notes how long they took, and repairs the owners among them that
    /// answer without a copy that checks, with the object of `frame`.
    fn finish_aside(&self, ns: &Namespace, reading: Reading, frame: &[u8]) {
        if reading.calls.is_empty() {
            return;
        }
        let (this, ns, frame) = (self.clone(), ns.clone(), frame.to_vec());
        let owners = reading.candidates[..reading.owners].to_vec();
        let mut calls = reading.calls;
        tokio::spawn(async move {
            while let Some((node, asked, answer)) = calls.next().await {
                this.inner.latencies.note(node, asked.elapsed());
                if owners.contains(&node) && matches!(answer, Answer::Absent | Answer::Damaged) {
                    this.repair(&ns, &[node], &frame);
                }
            }
        });
    }

    /// Writes the object of `frame` back to `lacking`, the owners that answered without a
    /// copy that checks, on a task of its own.
    pub(crate) fn repair(&self, ns: &Namespace, lacking: &[NodeId], frame: &[u8]) {
        if lacking.is_empty() {
            return;
        }
        let frame: Arc<[u8]> = frame.into();
        for &node in lacking {
            let request = Request::Put {
                repo: self.inner.repo,
                ns: ns.clone(),
                frames: vec![frame.clone()],
                hint: None,
            };
            let transport = self.inner.transport.clone();
            let timeout = self.inner.config.timeout;
            tokio::spawn(async move {
                // A repair that fails is done again by the next read that meets the lack.
                let _ = tokio::time::timeout(timeout, transport.call(node, request)).await;
            });
        }
    }

    /// Whether each of `ids` is in `ns`.
    ///
    /// # Errors
    ///
    /// A node's refusal; [`StoreError::Failed`] if, for one of them, no node said it holds
    /// it and `W` or more of its nodes did not answer.
    pub(crate) async fn holds(
        &self,
        ns: &Namespace,
        ids: &[Hash],
    ) -> Result<Vec<bool>, StoreError> {
        let placement = self.placement();
        Self::check_nodes(&placement)?;
        let (_, writes) = self.quorum(&placement);
        let candidates: Vec<Vec<NodeId>> = ids
            .iter()
            .map(|id| {
                let placed = self.placed(&placement, Key::Object(*id));
                let mut nodes = placed.owners;
                for node in self.old_owners(&placement, Key::Object(*id)) {
                    nodes.push(node);
                }
                for node in placed.fallbacks {
                    if !nodes.contains(&node) {
                        nodes.push(node);
                    }
                }
                nodes
            })
            .collect();
        let mut tally = Tally {
            held: vec![false; ids.len()],
            unanswered: vec![0; ids.len()],
            silent: vec![Vec::new(); ids.len()],
            refused: None,
        };
        // First each id's first node; then, for the ids not found, every other node at once.
        let first: Vec<(usize, NodeId)> = candidates
            .iter()
            .enumerate()
            .map(|(at, c)| (at, c[0]))
            .collect();
        self.ask_held(ns, ids, &first, &mut tally).await;
        let rest: Vec<(usize, NodeId)> = candidates
            .iter()
            .enumerate()
            .filter(|(at, _)| !tally.held[*at])
            .flat_map(|(at, c)| c[1..].iter().map(move |&node| (at, node)))
            .collect();
        self.ask_held(ns, ids, &rest, &mut tally).await;
        if let Some(refused) = tally.refused {
            return Err(refused);
        }
        for at in (0..ids.len()).filter(|&at| !tally.held[at]) {
            let before = self.silent_before(&placement, Key::Object(ids[at]), &tally.silent[at]);
            if tally.unanswered[at] >= writes || before.is_some() {
                return Err(StoreError::failed(format!(
                    "{} of the nodes of {} did not answer",
                    before.unwrap_or(tally.unanswered[at]),
                    ids[at]
                )));
            }
        }
        Ok(tally.held)
    }

    /// Asks each node of `asks`, as (index in `ids`, node), whether it holds those ids, one
    /// call for each node, all at once, and notes in `tally` what they said.
    async fn ask_held(
        &self,
        ns: &Namespace,
        ids: &[Hash],
        asks: &[(usize, NodeId)],
        tally: &mut Tally,
    ) {
        let mut by_node: BTreeMap<NodeId, Vec<usize>> = BTreeMap::new();
        for &(at, node) in asks {
            by_node.entry(node).or_default().push(at);
        }
        let timeout = self.inner.config.timeout;
        let calls = by_node.into_iter().map(|(node, ats)| {
            let request = Request::Has {
                repo: self.inner.repo,
                ns: ns.clone(),
                ids: ats.iter().map(|&at| ids[at]).collect(),
            };
            let transport = self.inner.transport.clone();
            async move {
                let answer =
                    match tokio::time::timeout(timeout, transport.call(node, request)).await {
                        Ok(Ok(Response::Held(found))) if found.len() == ats.len() => Ok(found),
                        Ok(Ok(Response::Failed(error))) if error.is_refusal() => Err(Some(error)),
                        _ => Err(None),
                    };
                (node, ats, answer)
            }
        });
        for (node, ats, answer) in futures_util::future::join_all(calls).await {
            match answer {
                Ok(found) => {
                    for (at, yes) in ats.into_iter().zip(found) {
                        tally.held[at] |= yes;
                    }
                }
                Err(Some(error)) => tally.refused = Some(error),
                Err(None) => {
                    for at in ats {
                        tally.unanswered[at] += 1;
                        tally.silent[at].push(node);
                    }
                }
            }
        }
    }
}

/// What the nodes asked said about whether they hold some ids: for each id, whether one
/// holds it, and how many did not answer; and a refusal, if one refused.
struct Tally {
    held: Vec<bool>,
    unanswered: Vec<usize>,
    /// For each id, the nodes that did not answer.
    silent: Vec<Vec<NodeId>>,
    refused: Option<StoreError>,
}

/// The object of `frame` if it is one whole frame of the object `id`, of a known type,
/// whose bytes hash to `id` under that type; `None` if it fails a check. The hash is not
/// checked if `unverified` (the deliberate bug [`Bug::Unverified`](crate::Bug::Unverified)).
pub(crate) fn verify(frame: Vec<u8>, id: Hash, unverified: bool) -> Option<Found> {
    let (ty, found_id, bytes) = unframe(&frame).ok()?;
    if found_id != id || (!unverified && ty.hash(&bytes) != id) {
        return None;
    }
    Some(Found {
        stored: Stored { ty, bytes },
        frame,
    })
}
