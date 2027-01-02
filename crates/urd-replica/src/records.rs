//! Records through [`ReplicatedObjects`]: see [Records](crate::replicated#records).

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use urd_store::{SetOnce, StoreError};

use crate::held::{Held, other_provisional};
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

/// The most runs set provisional at once.
const RUNS_AT_ONCE: usize = 32;

/// The commits of a call of `set_records`: each once the one before is done, the last one
/// under way while the next run is set provisional; and the answers so far.
#[derive(Default)]
struct Writing<'a> {
    under_way: Option<Commit<'a>>,
    answers: Vec<SetOnce>,
}

/// A commit of a run, under way.
type Commit<'a> = Pin<Box<dyn Future<Output = Result<(), StoreError>> + Send + 'a>>;

impl<'a> Writing<'a> {
    /// `staged`, once the commit under way, if any, is done: the failure of either.
    async fn then(&mut self, staged: Result<Decided, StoreError>) -> Result<Decided, StoreError> {
        if let Some(commit) = self.under_way.take() {
            commit.await?;
        }
        staged
    }

    /// Starts `commit`, the commit of the next run, once the one under way is done.
    fn commit(&mut self, commit: impl Future<Output = Result<(), StoreError>> + Send + 'a) {
        self.under_way = Some(Box::pin(commit));
    }

    /// The answers, once the last commit is done.
    async fn finish(mut self) -> Result<Vec<SetOnce>, StoreError> {
        if let Some(commit) = self.under_way.take() {
            commit.await?;
        }
        Ok(self.answers)
    }
}

/// Why a decider did not take the records of a run.
enum Busy {
    /// It holds another value of one of them provisional.
    Provisional(String),
    /// It refused them, or failed.
    Verdict(Verdict<std::convert::Infallible>),
}

impl<T: Transport, M: ClusterMap> ReplicatedObjects<T, M> {
    /// Sets `records`, in their order: reads the keys of every run from its owners at once,
    /// then sets each run provisional on `W` owners, one after the other, and commits it on
    /// `W` owners while the next is set provisional, each commit once the one before is
    /// done. A key given twice with two values is a conflict at its second record.
    pub(crate) async fn set_all(
        &self,
        mut records: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<SetOnce>, StoreError> {
        urd_store::check_records(&records)?;
        if records.is_empty() {
            return Ok(Vec::new());
        }
        let placement = self.placement();
        Self::check_nodes(&placement)?;
        let (_, writes) = self.quorum(&placement);
        let twice = given_twice(&records);
        if let Some((at, _)) = &twice {
            records.truncate(*at);
        }
        let runs = self.runs(&placement, &records);
        let (runs_ref, records_ref) = (&runs, &records);
        let helds: Vec<Result<Option<(usize, StoreError)>, StoreError>> =
            futures_util::stream::iter(0..runs.len())
                .map(move |at| {
                    let run = &runs_ref[at];
                    self.held(run, &records_ref[run.start..run.end], writes)
                })
                .buffered(RUNS_AT_ONCE)
                .collect()
                .await;
        if planted!(self.inner.bug, RunsAtOnce) {
            return self.all_at_once(&placement, &runs, &records, helds).await;
        }
        let mut writing = Writing::default();
        for (run, held) in runs.iter().zip(helds) {
            let staged = match held {
                Ok(held) => self.stage(run, &records, held, writes).await,
                Err(error) => Err(error),
            };
            // The commit of the run before, under way meanwhile, ends first.
            let staged = writing.then(staged).await?;
            let slice = records[run.start..run.start + staged.0.len()].to_vec();
            writing.commit(self.commit(&placement, run, slice));
            writing.answers.extend(staged.0);
            if let Some(conflict) = staged.1 {
                writing.finish().await?;
                return Err(conflict);
            }
        }
        let answers = writing.finish().await?;
        match twice {
            Some((_, conflict)) => Err(conflict),
            None => Ok(answers),
        }
    }

    /// Sets every run at once, each committed as soon as it is provisional on `W` owners:
    /// the deliberate bug [`Bug::RunsAtOnce`](crate::Bug::RunsAtOnce).
    async fn all_at_once(
        &self,
        placement: &Placement,
        runs: &[Run],
        records: &[(Vec<u8>, Vec<u8>)],
        helds: Vec<Result<Option<(usize, StoreError)>, StoreError>>,
    ) -> Result<Vec<SetOnce>, StoreError> {
        let (_, writes) = self.quorum(placement);
        let each = runs.iter().zip(helds).map(|(run, held)| async move {
            let (set, conflict) = self.stage(run, records, held?, writes).await?;
            let slice = records[run.start..run.start + set.len()].to_vec();
            self.commit(placement, run, slice).await?;
            Ok::<_, StoreError>((set, conflict))
        });
        let mut answers = Vec::new();
        for staged in futures_util::future::join_all(each).await {
            let (set, conflict) = staged?;
            answers.extend(set);
            if let Some(conflict) = conflict {
                return Err(conflict);
            }
        }
        Ok(answers)
    }

    /// Sets the records of `run` provisional, up to the first that `held`, what the owners
    /// read, found committed with another value: on its decider, then on its other owners
    /// until `W` copies are durable. The records set, and the first conflict.
    async fn stage(
        &self,
        run: &Run,
        records: &[(Vec<u8>, Vec<u8>)],
        held: Option<(usize, StoreError)>,
        writes: usize,
    ) -> Result<Decided, StoreError> {
        let mut slice = &records[run.start..run.end];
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

    /// Sets `slice`, records of `run` that no owner holds committed with another value as
    /// far as the owners read, provisional on the decider, then on the other owners until
    /// `W` copies are durable.
    async fn decided(
        &self,
        run: &Run,
        slice: &[(Vec<u8>, Vec<u8>)],
        writes: usize,
    ) -> Result<Decided, StoreError> {
        let mut failures = Vec::new();
        let mut answered = None;
        for &decider in &run.owners {
            match self.decide_waiting(decider, slice).await {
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

    /// Asks `decider` to set `slice` provisional, as [`decide`](Self::decide) does; while
    /// it holds another value of a record provisional, asks again, for [`grace`] at most: a
    /// writer of that value may be under way, and its commit turns the refusal into a
    /// conflict. Past that, the value is taken for one a failed write left, and the next
    /// owner may overrule it.
    ///
    /// [`grace`]: crate::Config::grace
    async fn decide_waiting(
        &self,
        decider: NodeId,
        slice: &[(Vec<u8>, Vec<u8>)],
    ) -> Result<Decided, Verdict<std::convert::Infallible>> {
        let until = tokio::time::Instant::now() + self.inner.config.grace;
        let mut wait = Duration::from_millis(1);
        loop {
            match self.decide(decider, slice).await {
                Err(Busy::Provisional(_)) if tokio::time::Instant::now() + wait < until => {
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(Duration::from_millis(16));
                }
                Err(Busy::Provisional(why)) => return Err(Verdict::Failed(why)),
                Err(Busy::Verdict(verdict)) => return Err(verdict),
                Ok(taken) => return Ok(taken),
            }
        }
    }

    /// Asks `decider` to set `slice` provisional: the records it set, up to the first that
    /// holds another value committed, with that conflict; or why it did not answer.
    async fn decide(&self, decider: NodeId, slice: &[(Vec<u8>, Vec<u8>)]) -> Result<Decided, Busy> {
        let request = Request::SetRecords {
            repo: self.inner.repo,
            records: slice.to_vec(),
            provisional: true,
        };
        let call = self.inner.transport.call(decider, request);
        let failed = |why| Busy::Verdict(Verdict::Failed(why));
        let answer = match tokio::time::timeout(self.inner.config.timeout, call).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(unreachable)) => return Err(failed(unreachable.why)),
            Err(_) => return Err(failed("no answer in time".to_owned())),
        };
        match answer {
            Response::Set(Ok(set)) if set.len() == slice.len() => Ok((set, None)),
            Response::Set(Err(StoreError::RecordConflict { key, existing })) => {
                // The first record of `key` whose value is not the one it holds.
                let at = slice
                    .iter()
                    .position(|(k, v)| *k == key && *v != existing)
                    .ok_or_else(|| failed("a conflict on a record not asked".to_owned()))?;
                let set = slice[..at].iter().map(|_| SetOnce::Same).collect();
                Ok((set, Some(StoreError::RecordConflict { key, existing })))
            }
            Response::Set(Err(error)) if other_provisional(&error).is_some() => {
                Err(Busy::Provisional(error.to_string()))
            }
            Response::Set(Err(error)) | Response::Failed(error) => {
                Err(Busy::Verdict(judge_error(error)))
            }
            other => Err(failed(format!("an answer out of turn: {other:?}"))),
        }
    }

    /// Writes `prefix`, set provisional on `decider`, provisional to the other owners of
    /// `run` at once, until `W` copies are durable, the decider's among them; never to
    /// fallbacks, so that a record is on `W` owners, where [`held`](Self::held) finds it.
    /// The calls left go on on a task of their own.
    async fn copy_run(
        &self,
        run: &Run,
        decider: NodeId,
        prefix: Vec<(Vec<u8>, Vec<u8>)>,
        writes: usize,
    ) -> Result<(), StoreError> {
        let targets: Vec<NodeId> = run
            .owners
            .iter()
            .copied()
            .filter(|&owner| owner != decider)
            .collect();
        self.write_owners(&targets, prefix, true, writes - 1).await
    }

    /// Commits the records of `slice`, set provisional on `W` owners of `run`, on its
    /// owners at once, until `W` of them hold them committed. The calls left go on on a
    /// task of their own.
    async fn commit(
        &self,
        placement: &Placement,
        run: &Run,
        slice: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        if slice.is_empty() {
            return Ok(());
        }
        let (_, writes) = self.quorum(placement);
        self.write_owners(&run.owners, slice, false, writes).await
    }

    /// Writes `records` to `targets` at once, provisional if `provisional` asks, until
    /// `needed` of them answered them durable. The calls left go on on a task of their own.
    async fn write_owners(
        &self,
        targets: &[NodeId],
        records: Vec<(Vec<u8>, Vec<u8>)>,
        provisional: bool,
        needed: usize,
    ) -> Result<(), StoreError> {
        let repo = self.inner.repo;
        let request = Arc::new(move |_| Request::SetRecords {
            repo,
            records: records.clone(),
            provisional,
        });
        let mut quorum = Quorum::new(
            self.inner.transport.clone(),
            self.inner.config.timeout,
            request,
            judge_set,
            Vec::new(),
        );
        for &target in targets {
            quorum.send(target, None);
        }
        let ended = gather(&mut quorum, needed, None, self.inner.config.grace).await;
        let answer = match ended {
            Ended::Durable => Ok(()),
            Ended::Refused(error) => Err(error),
            Ended::Short => Err(short(&quorum, needed)),
        };
        quorum.finish_aside();
        answer
    }

    /// Reads the records of `slice`, of `run`, from its owners, before any is written: the
    /// first that an owner holds committed with another value, at its index in `slice`,
    /// with the conflict to answer. Waits for the answers of `R − W + 1` owners, then
    /// [`grace`] for the others: every record acknowledged is committed on `W` owners, so at
    /// least one of the owners that answered holds it. While the keys of maps before are
    /// still moving, it waits as much of their owners in each of those maps. A value
    /// another holds provisional is not a conflict: the writes meet it, and it may be a
    /// write that failed.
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
        let before = self.owners_before(&keys);
        let mut asked = run.owners.clone();
        for node in before.iter().flatten() {
            if !asked.contains(node) {
                asked.push(*node);
            }
        }
        let mut calls: FuturesUnordered<_> = asked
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
        let mut heard: Vec<NodeId> = Vec::new();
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
                    heard.push(node);
                    answered = run.owners.iter().filter(|o| heard.contains(o)).count();
                    first = earliest(first, other_value(slice, &values));
                    if until.is_none()
                        && answered >= needed
                        && heard_before(&before, &heard, writes)
                    {
                        until = Some(tokio::time::Instant::now() + self.inner.config.grace);
                    }
                }
                Ok(Ok(other)) => failures.push(format!("{node}: an answer out of turn: {other:?}")),
                Ok(Err(unreachable)) => failures.push(format!("{node}: {}", unreachable.why)),
                Err(_) => failures.push(format!("{node}: no answer in time")),
            }
        }
        if answered < needed || !heard_before(&before, &heard, writes) {
            return Err(StoreError::failed(format!(
                "{answered} owners of the records answered, {needed} are needed to know no \
                 other value is set, in each map whose keys are still moving ({})",
                failures.join("; ")
            )));
        }
        Ok(first.map(|(at, existing)| {
            let key = slice[at].0.clone();
            (at, StoreError::RecordConflict { key, existing })
        }))
    }

    /// The owners of the keys of `keys` in each map before the placement whose keys are
    /// still moving, each set of owners once; none if there is no such map.
    fn owners_before(&self, keys: &[Vec<u8>]) -> Vec<Vec<NodeId>> {
        let placement = self.placement();
        if placement.before().is_empty() || planted!(self.inner.bug, OldOwnersForgotten) {
            return Vec::new();
        }
        let (repo, replicas) = (self.inner.repo, self.inner.config.replicas);
        let sets: std::collections::BTreeSet<Vec<NodeId>> = keys
            .iter()
            .flat_map(|key| {
                let by_map = placement.owners_by_map(&repo, Key::Record(key), replicas);
                by_map.into_iter().skip(1).map(|mut owners| {
                    owners.sort_unstable();
                    owners
                })
            })
            .collect();
        sets.into_iter().collect()
    }

    /// The value of the record `key`.
    pub(crate) async fn read_record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let values = self.read_records(&[key.to_vec()]).await?;
        Ok(values.into_iter().next().flatten())
    }

    /// The values of the records `keys`: each asked of its first owner, then, for those it
    /// does not hold committed, of every other owner of its key at once.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if two owners hold two values committed for one key, or if a
    /// key is found committed nowhere and `W` or more of its owners did not answer.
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
        let mut rest: Vec<(usize, NodeId)> = Vec::new();
        for (at, p) in placed.iter().enumerate() {
            if seen[at].value.is_some() {
                continue;
            }
            rest.extend(p.owners[1..].iter().map(|&node| (at, node)));
            let old = self.old_owners(&placement, Key::Record(&keys[at]));
            rest.extend(old.into_iter().map(|node| (at, node)));
        }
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
                    // Repaired only once committed on `W` nodes: so is every record
                    // before it.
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
                None if seen.unanswered(&placed[at].owners) >= writes => {
                    return Err(StoreError::failed(format!(
                        "{} of the owners of a record did not answer",
                        seen.unanswered(&placed[at].owners)
                    )));
                }
                None if self
                    .silent_before(&placement, Key::Record(&keys[at]), &seen.silent)
                    .is_some() =>
                {
                    return Err(StoreError::failed(
                        "too many owners of a record, in a map before, did not answer",
                    ));
                }
                // Held provisional alone, or nowhere: never acknowledged.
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
                    seen[at].silent.push(node);
                }
                continue;
            };
            for (at, held) in ats.into_iter().zip(found) {
                seen[at].note(node, held);
            }
        }
    }

    /// Writes records back, committed, to the owners that lacked them, on a task of its
    /// own.
    fn repair_records(&self, repairs: Repairs) {
        for (node, records) in repairs {
            let request = Request::SetRecords {
                repo: self.inner.repo,
                records,
                provisional: false,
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
    /// The value committed.
    value: Option<Vec<u8>>,
    /// The nodes that hold it committed.
    holders: usize,
    /// The nodes that lack it committed: that hold nothing, or a value provisional.
    lacking: Vec<NodeId>,
    /// The nodes that did not answer.
    silent: Vec<NodeId>,
    /// Whether two nodes hold two values committed.
    disagree: bool,
}

impl Seen {
    /// How many of `owners` did not answer.
    fn unanswered(&self, owners: &[NodeId]) -> usize {
        owners.iter().filter(|o| self.silent.contains(o)).count()
    }

    /// Notes what `node` holds of the record.
    fn note(&mut self, node: NodeId, held: Option<Held>) {
        let Some(Held {
            value,
            provisional: false,
        }) = held
        else {
            self.lacking.push(node);
            return;
        };
        match &self.value {
            Some(known) => self.disagree |= value != *known,
            None => self.value = Some(value),
        }
        self.holders += 1;
    }
}

/// Whether of each set of owners of `before`, `R − W + 1` answered (among `heard`): a
/// record acknowledged under that map is committed on `W` of them.
fn heard_before(before: &[Vec<NodeId>], heard: &[NodeId], writes: usize) -> bool {
    before.iter().all(|owners| {
        let writes = writes.clamp(1, owners.len().max(1));
        let needed = (owners.len() + 1).saturating_sub(writes).max(1);
        owners.iter().filter(|o| heard.contains(o)).count() >= needed
    })
}

/// The first record of `slice` that `values`, a node's records of its keys, holds committed
/// with another value: its index, and that value.
fn other_value(slice: &[(Vec<u8>, Vec<u8>)], values: &[Option<Held>]) -> Option<(usize, Vec<u8>)> {
    let other = |(_, mine): &(Vec<u8>, Vec<u8>), held: &Option<Held>| {
        held.as_ref()
            .is_some_and(|held| !held.provisional && held.value != *mine)
    };
    let at = slice
        .iter()
        .zip(values)
        .position(|(record, held)| other(record, held))?;
    values[at].clone().map(|held| (at, held.value))
}

/// The first record of `records` whose key an earlier record has with another value: its
/// index, and the conflict it answers.
fn given_twice(records: &[(Vec<u8>, Vec<u8>)]) -> Option<(usize, StoreError)> {
    let mut first: BTreeMap<&[u8], &[u8]> = BTreeMap::new();
    for (at, (key, value)) in records.iter().enumerate() {
        match first.get(key.as_slice()) {
            Some(earlier) if earlier != value => {
                let existing = earlier.to_vec();
                return Some((
                    at,
                    StoreError::RecordConflict {
                        key: key.clone(),
                        existing,
                    },
                ));
            }
            Some(_) => {}
            None => {
                first.insert(key, value);
            }
        }
    }
    None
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

/// What a node's answer to a write of records says.
fn judge_set(response: Response) -> Verdict<Vec<SetOnce>> {
    match response {
        Response::Set(Ok(set)) => Verdict::Durable(set),
        Response::Set(Err(error)) | Response::Failed(error) => judge_error(error),
        other => Verdict::Failed(format!("an answer out of turn: {other:?}")),
    }
}
