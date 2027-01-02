//! Nodes that join and leave while clients run: a node that joins is a learner of the
//! directory, then of each group, then a voter once caught up if among the first five; a
//! node that leaves is demoted, then removed, group by group, the directory last, then
//! forgotten. The checks of every run then say that the memberships are the directory's.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use urd_raft::{GroupStatus, SnapshotSending};

use super::front::Ask;
use super::{Faults, Scripted, Setup, Shared, World, checks, run_and_check};

fn quiet(seed: u64) -> Setup {
    Setup {
        faults: Faults::none(),
        clients: 2,
        calls: 40,
        ..Setup::new(seed)
    }
}

#[test]
fn a_node_that_joins_becomes_a_voter_of_every_group() {
    let run = run_and_check(&Setup {
        spares: 1,
        domains: vec!["a", "b", "c", "d"],
        script: vec![(100, Scripted::Join(4))],
        ..quiet(1)
    });
    let directory = run
        .end
        .values()
        .find_map(|report| report.groups.get(&0).filter(|s| s.leading));
    assert_eq!(directory.unwrap().voters().len(), 4);
}

#[test]
fn a_sixth_meta_node_is_a_learner_of_every_group() {
    run_and_check(&Setup {
        founders: 5,
        spares: 1,
        domains: vec!["a", "b", "c", "d", "e", "a"],
        script: vec![(100, Scripted::Join(6))],
        ..quiet(2)
    });
}

#[test]
fn a_node_in_a_new_failure_domain_takes_the_vote_of_a_second_node_of_one() {
    // Five voters in three domains; the sixth, in a fourth domain, ranks before the
    // second nodes of the others: one of them becomes a learner.
    run_and_check(&Setup {
        founders: 5,
        spares: 1,
        domains: vec!["a", "a", "b", "b", "c", "d"],
        script: vec![(100, Scripted::Join(6))],
        ..quiet(3)
    });
}

#[test]
fn a_node_that_leaves_is_removed_everywhere_then_forgotten() {
    run_and_check(&Setup {
        founders: 4,
        domains: vec!["a", "b", "c", "d"],
        script: vec![(100, Scripted::Leave(4)), (3_000, Scripted::Restart(2))],
        ..quiet(4)
    });
}

/// A machine replaced: a node joins and another leaves at once, the new one on a disk whose
/// syncs are slow and far behind a log purged, so that it catches up late. Every group
/// keeps three voters all along: the leaving one votes until the new one is caught up.
#[test]
fn a_node_replaced_keeps_its_vote_until_its_replacement_catches_up() {
    for seed in 0..3 {
        let run = run_and_check(&Setup {
            spares: 1,
            domains: vec!["a", "b", "c", "d"],
            snapshot_every: 10,
            keep_logs: 0,
            ballast: 24 << 10,
            sending: SnapshotSending {
                chunk: 1024,
                window: 1,
                ..Setup::new(seed).sending
            },
            script: vec![
                (100, Scripted::SlowSyncs(4)),
                (100, Scripted::Join(4)),
                (100, Scripted::Leave(3)),
            ],
            ..quiet(20 + seed)
        });
        assert!(run.fewest_voters.len() >= 2, "{:?}", run.fewest_voters);
        for (group, fewest) in &run.fewest_voters {
            assert!(
                *fewest >= 3,
                "seed {}: group {group} had {fewest} voters in a membership committed while \
                 the new node caught up",
                20 + seed
            );
        }
        let voters = run.end.values().find_map(|report| {
            report
                .groups
                .get(&1)
                .filter(|status| status.leading)
                .map(GroupStatus::voters)
        });
        assert_eq!(
            voters,
            Some(BTreeSet::from([1, 2, 4])),
            "seed {}",
            20 + seed
        );
    }
}

/// A leaving node deletes its replica of a group it is out of, and its power is cut at
/// once: its replica of the directory comes back without the last entries it applied (a
/// replica's store commits what it applies without a sync), from before the report that
/// took the node out of the group, and lists it in the group again. It must not open a
/// replica of it anew, empty, whose vote a candidate with the group's old membership would
/// count.
#[test]
fn a_node_never_opens_again_a_group_whose_replica_it_deleted() {
    let setup = Setup {
        spares: 1,
        domains: vec!["a", "b", "c", "d"],
        clients: 0,
        ..quiet(7)
    };
    let mut world = World::start(&setup);
    join(&mut world, &setup, 4);
    run_until(&mut world, "group 1 recorded with node 4", |shared| {
        let map = shared
            .reports
            .get(&1)
            .and_then(|report| report.map.as_ref());
        map.is_some_and(|map| map.groups.get(&1).is_some_and(|record| record.holds(4)))
    });
    leave(&world, 4);
    // Once its log is gone: the group is marked left, durably, before.
    let log = Path::new("/data/groups/0000000000000001/raft/log.redb");
    let deadline = world.sim.elapsed() + Duration::from_secs(60);
    while world.sim.read_file(&super::host(4), log).unwrap().is_some() {
        assert!(world.sim.elapsed() < deadline, "node 4 kept its replica");
        world.sim.step().unwrap();
    }
    world.shared.borrow_mut().reports.remove(&4);
    world.sim.crash(&super::host(4)).unwrap();
    world.settle(Duration::from_millis(150));
    world.sim.restart(&super::host(4)).unwrap();
    world.drain_admin();
    world.settle(Duration::from_secs(10));
    let run = world.finish();
    let problems = checks::problems(&setup, &run);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    assert!(
        run.relisted > 0,
        "the directory never listed the group again"
    );
}

#[test]
fn changes_resume_after_the_leaders_lose_their_power_mid_change() {
    for seed in 0..3 {
        run_and_check(&Setup {
            spares: 2,
            domains: vec!["a", "b", "c", "a", "b"],
            script: vec![
                (100, Scripted::Join(4)),
                (150, Scripted::PowerCutLeader(1)),
                (170, Scripted::PowerCutLeader(0)),
                (1_200, Scripted::Revive(1)),
                (1_200, Scripted::Revive(2)),
                (1_200, Scripted::Revive(3)),
                (1_500, Scripted::Join(5)),
                (1_600, Scripted::Leave(1)),
                (1_650, Scripted::PowerCutLeader(1)),
                (2_500, Scripted::Revive(2)),
                (2_500, Scripted::Revive(3)),
                (2_500, Scripted::Revive(4)),
            ],
            ..quiet(10 + seed)
        });
    }
}

/// A group removed through the directory: every node deletes its replica.
#[test]
fn a_group_removed_in_the_directory_is_deleted_on_every_node() {
    let setup = quiet(5);
    let mut world = World::start(&setup);
    world.run_clients();
    world.settle(Duration::from_secs(2));
    world.shared.borrow_mut().admin.push_back(Ask::RemoveGroup);
    world.settle(Duration::from_secs(3));
    for node in 1..=3 {
        let log = Path::new("/data/groups/0000000000000001/raft/log.redb");
        let left = world.sim.read_file(&super::host(node), log).unwrap();
        assert!(left.is_none(), "node {node} kept its replica");
    }
    let borrowed = world.shared.borrow();
    let report = borrowed.reports.get(&1).unwrap();
    assert!(report.map.as_ref().unwrap().removed.contains(&1));
    assert!(!report.groups.contains_key(&1));
    assert!(checks::is_clean(&borrowed.violations));
}

/// A node marked leaving just after its promotion in a group, before the group's leader
/// reported it to the directory: the group's record does not hold it yet, and it is a
/// voter of the committed membership. It keeps its replica until the leader took it out of
/// the voters and said so in the record; then it deletes it, and the directory forgets it.
///
/// The founders apply the directory every 2 s, so that the leader's report comes long after
/// the promotion; the node that leaves, every 50 ms, so that it sees itself leaving before.
#[test]
fn a_node_marked_leaving_before_its_promotion_is_reported_keeps_its_replica() {
    let setup = Setup {
        spares: 1,
        domains: vec!["a", "b", "c", "d"],
        clients: 0,
        ticks: BTreeMap::from([(1, 2_000), (2, 2_000), (3, 2_000)]),
        ..quiet(6)
    };
    let mut world = World::start(&setup);
    join(&mut world, &setup, 4);
    run_until(&mut world, "node 4 promoted in group 1", |shared| {
        committed_voters(shared, 1).contains(&4)
    });
    leave(&world, 4);
    run_until(&mut world, "node 4 sees itself leaving", |shared| {
        let map = shared
            .reports
            .get(&4)
            .and_then(|report| report.map.as_ref());
        map.is_some_and(|map| map.members.get(&4).is_some_and(|member| member.leaving))
    });
    let borrowed = world.shared.borrow();
    let map = borrowed.reports[&4].map.clone().unwrap();
    assert!(
        !map.groups[&1].holds(4),
        "the record of group 1 holds node 4 already: {:?}",
        map.groups[&1]
    );
    assert!(committed_voters(&borrowed, 1).contains(&4));
    drop(borrowed);
    world.drain_admin();
    world.settle(Duration::from_secs(20));
    let log = Path::new("/data/groups/0000000000000001/raft/log.redb");
    let kept = world.sim.read_file(&super::host(4), log).unwrap();
    assert!(
        kept.is_none(),
        "node 4 kept its replica once out of group 1"
    );
    let run = world.finish();
    let problems = checks::problems(&setup, &run);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    let directory = run.end[&1].map.as_ref().unwrap();
    assert!(directory.forgotten.contains(&4));
}

/// The voters of the last committed membership of `group` that a report shows, in every
/// configuration if joint.
fn committed_voters(shared: &Shared, group: u64) -> BTreeSet<u64> {
    let status = shared
        .reports
        .values()
        .filter_map(|report| report.groups.get(&group))
        .max_by_key(|status| status.committed_membership_log_id);
    status.map_or_else(BTreeSet::new, |status| {
        status.committed_membership.voter_ids().collect()
    })
}

/// Starts the node `node` and asks the admin to add it.
fn join(world: &mut World, setup: &Setup, node: u64) {
    let domain = super::member(setup, node).domain;
    let mut borrowed = world.shared.borrow_mut();
    borrowed.started.insert(node);
    borrowed.admin.push_back(Ask::Join { node, domain });
    drop(borrowed);
    world.sim.restart(&super::host(node)).unwrap();
}

/// Asks the admin to mark the node `node` as leaving.
fn leave(world: &World, node: u64) {
    let mut borrowed = world.shared.borrow_mut();
    borrowed.leaving.insert(node);
    borrowed.admin.push_back(Ask::Leave(node));
}

/// Runs `world` until `done` holds, for at most a minute.
fn run_until(world: &mut World, what: &str, done: impl Fn(&Shared) -> bool) {
    let deadline = world.sim.elapsed() + Duration::from_secs(60);
    while !done(&world.shared.borrow()) {
        assert!(world.sim.elapsed() < deadline, "never: {what}");
        world.sim.step().unwrap();
    }
}
