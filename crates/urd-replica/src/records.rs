//! Records through [`ReplicatedObjects`]: see [Records](crate::replicated#records).

use std::collections::BTreeMap;
use std::sync::Arc;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use urd_store::{SetOnce, StoreError};

use crate::map::{ClusterMap, NodeId};
use crate::message::{Request, Response};
use crate::place::{Key, Placement};
use crate::quorum::{Quorum, Verdict};
use crate::replicated::ReplicatedObjects;
use crate::transport::Transport;
use crate::write::{Ended, gather, judge_error, short};

/// A run of records of one call of `set_records`: records `start..end`, whose keys have the
/// same owners.
#[derive(Debug)]
struct Run {
    start: usize,
    end: usize,
    /// The owners, by number: the first is the decider, or the next if it fails.
    owners: Vec<NodeId>,
}

/// The records to write back to each owner that lacked them.
type Repairs = BTreeMap<NodeId, Vec<(Vec<u8>, Vec<u8>)>>;

/// What the decider of a run answered: the records it set, in order, up to the first that
/// holds another value, and that conflict.
type Decided = (Vec<SetOnce>, Option<StoreError>);

impl<T: Transport, M: ClusterMap> ReplicatedObjects<T, M> {
    /// Sets `records`, in their order: run after run, each durable on `W` nodes before the
    /// next starts.
    pub(crate) async fn set_all(
        &self,
        records: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<SetOnce>, StoreError> {
        urd_store::check_records(&records)?;
        if records.is_empty() {
            return Ok(Vec::new());
        }
        let placement = self.placement();
        Self::check_nodes(&placement)?;
        let runs = self.runs(&placement, &records);
        let records = Arc::new(records);
        if planted!(self.inner.bug, RunsAtOnce) {
            let all = runs
                .iter()
                .map(|run| self.set_run(&placement, run, &records));
            let mut answers = Vec::new();
            for decided in futures_util::future::join_all(all).await {
                let (set, conflict) = decided?;
                answers.extend(set);
                if let Some(conflict) = conflict {
                    return Err(conflict);
                }
            }
            return Ok(answers);
        }
        let mut answers = Vec::with_capacity(records.len());
        for run in &runs {
            let (set, conflict) = self.set_run(&placement, run, &records).await?;
            answers.extend(set);
            if let Some(conflict) = conflict {
                return Err(conflict);
            }
        }
        Ok(answers)
    }

    /// Cuts `records` into runs: the longest stretches, in order, whose keys have the same
    /// owners.
    fn runs(&self, placement: &Placement, records: &[(Vec<u8>, Vec<u8>)]) -> Vec<Run> {
        let mut runs: Vec<Run> = Vec::new();
        for (at, (key, _)) in records.iter().enumerate() {
            let mut owners = self.placed(placement, Key::Record(key)).owners;
            owners.sort_unstable();
            match runs.last_mut() {
                Some(run) if run.owners == owners => run.end = at + 1,
                _ => runs.push(Run {
                    start: at,
                    end: at + 1,
                    owners,
                }),
            }
        }
        runs
    }

    /// Sets the records of `run`: reads them from its owners first, then sets those before
    /// the first that an owner holds with another value on its decider, then on its other
    /// owners until `W` copies are durable. The records set, and the first conflict.
    async fn set_run(
        &self,
        placement: &Placement,
        run: &Run,
        records: &Arc<Vec<(Vec<u8>, Vec<u8>)>>,
    ) -> Result<Decided, StoreError> {
        let (_, writes) = self.quorum(placement);
        let mut slice = &records[run.start..run.end];
        let held = self.held(run, slice, writes).await?;
        if let Some((at, _)) = &held {
            slice = &slice[..*at];
        }
        let early = held.map(|(_, conflict)| conflict);
        if slice.is_empty() {
            return Ok((Vec::new(), early));
        }
        let (set, conflict) = self.decided(run, slice, writes).await?;
        // A conflict the decider found comes before the one the owners' values showed.
        Ok((set, conflict.or(early)))
    }

    /// Sets `slice`, records of `run` that no owner holds with another value as far as the
    /// owners read, on the decider, then on the other owners until `W` copies are durable.
    async fn decided(
        &self,
        run: &Run,
        slice: &[(Vec<u8>, Vec<u8>)],
        writes: usize,
    ) -> Result<Decided, StoreError> {
        let mut failures = Vec::new();
        let mut answered = None;
        for &decider in &run.owners {
            match self.decide(decider, slice).await {
                Ok(answer) => {
                    answered = Some((decider, answer));
                    break;
                }
                Err(Verdict::Refused(error)) => return Err(error),
                Err(Verdict::Failed(why)) => failures.push(format!("{decider}: {why}")),
                Err(Verdict::Durable(never)) => match never {},
            }
        }
        let Some((decider, (set, conflict))) = answered else {
            return Err(StoreError::failed(format!(
                "no owner of the records took them ({})",
                failures.join("; ")
            )));
        };
        let prefix: Vec<(Vec<u8>, Vec<u8>)> = slice[..set.len()].to_vec();
        if prefix.is_empty() {
            return Ok((set, conflict));
        }
        self.copy_run(run, decider, prefix, writes).await?;
        Ok((set, conflict))
    }

    /// Asks `decider` to set `slice`: the records it set, up to the first that holds another
    /// value, with that conflict; or why it did not answer.
    async fn decide(
        &self,
        decider: NodeId,
        slice: &[(Vec<u8>, Vec<u8>)],
    ) -> Result<Decided, Verdict<std::convert::Infallible>> {
        let request = Request::SetRecords {
            repo: self.inner.repo,
            records: slice.to_vec(),
            hint: None,
        };
        let call = self.inner.transport.call(decider, request);
        let answer = match tokio::time::timeout(self.inner.config.timeout, call).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(unreachable)) => return Err(Verdict::Failed(unreachable.why)),
            Err(_) => return Err(Verdict::Failed("no answer in time".to_owned())),
        };
        match answer {
            Response::Set(Ok(set)) if set.len() == slice.len() => Ok((set, None)),
            Response::Set(Err(StoreError::RecordConflict { key, existing })) => {
                // The first record of `key` whose value is not the one it holds.
                let at = slice
                    .iter()
                    .position(|(k, v)| *k == key && *v != existing)
                    .ok_or_else(|| {
                        Verdict::Failed("a conflict on a record not asked".to_owned())
                    })?;
                let set = slice[..at].iter().map(|_| SetOnce::Same).collect();
                Ok((set, Some(StoreError::RecordConflict { key, existing })))
            }
            Response::Set(Err(error)) | Response::Failed(error) => Err(judge_error(error)),
            other => Err(Verdict::Failed(format!("an answer out of turn: {other:?}"))),
        }
    }

    /// Writes `prefix`, set on `decider`, to the other owners of `run` at once, until `W`
    /// copies are durable, the decider's among them; never to fallbacks, so that a record
    /// acknowledged is on `W` owners, where [`held`](Self::held) finds it. The calls left go
    /// on on a task of their own.
    async fn copy_run(
        &self,
        run: &Run,
        decider: NodeId,
        prefix: Vec<(Vec<u8>, Vec<u8>)>,
        writes: usize,
    ) -> Result<(), StoreError> {
        let repo = self.inner.repo;
        let request = Arc::new(move |hint| Request::SetRecords {
            repo,
            records: prefix.clone(),
            hint,
        });
        let mut quorum = Quorum::new(
            self.inner.transport.clone(),
            self.inner.config.timeout,
            request,
            judge_set,
            Vec::new(),
        );
        for &owner in run.owners.iter().filter(|&&owner| owner != decider) {
            quorum.send(owner, None);
        }
        let ended = gather(&mut quorum, writes - 1, None, self.inner.config.grace).await;
        let answer = match ended {
            Ended::Durable => Ok(()),
            Ended::Refused(error) => Err(error),
            Ended::Short => Err(short(&quorum, writes - 1)),
        };
        quorum.finish_aside();
        answer
    }

    /// Reads the records of `slice`, of `run`, from its owners, before any is written: the
    /// first that an owner holds with another value, at its index in `slice`, with the
    /// conflict to answer. Waits for the answers of `R − W + 1` owners, then [`grace`] for
    /// the others: every record acknowledged is on `W` owners, so at least one of the owners
    /// that answered holds it.
    ///
    /// [`grace`]: crate::Config::grace
    async fn held(
        &self,
        run: &Run,
        slice: &[(Vec<u8>, Vec<u8>)],
        writes: usize,
    ) -> Result<Option<(usize, StoreError)>, StoreError> {
        let needed = (run.owners.len() + 1).saturating_sub(writes).max(1);
        let keys: Vec<Vec<u8>> = slice.iter().map(|(key, _)| key.clone()).collect();
        let timeout = self.inner.config.timeout;
        let mut calls: FuturesUnordered<_> = run
            .owners
            .iter()
            .map(|&node| {
                let request = Request::GetRecords {
                    repo: self.inner.repo,
                    keys: keys.clone(),
                };
                let call = self.inner.transport.call(node, request);
                async move { (node, tokio::time::timeout(timeout, call).await) }
            })
            .collect();
        let (mut answered, mut failures, mut first) = (0, Vec::new(), None);
        let mut until = None;
        loop {
            let next = match until {
                None => calls.next().await,
                Some(at) => match tokio::time::timeout_at(at, calls.next()).await {
                    Ok(next) => next,
                    Err(_) => break,
                },
            };
            let Some((node, answer)) = next else { break };
            match answer {
                Ok(Ok(Response::Records(values))) if values.len() == slice.len() => {
                    answered += 1;
                    first = earliest(first, other_value(slice, &values));
                    if answered == needed {
                        until = Some(tokio::time::Instant::now() + self.inner.config.grace);
                    }
                }
                Ok(Ok(other)) => failures.push(format!("{node}: an answer out of turn: {other:?}")),
                Ok(Err(unreachable)) => failures.push(format!("{node}: {}", unreachable.why)),
                Err(_) => failures.push(format!("{node}: no answer in time")),
            }
        }
        if answered < needed {
            return Err(StoreError::failed(format!(
                "{answered} owners of the records answered, {needed} are needed to know no \
                 other value is set ({})",
                failures.join("; ")
            )));
        }
        Ok(first.map(|(at, existing)| {
            let key = slice[at].0.clone();
            (at, StoreError::RecordConflict { key, existing })
        }))
    }

    /// The value of the record `key`.
    pub(crate) async fn read_record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let values = self.read_records(&[key.to_vec()]).await?;
        Ok(values.into_iter().next().flatten())
    }

    /// The values of the records `keys`: each asked of its first owner, then, for those not
    /// found, of every other owner of its key at once.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if two owners hold two values for one key, or if a key is
    /// found nowhere and `W` or more of its owners did not answer.
    pub(crate) async fn read_records(
        &self,
        keys: &[Vec<u8>],
    ) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let placement = self.placement();
        Self::check_nodes(&placement)?;
        let (_, writes) = self.quorum(&placement);
        let placed: Vec<_> = keys
            .iter()
            .map(|key| self.placed(&placement, Key::Record(key)))
            .collect();
        let mut seen = vec![Seen::default(); keys.len()];
        let first: Vec<(usize, NodeId)> = placed
            .iter()
            .enumerate()
            .map(|(at, p)| (at, p.owners[0]))
            .collect();
        self.ask_records(keys, &first, &mut seen).await;
        let rest: Vec<(usize, NodeId)> = placed
            .iter()
            .enumerate()
            .filter(|(at, _)| seen[*at].value.is_none())
            .flat_map(|(at, p)| p.owners[1..].iter().map(move |&node| (at, node)))
            .collect();
        self.ask_records(keys, &rest, &mut seen).await;
        let mut repairs: Repairs = BTreeMap::new();
        let mut values = Vec::with_capacity(keys.len());
        for (at, seen) in seen.into_iter().enumerate() {
            if seen.disagree {
                return Err(StoreError::failed(format!(
                    "two values for one record, on two nodes: {:?}",
                    String::from_utf8_lossy(&keys[at])
                )));
            }
            match seen.value {
                Some(value) => {
                    // Repaired only once on `W` nodes: so is every record before it.
                    if seen.holders >= writes {
                        for node in seen
                            .lacking
                            .iter()
                            .filter(|n| placed[at].owners.contains(n))
                        {
                            repairs
                                .entry(*node)
                                .or_default()
                                .push((keys[at].clone(), value.clone()));
                        }
                    }
                    values.push(Some(value));
                }
                None if seen.unanswered >= writes => {
                    return Err(StoreError::failed(format!(
                        "{} of the owners of a record did not answer",
                        seen.unanswered
                    )));
                }
                None => values.push(None),
            }
        }
        self.repair_records(repairs);
        Ok(values)
    }

    /// Asks each node of `asks`, as (index in `keys`, node), for those records, one call
    /// for each node, all at once; notes in `seen` what each said.
    async fn ask_records(&self, keys: &[Vec<u8>], asks: &[(usize, NodeId)], seen: &mut [Seen]) {
        let mut by_node: BTreeMap<NodeId, Vec<usize>> = BTreeMap::new();
        for &(at, node) in asks {
            by_node.entry(node).or_default().push(at);
        }
        let timeout = self.inner.config.timeout;
        let calls = by_node.into_iter().map(|(node, ats)| {
            let request = Request::GetRecords {
                repo: self.inner.repo,
                keys: ats.iter().map(|&at| keys[at].clone()).collect(),
            };
            let call = self.inner.transport.call(node, request);
            async move {
                let answer = match tokio::time::timeout(timeout, call).await {
                    Ok(Ok(Response::Records(found))) if found.len() == ats.len() => Some(found),
                    _ => None,
                };
                (node, ats, answer)
            }
        });
        for (node, ats, answer) in futures_util::future::join_all(calls).await {
            let Some(found) = answer else {
                for at in ats {
                    seen[at].unanswered += 1;
                }
                continue;
            };
            for (at, value) in ats.into_iter().zip(found) {
                seen[at].note(node, value);
            }
        }
    }

    /// Writes records back to the owners that lacked them, on a task of its own.
    fn repair_records(&self, repairs: Repairs) {
        for (node, records) in repairs {
            let request = Request::SetRecords {
                repo: self.inner.repo,
                records,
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
}

/// What the nodes asked said about one record.
#[derive(Clone, Default)]
struct Seen {
    value: Option<Vec<u8>>,
    holders: usize,
    lacking: Vec<NodeId>,
    unanswered: usize,
    disagree: bool,
}

impl Seen {
    /// Notes that `node` holds `value`, or lacks the record.
    fn note(&mut self, node: NodeId, value: Option<Vec<u8>>) {
        match (value, &self.value) {
            (None, _) => self.lacking.push(node),
            (Some(value), Some(known)) => {
                self.disagree |= value != *known;
                self.holders += 1;
            }
            (Some(value), None) => {
                self.value = Some(value);
                self.holders += 1;
            }
        }
    }
}

/// What a node's answer to a write of records says.
/// The first record of `slice` that `values`, a node's values of its keys, holds with another
/// value: its index, and that value.
fn other_value(
    slice: &[(Vec<u8>, Vec<u8>)],
    values: &[Option<Vec<u8>>],
) -> Option<(usize, Vec<u8>)> {
    slice
        .iter()
        .zip(values)
        .position(|((_, mine), held)| held.as_ref().is_some_and(|held| held != mine))
        .and_then(|at| values[at].clone().map(|held| (at, held)))
}

/// The earlier of two records found with another value.
fn earliest(
    one: Option<(usize, Vec<u8>)>,
    two: Option<(usize, Vec<u8>)>,
) -> Option<(usize, Vec<u8>)> {
    match (one, two) {
        (Some(one), Some(two)) => Some(if two.0 < one.0 { two } else { one }),
        (one, two) => one.or(two),
    }
}

fn judge_set(response: Response) -> Verdict<Vec<SetOnce>> {
    match response {
        Response::Set(Ok(set)) => Verdict::Durable(set),
        Response::Set(Err(error)) | Response::Failed(error) => judge_error(error),
        other => Verdict::Failed(format!("an answer out of turn: {other:?}")),
    }
}
