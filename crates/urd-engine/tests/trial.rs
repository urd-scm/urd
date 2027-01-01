//! The trial of the engine over a repository of `urd-local`, under a seeded nemesis: see
//! the harness for what it does and checks. And the deliberate bugs it must catch.
//!
//! `URD_ENGINE_SEEDS` sets how many seeds each test tries (by default [`DEFAULT_SEEDS`]),
//! and `URD_ENGINE_DIR_SYNC` what a sync of a directory makes durable (`journal`, the
//! default, or `own`).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod common;
mod harness;

use harness::{Setup, Stats, trial, trial_in, trial_of};
use urd_engine::Bug;

/// The seeds each test tries by default: enough to catch every deliberate bug, few enough
/// to keep the tests of the crate short.
const DEFAULT_SEEDS: u64 = 8;

fn seeds() -> u64 {
    std::env::var("URD_ENGINE_SEEDS")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(DEFAULT_SEEDS)
}

#[test]
fn the_engine_keeps_its_rules_under_the_nemesis() {
    let seeds = seeds();
    let mut total = Stats::default();
    for seed in 0..seeds {
        let outcome = trial(seed);
        assert!(
            outcome.violations.is_empty(),
            "seed {seed}: {:#?}",
            outcome.violations
        );
        let stats = &outcome.stats;
        eprintln!("seed {seed}: {stats:?}");
        // Each seed must do something; how much varies from seed to seed (some make no
        // changeset that is refused), so the floors of how much are over the run.
        assert!(
            stats.created >= 1
                && stats.checks >= 1
                && stats.questions >= 1
                && stats.power_cuts >= 1,
            "seed {seed}: the trial did nothing: {stats:?}"
        );
        total += stats;
    }
    println!("{seeds} seeds: {total:?}");
    let per_seed = |count: usize, floor: u64| count as u64 >= floor * seeds;
    // A creation broken on purpose is drawn once in twenty, and refused only if nothing
    // fails first: 3 of the default 8 seeds, 60 of 32, measured; one in four seeds at least.
    assert!(
        per_seed(total.created, 10)
            && per_seed(total.lost_races, 3)
            && 4 * total.refused as u64 >= seeds
            && per_seed(total.reads, 15)
            && per_seed(total.infos, 3)
            && per_seed(total.checks, 5)
            && per_seed(total.questions, 5)
            && per_seed(total.pages, 10)
            && per_seed(total.power_cuts, 5),
        "{seeds} seeds did too little: {total:?}"
    );
    // Refs, tags and the map: each kind of answer, refusals included, over the run.
    assert!(
        per_seed(total.ref_moves, 3)
            && per_seed(total.puts, 3)
            && per_seed(total.entries, 3)
            && per_seed(total.tags, 1)
            && total.untagged > 0
            && total.ref_races > 0
            && total.ref_refusals > 0
            && total.tag_refusals > 0
            && total.entry_refusals > 0,
        "{seeds} seeds did too little with refs, tags and the map: {total:?}"
    );
}

#[test]
fn the_engine_keeps_its_rules_over_a_repository_that_defers_durability() {
    let seeds = seeds();
    let mut total = Stats::default();
    for seed in 0..seeds {
        let outcome = trial_in(Setup::Deferred, seed, None);
        assert!(
            outcome.violations.is_empty(),
            "seed {seed}: {:#?}",
            outcome.violations
        );
        let stats = &outcome.stats;
        eprintln!("seed {seed}: {stats:?}");
        assert!(
            stats.created >= 1 && stats.checks >= 1 && stats.power_cuts >= 1,
            "seed {seed}: the trial did nothing: {stats:?}"
        );
        total += stats;
    }
    println!("{seeds} seeds, deferred: {total:?}");
    let per_seed = |count: usize, floor: u64| count as u64 >= floor * seeds;
    // Over the default seeds, measured: 260 creations, 43 barriers, 22 checks, 35
    // questions, 124 power cuts, 56 creations lost to a crash, as held back. A check, with
    // its questions, comes at each opening, and most openings follow a call the disk
    // failed: stores that sync less as they open meet fewer faults, and open less often.
    assert!(
        per_seed(total.created, 10)
            && per_seed(total.barriers, 3)
            && per_seed(total.checks, 2)
            && per_seed(total.questions, 4)
            && per_seed(total.power_cuts, 5)
            && total.lost_whole + total.lost_absent > 0
            && per_seed(total.ref_moves, 3)
            && per_seed(total.entries, 3)
            && per_seed(total.tags, 1)
            && total.untagged > 0,
        "{seeds} seeds did too little: {total:?}"
    );
}

/// Runs the trial of each seed with the deliberate bug `bug`, says which seeds catch it and
/// why the first does, and fails unless one does.
fn caught(bug: Bug) {
    let seeds = seeds();
    let mut caught = Vec::new();
    let mut first = None;
    for seed in 0..seeds {
        if let Some(why) = trial_of(seed, Some(bug)).violations.into_iter().next() {
            first.get_or_insert(why);
            caught.push(seed);
        }
    }
    println!(
        "{bug:?}: caught at {} of {seeds} seeds, {caught:?}: first {first:?}",
        caught.len()
    );
    assert!(
        !caught.is_empty(),
        "{bug:?}: not caught within {seeds} seeds"
    );
}

/// Caught at each of the 8 default seeds, in both modes of directory syncs: another client
/// reads the head before its tree is there.
#[test]
fn the_trial_catches_a_head_moved_before_its_tree() {
    caught(Bug::HeadBeforeTree);
}

/// Caught at 5 of the 8 default seeds, in both modes of directory syncs: two clients move one
/// head from the same version, and its log breaks.
#[test]
fn the_trial_catches_a_head_moved_without_its_condition() {
    caught(Bug::HeadWithoutCondition);
}

/// Caught at 7 of the 8 default seeds with `journal` directory syncs, at 5 with `own`: a
/// power cut between the move and the index leaves a head without its index entry.
#[test]
fn the_trial_catches_index_entries_written_after_the_head() {
    caught(Bug::IndexAfterHead);
}

/// Caught at each of the 8 default seeds, in both modes of directory syncs: the last entry of
/// a log is not of the version of its head, or a power cut leaves a head that its log does
/// not reach.
#[test]
fn the_trial_catches_a_log_entry_apart_from_its_move() {
    caught(Bug::LogApart);
}

/// Caught at 5 of the 8 default seeds, in both modes of directory syncs: a power cut between
/// an info and its content leaves an info that names a content not stored.
#[test]
fn the_trial_catches_an_info_written_before_its_content() {
    caught(Bug::InfoBeforeObject);
}

/// Caught at 4 of the 8 default seeds with `journal` directory syncs, at 6 with `own`: two
/// moves of a ref from the version both read both move it, and its log breaks.
#[test]
fn the_trial_catches_a_ref_moved_without_its_condition() {
    caught(Bug::RefMoveWithoutCondition);
}

/// Caught at each of the 8 default seeds, in both modes of directory syncs: the last entry
/// of a ref's log is not of the version of the ref.
#[test]
fn the_trial_catches_a_ref_log_entry_apart_from_its_move() {
    caught(Bug::RefLogApart);
}

/// Caught at 3 of the 8 default seeds with `journal` directory syncs, at 4 with `own`: a
/// tag made again with another value is answered, not refused.
#[test]
fn the_trial_catches_a_tag_written_over() {
    caught(Bug::TagOverwritten);
}

/// Caught at 7 of the 8 default seeds with `journal` directory syncs, at 6 with `own`: an
/// entry that names a changeset no one made is answered, not refused.
#[test]
fn the_trial_catches_an_entry_written_before_its_changeset_is_known() {
    caught(Bug::EntryBeforeChangeset);
}

/// How many of the seeds catch each deliberate bug, and which; the engine itself first. A
/// measurement, run by hand: `URD_ENGINE_SEEDS=200 cargo test -p urd-engine --test trial
/// -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement, run by hand"]
fn detection_rates() {
    let seeds = seeds();
    for (setup, bug) in [
        (Setup::Durable, None),
        (Setup::Durable, Some(Bug::HeadBeforeTree)),
        (Setup::Durable, Some(Bug::HeadWithoutCondition)),
        (Setup::Durable, Some(Bug::IndexAfterHead)),
        (Setup::Durable, Some(Bug::LogApart)),
        (Setup::Durable, Some(Bug::InfoBeforeObject)),
        (Setup::Durable, Some(Bug::RefMoveWithoutCondition)),
        (Setup::Durable, Some(Bug::RefLogApart)),
        (Setup::Durable, Some(Bug::TagOverwritten)),
        (Setup::Durable, Some(Bug::EntryBeforeChangeset)),
        (Setup::Deferred, None),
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
