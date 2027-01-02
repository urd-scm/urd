//! The deliberate bugs, each caught by the checks of the simulation: a follower that reads
//! its own state for a linearizable read, a node that counts a removed voter, a snapshot
//! installed before it is whole.

use std::time::Duration;

use urd_raft::Bug;
use urd_raft::check::{Verdict, check};

use super::{Faults, Scripted, Setup, checks, run};

/// A follower that answers a linearizable read from its own state misses writes the
/// leader answered and it has not applied yet: the checker says the history is not
/// linearizable.
#[test]
fn a_follower_that_reads_its_own_state_is_caught_by_the_checker() {
    let caught = (0..10).find(|&seed| {
        let run = run(&Setup {
            bug: Bug::FollowerReadsOwnState,
            faults: Faults {
                partitions: true,
                lossy_links: true,
                ..Faults::none()
            },
            calls: 40,
            ..Setup::new(seed)
        });
        matches!(check(&run.history), Verdict::NotLinearizable { .. })
    });
    assert!(
        caught.is_some(),
        "no seed caught a follower reading its own state"
    );
}

/// A node whose record of what it applied ignores membership changes goes back, once
/// restarted, to a membership that still counts the voter removed since.
#[test]
fn a_node_that_counts_a_removed_voter_is_caught() {
    // With no change of the registry, the last change the node applied before its restart
    // is the membership's.
    let run = run(&Setup {
        founders: 4,
        domains: vec!["a", "b", "c", "d"],
        bug: Bug::CountsRemovedVoter,
        faults: Faults::none(),
        clients: 2,
        calls: 40,
        script: vec![(100, Scripted::Leave(4)), (3_000, Scripted::Restart(2))],
        registry: 0,
        ..Setup::new(4)
    });
    let counted = run
        .violations
        .iter()
        .any(|why| why.contains("counts node 4 as a voter"));
    assert!(
        counted,
        "the removed voter was not caught: {:?}",
        run.violations
    );
}

/// A node that trusts all a power cut left of a snapshot it was receiving, and installs it
/// once it has as many bytes as announced without checking its hash, installs a torn one:
/// its replica then disagrees with the others.
#[test]
fn a_snapshot_installed_before_it_is_whole_is_caught() {
    let caught = (0..12).find(|&seed| {
        let setup = super::sending::far_behind(seed, Bug::InstallBeforeWhole);
        let run = run(&setup);
        let problems = checks::problems(&setup, &run);
        eprintln!("seed {seed}: {problems:?}");
        !problems.is_empty()
    });
    assert!(
        caught.is_some(),
        "no seed caught a snapshot installed before it was whole"
    );
    let _ = Duration::ZERO;
}
