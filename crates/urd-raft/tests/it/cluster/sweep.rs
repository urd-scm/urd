//! A sweep of seeds, for the workflow that runs it in release builds: each seed three or
//! five founders, two nodes that may join, every fault. Run by hand with
//! `URD_CLUSTER_SEEDS` seeds from `URD_CLUSTER_FIRST_SEED`.

use super::{Setup, checks, run, seeds};

/// The setup of the sweep's seed `seed`.
pub(crate) fn setup(seed: u64) -> Setup {
    let five = seed % 3 == 2;
    Setup {
        founders: if five { 5 } else { 3 },
        spares: 2,
        domains: if five {
            vec!["a", "a", "b", "b", "c", "d", "c"]
        } else {
            vec!["a", "b", "c", "a", "d"]
        },
        ..Setup::new(seed)
    }
}

/// Runs the seeds of the sweep that fall in `lane` of four: the four lanes run side by
/// side, one per core.
fn sweep_lane(lane: u64) {
    let mut failed = Vec::new();
    for seed in seeds(20).filter(|seed| seed % 4 == lane) {
        let setup = setup(seed);
        let run = run(&setup);
        let problems = checks::problems(&setup, &run);
        if problems.is_empty() {
            eprintln!(
                "seed {seed}: ok, {} calls, {} relisted",
                run.history.len(),
                run.relisted
            );
        } else {
            eprintln!(
                "seed {seed} FAILED (run it alone: URD_CLUSTER_FIRST_SEED={seed} \
                 URD_CLUSTER_SEEDS=1 cargo test --release -p urd-raft --test it -- \
                 --include-ignored cluster::sweep::): {}\nat the end:\n{}",
                problems.join("\n"),
                super::summary(&run)
            );
            failed.push(seed);
        }
    }
    assert!(failed.is_empty(), "the seeds that failed: {failed:?}");
}

#[test]
#[ignore = "a sweep of many seeds: run by the workflow, in release"]
fn the_first_lane_of_the_sweep() {
    sweep_lane(0);
}

#[test]
#[ignore = "a sweep of many seeds: run by the workflow, in release"]
fn the_second_lane_of_the_sweep() {
    sweep_lane(1);
}

#[test]
#[ignore = "a sweep of many seeds: run by the workflow, in release"]
fn the_third_lane_of_the_sweep() {
    sweep_lane(2);
}

#[test]
#[ignore = "a sweep of many seeds: run by the workflow, in release"]
fn the_fourth_lane_of_the_sweep() {
    sweep_lane(3);
}
