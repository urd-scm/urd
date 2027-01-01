//! Records through [`ReplicatedObjects`]: see [Records](crate::replicated#records).

use std::collections::BTreeMap;
use std::sync::Arc;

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
    /// The nodes that are fallbacks of each record of the run, in the first one's order.
    fallbacks: Vec<NodeId>,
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
            let placed = self.placed(placement, Key::Record(key));
            let mut owners = placed.owners;
            owners.sort_unstable();
            match runs.last_mut() {
                Some(run) if run.owners == owners => {
                    run.end = at + 1;
                    run.fallbacks.retain(|node| placed.fallbacks.contains(node));
                }
                _ => runs.push(Run {
                    start: at,
                    end: at + 1,
                    owners,
                    fallbacks: placed.fallbacks,
                }),
            }
        }
        runs
    }

    /// Sets the records of `run`: on its decider first, then on its other owners until `W`
    /// copies are durable. What the decider answered.
    async fn set_run(
        &self,
        placement: &Placement,
        run: &Run,
        records: &Arc<Vec<(Vec<u8>, Vec<u8>)>>,
    ) -> Result<Decided, StoreError> {
        let (_, writes) = self.quorum(placement);
        let slice = &records[run.start..run.end];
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

    /// Writes `prefix`, set on `decider`, to the other owners of `run` at once, and to its
    /// fallbacks with hints for those that fail, until `W` copies are durable, the
    /// decider's among them. The calls left go on on a task of their own.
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
            run.fallbacks.clone(),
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

    /// The value of the record `key`.
    pub(crate) async fn read_record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let values = self.read_records(&[key.to_vec()]).await?;
        Ok(values.into_iter().next().flatten())
    }

    /// The values of the records `keys`: each asked of its first node, then, for those not
    /// found, of every other node of its key at once.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if two nodes hold two values for one key, or if a key is
    /// found nowhere and `W` or more of its nodes did not answer.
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
            .flat_map(|(at, p)| {
                p.owners[1..]
                    .iter()
                    .chain(&p.fallbacks)
                    .map(move |&node| (at, node))
            })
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
                        "{} of the nodes of a record did not answer",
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
fn judge_set(response: Response) -> Verdict<Vec<SetOnce>> {
    match response {
        Response::Set(Ok(set)) => Verdict::Durable(set),
        Response::Set(Err(error)) | Response::Failed(error) => judge_error(error),
        other => Verdict::Failed(format!("an answer out of turn: {other:?}")),
    }
}
