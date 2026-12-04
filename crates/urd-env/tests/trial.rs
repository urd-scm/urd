//! The trial: a replicated log on three simulated hosts under a seeded nemesis keeps its
//! invariant, and the simulation catches each of three durability bugs.
//!
//! `URD_ENV_SEEDS` sets how many seeds each test tries (by default [`DEFAULT_SEEDS`]).

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

mod toy;

use toy::sim::trial;
use toy::{Bug, Plant};

/// The seeds each test tries by default: enough to catch every bug, few enough to keep the
/// tests of the crate under about a minute.
const DEFAULT_SEEDS: u64 = 16;

fn seeds() -> u64 {
    std::env::var("URD_ENV_SEEDS")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(DEFAULT_SEEDS)
}

#[test]
fn the_invariant_holds_over_a_seed_sweep() {
    let mut acknowledged = 0;
    for seed in 0..seeds() {
        let outcome = trial(seed, Bug::None, Plant::None).unwrap();
        if let Some(violation) = outcome.violation {
            panic!("seed {seed}: {violation}");
        }
        assert!(
            !outcome.acknowledged.is_empty(),
            "seed {seed}: the client got nothing acknowledged"
        );
        acknowledged += outcome.acknowledged.len();
    }
    println!("{acknowledged} appends acknowledged over {} seeds", seeds());
}

/// The first seed whose trial breaks the invariant with `bug`, and how.
fn caught(bug: Bug) -> Option<(u64, String)> {
    (0..seeds()).find_map(|seed| {
        let outcome = trial(seed, bug, Plant::None).unwrap();
        outcome.violation.map(|violation| (seed, violation))
    })
}

#[test]
fn a_primary_that_answers_before_its_sync_is_caught() {
    let (seed, violation) = caught(Bug::PrimaryAnswersBeforeSync).expect("not caught");
    println!("caught by seed {seed}: {violation}");
}

#[test]
fn a_backup_that_acknowledges_before_its_sync_is_caught() {
    let (seed, violation) = caught(Bug::BackupAcksBeforeSync).expect("not caught");
    println!("caught by seed {seed}: {violation}");
}

/// How often each bug is caught over the seeds, and how fast the simulation runs. A
/// measurement, not a check: run it in release, with `--ignored --nocapture`.
#[test]
#[ignore = "a measurement, not a check"]
#[allow(
    clippy::disallowed_methods,
    reason = "measures the real time the simulation takes"
)]
fn detection_rates_and_speed() {
    let started = std::time::Instant::now();
    let mut simulated = std::time::Duration::ZERO;
    for bug in [
        Bug::None,
        Bug::PrimaryAnswersBeforeSync,
        Bug::BackupAcksBeforeSync,
        Bug::RecoveryKeepsTornTail,
    ] {
        let mut caught = Vec::new();
        let mut acked = 0;
        for seed in 0..seeds() {
            let outcome = trial(seed, bug, Plant::None).unwrap();
            simulated += outcome.simulated;
            acked += outcome.acknowledged.len();
            if outcome.violation.is_some() {
                caught.push(seed);
            }
        }
        println!(
            "{bug:?}: caught by {} of {} seeds {caught:?}; {acked} acked",
            caught.len(),
            seeds()
        );
    }
    let real = started.elapsed();
    println!(
        "simulated {simulated:?} in {real:?}: {:.1} simulated s per real s",
        simulated.as_secs_f64() / real.as_secs_f64()
    );
}

#[test]
fn a_recovery_that_keeps_the_torn_tail_is_caught() {
    let (seed, violation) = caught(Bug::RecoveryKeepsTornTail).expect("not caught");
    println!("caught by seed {seed}: {violation}");
}
