//! The trial: the store on a simulated machine, under a workload and a seeded nemesis,
//! keeps its invariants, and the trial catches each of four deliberate bugs.
//!
//! `URD_SEGSTORE_SEEDS` sets how many seeds each test tries (by default [`DEFAULT_SEEDS`]).
//! `URD_SEGSTORE_DIR_SYNC=own` runs every trial on a disk whose directory syncs cover only
//! their own directory, as `Fs::sync_dir` promises, rather than one ordered journal
//! (`journal`, the default): see `urd_env::sim::DirSync`.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

mod support;

use std::time::Duration;

use support::trial::{IndexStats, trial};
use urd_segstore::Bug;

/// The seeds each test tries by default: enough to catch every bug, few enough to keep
/// the tests of the crate under about a minute.
const DEFAULT_SEEDS: u64 = 16;

fn seeds() -> u64 {
    std::env::var("URD_SEGSTORE_SEEDS")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(DEFAULT_SEEDS)
}

#[test]
fn the_invariants_hold_over_a_seed_sweep() {
    let (mut acknowledged, mut opens, mut crashes, mut flips) = (0, 0, 0, 0);
    let mut index = IndexStats::default();
    for seed in 0..seeds() {
        let outcome = trial(seed, Bug::None).unwrap();
        assert!(
            outcome.violations.is_empty(),
            "seed {seed}: {:#?}",
            outcome.violations
        );
        assert!(
            outcome.acknowledged > 100,
            "seed {seed}: only {} objects acknowledged",
            outcome.acknowledged
        );
        assert!(outcome.opens > 2, "seed {seed}: {} openings", outcome.opens);
        acknowledged += outcome.acknowledged;
        opens += outcome.opens;
        crashes += outcome.crashes;
        flips += outcome.flips;
        index += outcome.index;
    }
    println!(
        "{} seeds: {acknowledged} objects acknowledged, {opens} openings, {crashes} crashes, \
         {flips} bytes flipped; the index: {index:?}",
        seeds()
    );
    // Over the run: openings from the mark and rebuilds, clean closes, the index lost.
    let seeds = usize::try_from(seeds()).unwrap();
    assert!(
        index.from_mark >= 2 * seeds
            && index.rebuilds >= seeds
            && index.clean_closes > 0
            && index.lost > 0,
        "the index did too little: {index:?}"
    );
}

/// The first seed whose trial breaks the invariants with `bug`, and how.
fn caught(bug: Bug) -> Option<(u64, String)> {
    (0..seeds()).find_map(|seed| {
        let outcome = trial(seed, bug).unwrap();
        outcome
            .violations
            .into_iter()
            .next()
            .map(|violation| (seed, violation))
    })
}

#[test]
fn a_put_answered_before_its_sync_is_caught() {
    let (seed, violation) = caught(Bug::AnswerBeforeSync).expect("not caught");
    println!("caught by seed {seed}: {violation}");
}

#[test]
fn a_new_segment_used_before_its_directory_is_synced_is_caught() {
    let (seed, violation) = caught(Bug::SkipDirectorySync).expect("not caught");
    println!("caught by seed {seed}: {violation}");
}

#[test]
fn an_object_indexed_before_its_first_copy_is_durable_is_caught() {
    let (seed, violation) = caught(Bug::IndexBeforeSync).expect("not caught");
    println!("caught by seed {seed}: {violation}");
}

#[test]
fn a_recovery_that_cuts_at_the_first_damage_is_caught() {
    let (seed, violation) = caught(Bug::CutAtFirstDamage).expect("not caught");
    println!("caught by seed {seed}: {violation}");
}

/// How often each bug is caught over the seeds. A measurement, not a check: run it with
/// `--ignored --nocapture`, and time it from outside, since the tests can't read the real
/// clock.
#[test]
#[ignore = "a measurement, not a check"]
fn detection_rates() {
    let mut simulated = Duration::ZERO;
    for bug in [
        Bug::None,
        Bug::AnswerBeforeSync,
        Bug::SkipDirectorySync,
        Bug::IndexBeforeSync,
        Bug::CutAtFirstDamage,
    ] {
        let mut caught = Vec::new();
        let mut acknowledged = 0;
        let mut first = None;
        for seed in 0..seeds() {
            let outcome = trial(seed, bug).unwrap();
            simulated += outcome.simulated;
            acknowledged += outcome.acknowledged;
            if let Some(violation) = outcome.violations.into_iter().next() {
                first.get_or_insert((seed, violation));
                caught.push(seed);
            }
        }
        println!(
            "{bug:?}: caught by {} of {} seeds {caught:?}; {acknowledged} acknowledged; \
             first: {first:?}",
            caught.len(),
            seeds()
        );
    }
    println!("simulated {simulated:?} in all");
}
