//! The trial of the disk store under a seeded nemesis: see the harness for what it does and
//! checks.
//!
//! `URD_META_SEEDS` sets how many seeds each test tries (by default [`DEFAULT_SEEDS`]).
//! `URD_META_DIR_SYNC=own` runs every trial on a disk whose directory syncs cover only their
//! own directory, as `Fs::sync_dir` promises, rather than one ordered journal (`journal`,
//! the default): see `urd_env::sim::DirSync`.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod harness;

use harness::{first_violation, trial, trial_of};
use urd_meta::Bug;

/// The seeds each test tries by default: enough to catch every deliberate bug, few enough
/// to keep the tests of the crate under about a minute.
const DEFAULT_SEEDS: u64 = 8;

fn seeds() -> u64 {
    std::env::var("URD_META_SEEDS")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(DEFAULT_SEEDS)
}

#[test]
fn the_store_keeps_its_promises_under_the_nemesis() {
    for seed in 0..seeds() {
        let outcome = trial(seed);
        if let Some(violation) = outcome.violation {
            panic!("seed {seed}: {violation}");
        }
        let stats = &outcome.stats;
        assert!(
            stats.committed > 100 && stats.conflicts > 10 && stats.reopens > 3,
            "seed {seed}: the trial did too little: {stats:?}"
        );
        println!("seed {seed}: {stats:?}");
    }
}

/// Fails unless the trial catches the deliberate bug `bug` within the seeds.
fn caught(bug: Bug) {
    let seeds = seeds();
    match first_violation(seeds, Some(bug)) {
        Some((seed, why)) => println!("{bug:?}: caught at seed {seed}: {why}"),
        None => panic!("{bug:?}: not caught within {seeds} seeds"),
    }
}

#[test]
fn the_trial_catches_answers_given_before_the_commit_is_durable() {
    caught(Bug::AnswerBeforeDurable);
}

#[test]
fn the_trial_catches_conditions_checked_outside_the_commit() {
    caught(Bug::ConditionsOutsideCommit);
}

#[test]
fn the_trial_catches_a_failed_group_answered_as_committed() {
    caught(Bug::AnswerFailedGroup);
}

/// How many of the seeds catch each deliberate bug, and which; the store itself first. A
/// measurement, run by hand: `URD_META_SEEDS=100 cargo test -p urd-meta --test trial --
/// --ignored --nocapture`.
#[test]
#[ignore = "a measurement, run by hand"]
fn detection_rates() {
    let seeds = seeds();
    let bugs = [
        None,
        Some(Bug::AnswerBeforeDurable),
        Some(Bug::ConditionsOutsideCommit),
        Some(Bug::AnswerFailedGroup),
    ];
    for bug in bugs {
        let caught: Vec<u64> = (0..seeds)
            .filter(|seed| trial_of(*seed, bug).violation.is_some())
            .collect();
        println!(
            "{bug:?}: caught at {} of {seeds} seeds: {caught:?}",
            caught.len()
        );
    }
}
