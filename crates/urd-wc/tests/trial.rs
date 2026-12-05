//! The trial: a working copy under a person, an operating system, a command and a seeded
//! nemesis keeps its invariants, and the trial catches each deliberate bug.
//!
//! `URD_WC_SEEDS` sets how many seeds each test tries (by default [`DEFAULT_SEEDS`]).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod support;

use support::trial::{Setup, trial};
use urd_wc::Bug;

/// The seeds each test tries by default: enough to catch every bug, few enough to keep the
/// tests of the crate under about a minute.
const DEFAULT_SEEDS: u64 = 8;

fn seeds() -> u64 {
    std::env::var("URD_WC_SEEDS")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(DEFAULT_SEEDS)
}

/// Runs the trial without a bug on the seeds below [`seeds`] that are `part` modulo
/// `parts`, and checks every invariant held.
fn sweep(part: u64, parts: u64) {
    let (mut checked, mut trusted, mut read) = (0, 0, 0);
    for seed in (0..seeds()).filter(|seed| seed % parts == part) {
        let outcome = trial(seed, Setup::DEFAULT, Bug::None).unwrap();
        if let Some(violation) = outcome.violations.first() {
            panic!("seed {seed}: {violation}");
        }
        assert!(outcome.checked > 0, "seed {seed}: no status was checked");
        assert!(outcome.trusted > 0, "seed {seed}: the cache never served");
        checked += outcome.checked;
        trusted += outcome.trusted;
        read += outcome.read;
    }
    println!("{checked} statuses checked; {trusted} files trusted, {read} read");
}

// The sweep, in four parts that run side by side.
#[test]
fn the_invariants_hold_over_a_seed_sweep_part_1() {
    sweep(0, 4);
}

#[test]
fn the_invariants_hold_over_a_seed_sweep_part_2() {
    sweep(1, 4);
}

#[test]
fn the_invariants_hold_over_a_seed_sweep_part_3() {
    sweep(2, 4);
}

#[test]
fn the_invariants_hold_over_a_seed_sweep_part_4() {
    sweep(3, 4);
}

/// The first seed whose trial on `setup` breaks an invariant with `bug`, and how.
fn caught(setup: Setup, bug: Bug) -> Option<(u64, String)> {
    (0..seeds()).find_map(|seed| {
        let outcome = trial(seed, setup, bug).unwrap();
        outcome.violations.into_iter().next().map(|v| (seed, v))
    })
}

/// A system that tells no file ids: there, the directory's time is what sees a rename.
const NO_IDS: Setup = Setup {
    boots: true,
    ids: false,
};

macro_rules! caught {
    ($($test:ident: $bug:ident on $setup:expr),* $(,)?) => {
        $(
            #[test]
            fn $test() {
                let (seed, violation) = caught($setup, Bug::$bug).expect("not caught");
                println!("caught by seed {seed}: {violation}");
            }
        )*
    };
}

caught!(
    trusting_an_entry_before_it_settles_is_caught: TrustUnsettled on Setup::DEFAULT,
    ignoring_the_time_of_the_directory_is_caught: IgnoreDirectoryTime on NO_IDS,
    trusting_part_of_a_damaged_cache_is_caught: TrustDamagedCache on Setup::DEFAULT,
    saving_the_cache_without_a_sync_is_caught: SaveWithoutSync on Setup::DEFAULT,
    asking_the_filter_about_paths_of_the_base_is_caught: FilterBasePaths on Setup::DEFAULT,
    entering_a_link_to_a_directory_is_caught: FollowDirLinks on Setup::DEFAULT,
);

/// Replays the seed `URD_WC_SEED` and prints what broke, then its whole trace: one
/// seed, one run, so a failure seen once is seen again.
#[test]
#[ignore = "a replay, run on purpose"]
fn replay_one_seed() {
    let seed = std::env::var("URD_WC_SEED").unwrap().parse().unwrap();
    let outcome = trial(seed, Setup::DEFAULT, Bug::None).unwrap();
    for violation in &outcome.violations {
        println!("{violation}");
    }
    for event in outcome.trace.events() {
        println!("{event}");
    }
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
        Bug::TrustUnsettled,
        Bug::IgnoreDirectoryTime,
        Bug::TrustDamagedCache,
        Bug::SaveWithoutSync,
        Bug::FilterBasePaths,
        Bug::FollowDirLinks,
    ] {
        let mut caught = Vec::new();
        let (mut statuses, mut checked, mut crashes, mut flips, mut commits) = (0, 0, 0, 0, 0);
        for seed in 0..seeds() {
            let outcome = trial(seed, Setup::DEFAULT, bug).unwrap();
            simulated += outcome.simulated;
            statuses += outcome.statuses;
            checked += outcome.checked;
            crashes += outcome.crashes;
            flips += outcome.flips;
            commits += outcome.commits;
            if !outcome.violations.is_empty() {
                caught.push(seed);
            }
        }
        println!(
            "{bug:?}: caught by {}/{} seeds {caught:?}; {statuses} statuses, {checked} \
             checked, {crashes} power cuts, {flips} flips, {commits} commits",
            caught.len(),
            seeds()
        );
    }
    let real = started.elapsed();
    println!(
        "{simulated:?} simulated in {real:?}: {:.0}x",
        simulated.as_secs_f64() / real.as_secs_f64()
    );
}
