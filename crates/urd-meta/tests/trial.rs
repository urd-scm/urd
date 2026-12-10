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

use harness::{Setup, first_violation, first_violation_in, trial, trial_in, trial_of};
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

#[test]
fn the_store_that_defers_keeps_its_promises_under_the_nemesis() {
    for seed in 0..seeds() {
        let outcome = trial_in(Setup::Deferred, seed, None);
        if let Some(violation) = outcome.violation {
            panic!("seed {seed}: {violation}");
        }
        let stats = &outcome.stats;
        assert!(
            stats.committed > 100
                && stats.conflicts > 10
                && stats.reopens > 3
                && stats.barriers > 3,
            "seed {seed}: the trial did too little: {stats:?}"
        );
        println!("seed {seed}: {stats:?}");
    }
}

/// Fails unless the trial of the deferred setup catches the deliberate bug `bug` within the
/// seeds.
fn caught_deferred(bug: Bug) {
    let seeds = seeds();
    match first_violation_in(Setup::Deferred, seeds, Some(bug)) {
        Some((seed, why)) => println!("{bug:?}: caught at seed {seed}: {why}"),
        None => panic!("{bug:?}: not caught within {seeds} seeds"),
    }
}

#[test]
fn the_trial_catches_a_barrier_answered_before_its_commit_is_durable() {
    caught_deferred(Bug::BarrierBeforeDurable);
}

#[test]
fn the_trial_catches_a_transaction_held_back_that_the_reads_do_not_see() {
    caught_deferred(Bug::HeldBackRolledBack);
}

#[test]
fn the_trial_catches_a_close_that_drops_what_it_held_back() {
    caught_deferred(Bug::CloseDropsHeldBack);
}

/// How many of the seeds catch each deliberate bug, and which; the store itself first, in
/// each setup. A measurement, run by hand: `URD_META_SEEDS=100 cargo test -p urd-meta --test
/// trial -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement, run by hand"]
fn detection_rates() {
    let seeds = seeds();
    let bugs = [
        (Setup::Durable, None),
        (Setup::Durable, Some(Bug::AnswerBeforeDurable)),
        (Setup::Durable, Some(Bug::ConditionsOutsideCommit)),
        (Setup::Durable, Some(Bug::AnswerFailedGroup)),
        (Setup::Deferred, None),
        (Setup::Deferred, Some(Bug::BarrierBeforeDurable)),
        (Setup::Deferred, Some(Bug::HeldBackRolledBack)),
        (Setup::Deferred, Some(Bug::CloseDropsHeldBack)),
    ];
    for (setup, bug) in bugs {
        let caught: Vec<u64> = (0..seeds)
            .filter(|seed| match setup {
                Setup::Durable => trial_of(*seed, bug).violation.is_some(),
                Setup::Deferred => trial_in(setup, *seed, bug).violation.is_some(),
            })
            .collect();
        println!(
            "{setup:?} {bug:?}: caught at {} of {seeds} seeds: {caught:?}",
            caught.len()
        );
    }
}
