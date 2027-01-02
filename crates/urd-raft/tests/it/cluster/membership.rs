//! Nodes that join and leave while clients run: a node that joins is a learner of the
//! directory, then of each group, then a voter once caught up if among the first five; a
//! node that leaves is demoted, then removed, group by group, the directory last, then
//! forgotten. The checks of every run then say that the memberships are the directory's.

use std::collections::BTreeSet;
use std::time::Duration;

use urd_raft::{GroupStatus, SnapshotSending};

use super::{Faults, Scripted, Setup, World, checks, run_and_check};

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

/// A leaving node deletes its replica of a group that no longer holds it; its replica of
/// the directory then lists it in the group again, as it was before: it must not open a
/// replica of it anew, empty, whose vote a candidate with the group's old membership would
/// count. Seed 4413 of the sweep comes to that; should a change of the simulation take it
/// elsewhere, the assertion says so, and a seed whose sweep line says `relisted` should
/// take its place.
#[test]
fn a_node_never_opens_again_a_group_whose_replica_it_deleted() {
    let run = run_and_check(&super::sweep::setup(4413));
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
    world
        .shared
        .borrow_mut()
        .admin
        .push_back(super::front::Ask::RemoveGroup);
    world.settle(Duration::from_secs(3));
    for node in 1..=3 {
        let log = std::path::Path::new("/data/groups/0000000000000001/raft/log.redb");
        let left = world.sim.read_file(&super::host(node), log).unwrap();
        assert!(left.is_none(), "node {node} kept its replica");
    }
    let borrowed = world.shared.borrow();
    let report = borrowed.reports.get(&1).unwrap();
    assert!(report.map.as_ref().unwrap().removed.contains(&1));
    assert!(!report.groups.contains_key(&1));
    assert!(checks::is_clean(&borrowed.violations));
}
