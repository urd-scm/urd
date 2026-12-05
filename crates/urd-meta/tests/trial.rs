//! The trial of the disk store under a seeded nemesis: see the harness for what it does and
//! checks.
//!
//! `URD_META_SEEDS` sets how many seeds each test tries (by default [`DEFAULT_SEEDS`]).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod harness;

use harness::trial;

/// The seeds each test tries by default: few enough to keep the tests of the crate under
/// about a minute.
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
