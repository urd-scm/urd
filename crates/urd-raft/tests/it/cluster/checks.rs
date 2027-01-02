//! The checks of a run: some as it runs, on each node's reports, the others at its end.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use urd_raft::check::{Verdict, check};
use urd_raft::{ClusterMap, GroupStatus, LogId, Vote};

use super::{NodeReport, Run, Setup, SharedRef};

/// What the checks of a run remember between reports.
#[derive(Default)]
pub(crate) struct Memory {
    /// The last vote each replica made durable: (group, node) → vote.
    votes: BTreeMap<(u64, u64), Vote>,
    /// The last membership in which each leaving node was seen a voter: (group, node) →
    /// the entry that brought it.
    voter_until: BTreeMap<(u64, u64), LogId>,
    /// The first committed membership seen without each leaving node as a voter, after
    /// every one it was seen in: (group, node) → its entry.
    removed_at: BTreeMap<(u64, u64), LogId>,
    /// The fewest voters seen in a committed membership of each group, in its smallest
    /// configuration if joint: group → voters.
    pub(crate) fewest_voters: BTreeMap<u64, usize>,
    /// Each node's boot, counted, its last report number, and the groups it ran in this
    /// boot: node → them.
    running: BTreeMap<u64, (u64, u64, BTreeSet<u64>)>,
    /// The replicas deleted, with the boot and the report that found them gone:
    /// (group, node) → (boot, round).
    deleted: BTreeMap<(u64, u64), (u64, u64)>,
    /// The reports whose directory, as the node applied it, lists a group as holding the
    /// node after the node deleted its replica: the danger [`reopened`] looks for.
    pub(crate) relisted: u64,
    /// The last committed membership of each group that a report showed, and its voters,
    /// in every configuration if joint: group → them.
    committed: BTreeMap<u64, (LogId, BTreeSet<u64>)>,
    /// The replicas deleted while the last committed membership of their group seen counted
    /// their node a voter: group, and what was seen. A group removed deletes every replica
    /// as it is: the end's checks leave those out.
    pub(crate) deleted_voting: Vec<(u64, String)>,
}

/// Checks the report the node `node` just made: one leader per leader id, and no node
/// counts a voter removed by a membership it applied.
///
/// A leader is told apart by its term and its node: a term may see two leaders, whose
/// entries carry each its own node, and the greater one wins the votes of the smaller's.
/// One leader per leader id holds if no replica's vote ever goes back, across restarts and
/// power cuts: a replica that forgot a vote could grant a second one to the same leader
/// id, or to a smaller one it refused.
pub(crate) fn sample(shared: &SharedRef, node: u64) {
    let mut borrowed = shared.borrow_mut();
    let Some(report) = borrowed.reports.get(&node).cloned() else {
        return;
    };
    let leaving = borrowed.leaving.clone();
    let memory = &mut borrowed.memory;
    let mut found = reopened(memory, node, &report);
    // What this report shows committed counts from the next report on: the deletions it
    // shows are weighed against what the reports before showed. The leader of a group
    // reports what it commits within 5 ms, long before a report of its group to the
    // directory lets a node delete its replica.
    for (&group, status) in &report.groups {
        remember_committed(memory, group, status);
    }
    // A replica deleted is forgotten: the node left the group.
    memory
        .votes
        .retain(|&(group, at), _| at != node || report.groups.contains_key(&group));
    for (&group, status) in &report.groups {
        if let Some(why) = vote_went_back(memory, group, node, status) {
            found.push(why);
        }
        remember_voters(memory, group, status);
        for &gone in &leaving {
            remember_removal(memory, group, gone, status);
            if let Some(why) = counts_removed(memory, group, gone, node, status) {
                found.push(why);
            }
        }
    }
    borrowed.violations.extend(found);
}

/// The replicas `node` runs in `report` that it deleted before: a replica is deleted once
/// its node left the group, or the group was removed, and none may come back, empty, as if
/// new: a voter of the group's first membership, or of a stale candidate's, whose vote
/// would count without the log it had. A replica is known deleted once it is gone from a
/// report of the boot that ran it: a node opens its replicas at each boot, one by one.
fn reopened(memory: &mut Memory, node: u64, report: &NodeReport) -> Vec<String> {
    let (boot, last, ran) = memory.running.entry(node).or_default();
    if report.round <= *last || *boot == 0 {
        *boot += 1;
        ran.clear();
    }
    *last = report.round;
    let (boot, round) = (*boot, report.round);
    let groups: BTreeSet<u64> = report.groups.keys().copied().collect();
    let gone: Vec<u64> = ran.difference(&groups).copied().collect();
    *ran = groups;
    for gone in gone {
        memory.deleted.insert((gone, node), (boot, round));
        if let Some(why) = deleted_as_voter(memory, gone, node) {
            memory.deleted_voting.push((gone, why));
        }
    }
    if let Some(map) = &report.map {
        // Read after the deletion was found, in this boot or a later one.
        let fresh = |&(at, when): &(u64, u64)| at < boot || when < report.map_round;
        let holds = |group: u64| map.groups.get(&group).is_some_and(|r| r.holds(node));
        let relisted = memory
            .deleted
            .iter()
            .filter(|&(&(group, at), found)| at == node && fresh(found) && holds(group));
        memory.relisted += u64::try_from(relisted.count()).unwrap_or(u64::MAX);
    }
    memory.running[&node]
        .2
        .iter()
        .filter(|&&group| memory.deleted.contains_key(&(group, node)))
        .map(|group| format!("group {group}: node {node} runs a replica it deleted before"))
        .collect()
}

/// Remembers the committed membership of `group` in `status`, if it is the last one seen.
fn remember_committed(memory: &mut Memory, group: u64, status: &GroupStatus) {
    let Some(at) = status.committed_membership_log_id else {
        return;
    };
    if memory
        .committed
        .get(&group)
        .is_some_and(|(seen, _)| *seen >= at)
    {
        return;
    }
    let voters = status
        .committed_membership
        .get_joint_config()
        .iter()
        .flatten()
        .copied()
        .collect();
    memory.committed.insert(group, (at, voters));
}

/// Why `node` should not have deleted its replica of `group`, if the last committed
/// membership of the group that a report showed counts it a voter: a voter that deletes its
/// replica never votes nor holds the log again, and the group loses some of the failures it
/// could take, as if a disk were lost.
fn deleted_as_voter(memory: &Memory, group: u64, node: u64) -> Option<String> {
    let (at, voters) = memory.committed.get(&group)?;
    voters.contains(&node).then(|| {
        format!(
            "group {group}: node {node} deleted its replica while a voter of the committed \
             membership of {at}"
        )
    })
}

/// Why the vote of `node`'s replica of `group` went back since its last report, if it did.
///
/// A replica that made nothing durable since it started reports the vote of term 0, not
/// the one it read back: that says nothing.
fn vote_went_back(
    memory: &mut Memory,
    group: u64,
    node: u64,
    status: &GroupStatus,
) -> Option<String> {
    if status.vote.leader_id.term == 0 {
        return None;
    }
    let before = memory.votes.insert((group, node), status.vote)?;
    match status.vote.partial_cmp(&before) {
        Some(Ordering::Less) | None => Some(format!(
            "group {group}: the vote of node {node} went back from {before} to {}",
            status.vote
        )),
        _ => None,
    }
}

/// Remembers how few voters the committed membership of `group` in `status` has, in its
/// smallest configuration.
fn remember_voters(memory: &mut Memory, group: u64, status: &GroupStatus) {
    if status.committed_membership_log_id.is_none() {
        return;
    }
    let configs = status.committed_membership.get_joint_config();
    let Some(voters) = configs.iter().map(BTreeSet::len).min() else {
        return;
    };
    let fewest = memory.fewest_voters.entry(group).or_insert(voters);
    *fewest = (*fewest).min(voters);
}

/// Remembers where `gone`, a leaving node, was last seen a voter of `group`, and the first
/// committed membership after that without it.
fn remember_removal(memory: &mut Memory, group: u64, gone: u64, status: &GroupStatus) {
    let key = (group, gone);
    for (membership, log_id) in [
        (&status.membership, status.membership_log_id),
        (
            &status.committed_membership,
            status.committed_membership_log_id,
        ),
    ] {
        let Some(log_id) = log_id else { continue };
        if membership.voter_ids().any(|voter| voter == gone) {
            let until = memory.voter_until.entry(key).or_insert(log_id);
            *until = (*until).max(log_id);
            if memory.removed_at.get(&key).is_some_and(|at| *at < log_id) {
                memory.removed_at.remove(&key);
            }
        }
    }
    let Some(committed) = status.committed_membership_log_id else {
        return;
    };
    let was_voter = memory
        .voter_until
        .get(&key)
        .is_some_and(|until| *until < committed);
    let excluded = !status
        .committed_membership
        .voter_ids()
        .any(|voter| voter == gone);
    if was_voter && excluded {
        let at = memory.removed_at.entry(key).or_insert(committed);
        *at = (*at).min(committed);
    }
}

/// Whether `node` counts `gone` as a voter of `group` though it applied the membership that
/// removed it: its membership is older than an entry it applied.
fn counts_removed(
    memory: &Memory,
    group: u64,
    gone: u64,
    node: u64,
    status: &GroupStatus,
) -> Option<String> {
    let removed = *memory.removed_at.get(&(group, gone))?;
    let applied = status.applied?;
    let counts = status.voters().contains(&gone);
    let older = status.membership_log_id.is_none_or(|id| id < removed);
    (applied >= removed && counts && older).then(|| {
        format!(
            "group {group}: node {node} applied {applied} and counts node {gone} as a voter, \
             removed at {removed}"
        )
    })
}

/// Whether no check found anything wrong as the run went.
pub(crate) fn is_clean(violations: &[String]) -> bool {
    violations.is_empty()
}

/// What the end of a run shows wrong.
pub(crate) fn problems(setup: &Setup, run: &Run) -> Vec<String> {
    let mut problems = run.violations.clone();
    match check(&run.history) {
        Verdict::Linearizable => {}
        Verdict::NotLinearizable { key, calls } => problems.push(format!(
            "the history of key {key} is not linearizable: {calls:#?}"
        )),
        Verdict::TooHard { key } => {
            problems.push(format!("the history of key {key} is too hard to check"));
        }
    }
    problems.extend(disagreements(run));
    problems.extend(stragglers(run));
    problems.extend(memberships(setup, run));
    problems.extend(deleted_voters(run));
    problems
}

/// The replicas deleted while a voter, as [`Memory::deleted_voting`] found them, of groups
/// that were not removed.
fn deleted_voters(run: &Run) -> Vec<String> {
    let removed = leader_status(&run.end, 0)
        .and_then(|directory| run.end.get(&directory.node)?.map.clone())
        .map_or_else(BTreeSet::new, |map| map.removed);
    run.deleted_voting
        .iter()
        .filter(|(group, _)| !removed.contains(group))
        .map(|(_, why)| why.clone())
        .collect()
}

/// Once quiet, each group's leader has replicated its whole log to every node of its
/// membership: no node is left behind, as by a replication that waits on a reply lost with
/// its node. And no leader believes a node holds more of the log than the node says it
/// does: a leader that counts entries a voter does not hold may count a quorum that is not.
fn stragglers(run: &Run) -> Vec<String> {
    let mut problems = Vec::new();
    let groups: BTreeSet<u64> = run
        .end
        .values()
        .flat_map(|report| report.groups.keys().copied())
        .collect();
    for group in groups {
        let Some(leader) = leader_status(&run.end, group) else {
            continue;
        };
        for (&node, _) in leader.membership.nodes() {
            let matched = leader.matched.get(&node).copied().flatten();
            let index = matched.map(|log_id| log_id.index);
            let held = run
                .end
                .get(&node)
                .and_then(|report| report.groups.get(&group))
                .map(|status| status.last_log_index);
            if let Some(held) = held
                && index > held
            {
                problems.push(format!(
                    "group {group}: its leader {} believes node {node} holds the log up to \
                     {index:?}, the node holds it up to {held:?}",
                    leader.node
                ));
            }
            if index < leader.last_log_index {
                problems.push(format!(
                    "group {group}: node {node} holds the log up to {index:?} once quiet, \
                     its leader {} up to {:?}",
                    leader.node, leader.last_log_index
                ));
            }
        }
    }
    problems
}

/// The replicas of each group that its membership holds, once quiet, must hold the same: the
/// same revision and the same hash. Their last applied entries may differ by entries that
/// change no key (a membership, a new leader's first entry), which one may have applied as
/// the audit read it, and not yet the other.
fn disagreements(run: &Run) -> Vec<String> {
    // Each replica of each group: its node, and what it holds (applied, revision, hash).
    type Held = (u64, (u64, u64, [u8; 32]));
    let mut problems = Vec::new();
    let mut by_group: BTreeMap<u64, Vec<Held>> = BTreeMap::new();
    for (&node, replicas) in &run.audits {
        for &(group, applied, revision, hash) in replicas {
            by_group
                .entry(group)
                .or_default()
                .push((node, (applied, revision, hash)));
        }
    }
    for (group, replicas) in by_group {
        let Some(members) = members_of(&run.end, group) else {
            problems.push(format!("group {group} has no leader once quiet"));
            continue;
        };
        let held: Vec<_> = replicas
            .iter()
            .filter(|(node, _)| members.contains(node))
            .collect();
        let state = |held: &&(u64, (u64, u64, [u8; 32]))| (held.1.1, held.1.2);
        if held
            .windows(2)
            .any(|pair| state(&pair[0]) != state(&pair[1]))
        {
            problems.push(format!(
                "the replicas of group {group} disagree once quiet: {held:?}"
            ));
        }
    }
    problems
}

/// The leader's status of `group`, once quiet.
fn leader_status(end: &BTreeMap<u64, NodeReport>, group: u64) -> Option<&GroupStatus> {
    end.values()
        .filter_map(|report| report.groups.get(&group))
        .filter(|status| status.leading)
        .max_by_key(|status| status.term)
}

/// The nodes `group`'s membership holds, as its leader says.
fn members_of(end: &BTreeMap<u64, NodeReport>, group: u64) -> Option<BTreeSet<u64>> {
    let status = leader_status(end, group)?;
    Some(status.membership.nodes().map(|(&id, _)| id).collect())
}

/// Once quiet, every group's membership is the directory's target, and the directory
/// records it.
fn memberships(setup: &Setup, run: &Run) -> Vec<String> {
    let mut problems = Vec::new();
    let Some(directory) = leader_status(&run.end, 0) else {
        return vec!["the directory has no leader once quiet".to_owned()];
    };
    let Some(map) = run
        .end
        .get(&directory.node)
        .and_then(|report| report.map.clone())
    else {
        return vec!["the directory's leader could not read it".to_owned()];
    };
    if let Some(gone) = map.members.iter().find(|(_, member)| member.leaving) {
        problems.push(format!("node {} is still leaving once quiet", gone.0));
    }
    if map.groups.is_empty() {
        problems.push("the repository's group was never made".to_owned());
    }
    let mut groups = vec![(0, directory.clone())];
    for &id in map.groups.keys() {
        match leader_status(&run.end, id) {
            Some(status) => groups.push((id, status.clone())),
            None => problems.push(format!("group {id} has no leader once quiet")),
        }
    }
    for (id, status) in groups {
        problems.extend(membership_of(setup, &map, id, &status));
    }
    problems
}

fn membership_of(_setup: &Setup, map: &ClusterMap, id: u64, status: &GroupStatus) -> Vec<String> {
    let mut problems = Vec::new();
    let voters = status.voters();
    let learners: BTreeSet<u64> = status
        .membership
        .nodes()
        .map(|(&node, _)| node)
        .filter(|node| !voters.contains(node))
        .collect();
    if status.joint() {
        problems.push(format!("group {id} is left joint: {:?}", status.membership));
    }
    if voters != map.voters() || learners != map.learners() {
        problems.push(format!(
            "group {id} has voters {voters:?} and learners {learners:?}, the directory wants \
             {:?} and {:?}",
            map.voters(),
            map.learners()
        ));
    }
    if let Some(record) = map.groups.get(&id)
        && (record.voters != voters || record.learners != learners)
    {
        problems.push(format!(
            "the directory records group {id} as {:?} and {:?}, it is {voters:?} and \
             {learners:?}",
            record.voters, record.learners
        ));
    }
    problems
}
