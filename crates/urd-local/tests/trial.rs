//! The trial of a repository under a seeded nemesis: see the harness for what it does and
//! checks. And the deliberate bugs it must catch.
//!
//! `URD_LOCAL_SEEDS` sets how many seeds each test tries (by default [`DEFAULT_SEEDS`]),
//! and `URD_LOCAL_DIR_SYNC` what a sync of a directory makes durable (`journal`, the
//! default, or `own`).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod harness;

use harness::{Setup, Stats, first_violation, first_violation_in, trial, trial_in};
use urd_local::Bug;

/// The seeds each test tries by default: enough to catch every deliberate bug, few enough
/// to keep the tests of the crate under about a minute.
const DEFAULT_SEEDS: u64 = 8;

fn seeds() -> u64 {
    std::env::var("URD_LOCAL_SEEDS")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(DEFAULT_SEEDS)
}

#[test]
fn the_repository_keeps_its_promises_under_the_nemesis() {
    let mut total = Stats::default();
    for seed in 0..seeds() {
        let outcome = trial(seed);
        assert!(
            outcome.violations.is_empty(),
            "seed {seed}: {:#?}",
            outcome.violations
        );
        let stats = &outcome.stats;
        // Over 200 seeds, in both modes of a directory's sync (a debug build), the least a
        // seed did: 96 objects, 46 records, 6 conflicts, 12 checks, 1 opening for reading,
        // 10 shared holds taken beside another.
        assert!(
            stats.objects > 30
                && stats.region_objects > 3
                && stats.bubble_objects > 3
                && stats.records > 15
                && stats.conflicts > 2
                && stats.checks > 3
                && stats.reading_opens > 0
                && stats.readers_at_once > 0
                && stats.power_cuts > 3,
            "seed {seed}: the trial did too little: {stats:?}"
        );
        total += stats;
    }
    println!("{} seeds: {total:?}", seeds());
    // About one seed in four has readers after a close known to be clean: 51 and 49 of 200
    // in the two modes, and 2 and 1 of the first 8.
    assert!(
        total.quiet_sessions > 0,
        "no readers after a clean close: {total:?}"
    );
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
fn the_trial_catches_a_record_answered_before_it_is_durable() {
    caught(Bug::RecordBeforeDurable);
}

#[test]
fn the_trial_catches_an_object_answered_before_its_segment_is_synced() {
    caught(Bug::ObjectBeforeSync);
}

#[test]
fn the_trial_catches_an_opening_for_reading_that_skips_the_repair_of_a_crash() {
    caught(Bug::ReadingWithoutRepair);
}

#[test]
fn a_repository_that_defers_keeps_its_promises_under_the_nemesis() {
    let mut total = Stats::default();
    for seed in 0..seeds() {
        let outcome = trial_in(Setup::Deferred, seed, None);
        assert!(
            outcome.violations.is_empty(),
            "seed {seed}: {:#?}",
            outcome.violations
        );
        let stats = &outcome.stats;
        assert!(
            stats.objects > 30
                && stats.region_objects > 3
                && stats.bubble_objects > 3
                && stats.records > 15
                && stats.checks > 3
                && stats.power_cuts > 3,
            "seed {seed}: the trial did too little: {stats:?}"
        );
        total += stats;
    }
    println!("{} seeds, deferred: {total:?}", seeds());
    // Over the default seeds: 40 barriers and 2,079 links checked. A seed may make no
    // barrier that answers, when power cuts come close together (seed 13 of 200, with
    // directories synced each on its own): the floors are over the run.
    assert!(
        total.barriers as u64 > 2 * seeds() && total.links as u64 > 10 * seeds(),
        "the trial did too little: {total:?}"
    );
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
fn the_trial_catches_metadata_made_durable_before_the_objects_are_synced() {
    caught_deferred(Bug::MetaBeforeObjects);
}

#[test]
fn the_trial_catches_a_durable_commit_of_the_metadata_in_the_middle_of_a_session() {
    caught_deferred(Bug::DurableMidSession);
}

/// How many of the seeds catch each deliberate bug, and which; the repository itself first.
/// A measurement, run by hand: `URD_LOCAL_SEEDS=200 cargo test -p urd-local --test trial
/// -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement, run by hand"]
fn detection_rates() {
    let seeds = seeds();
    for (setup, bug) in [
        (Setup::Durable, None),
        (Setup::Durable, Some(Bug::RecordBeforeDurable)),
        (Setup::Durable, Some(Bug::ObjectBeforeSync)),
        (Setup::Durable, Some(Bug::ReadingWithoutRepair)),
        (Setup::Deferred, None),
        (Setup::Deferred, Some(Bug::MetaBeforeObjects)),
        (Setup::Deferred, Some(Bug::DurableMidSession)),
        (Setup::Deferred, Some(Bug::PutsPassBarrier)),
    ] {
        let mut total = Stats::default();
        let mut caught = Vec::new();
        let mut first = None;
        for seed in 0..seeds {
            let outcome = trial_in(setup, seed, bug);
            total += &outcome.stats;
            if let Some(why) = outcome.violations.into_iter().next() {
                first.get_or_insert((seed, why));
                caught.push(seed);
            }
        }
        println!(
            "{setup:?} {bug:?}: caught at {} of {seeds} seeds: {caught:?}\n  first: \
             {first:?}\n  {total:?}",
            caught.len()
        );
    }
}
