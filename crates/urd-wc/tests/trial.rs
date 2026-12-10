//! The trial: a working copy under a person, an operating system, a command and a seeded
//! nemesis keeps its invariants, and the trial catches each deliberate bug.
//!
//! `URD_WC_SEEDS` sets how many seeds each test tries (by default [`DEFAULT_SEEDS`]), and
//! `URD_WC_SETUP` the one setup that the replay and the measurement try (its index in
//! [`Setup::ALL`]; by default, the replay tries the first, the measurement every one).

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

/// Runs the trial without a bug, on every setup, on the seeds below [`seeds`] that are
/// `part` modulo `parts`, and checks every invariant held.
fn sweep(part: u64, parts: u64) {
    for setup in Setup::ALL {
        let (mut checked, mut trusted, mut read, mut level, mut nested) = (0, 0, 0, 0, 0);
        for seed in (0..seeds()).filter(|seed| seed % parts == part) {
            let outcome = trial(seed, setup, Bug::None).unwrap();
            if let Some(violation) = outcome.violations.first() {
                panic!("seed {seed} on {setup:?}: {violation}");
            }
            assert!(outcome.checked > 0, "seed {seed}: no status was checked");
            // Only a system that tells its boot ever trusts its cache.
            let serves = outcome.trusted > 0;
            assert_eq!(serves, setup.boots, "seed {seed} on {setup:?}: trusted");
            checked += outcome.checked;
            trusted += outcome.trusted;
            read += outcome.read;
            level += outcome.level;
            nested += outcome.nested;
        }
        println!(
            "{setup:?}: {checked} statuses checked, {nested} beside a repository; {trusted} \
             files trusted, {read} read; {level} directories level again"
        );
    }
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
    ids: false,
    ..Setup::DEFAULT
};

/// The same, with a clock file, on a system that syncs a whole file system.
const CLOCKED_NO_IDS: Setup = Setup {
    ids: false,
    ..Setup::CLOCKED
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
    trusting_an_entry_of_another_boot_is_caught: TrustOtherBoot on Setup::DEFAULT,
    ignoring_the_id_of_a_file_is_caught: IgnoreFileId on Setup::DEFAULT,
    trusting_part_of_a_damaged_cache_is_caught: TrustDamagedCache on Setup::DEFAULT,
    asking_the_filter_about_paths_of_the_base_is_caught: FilterBasePaths on Setup::DEFAULT,
    entering_a_link_to_a_directory_is_caught: FollowDirLinks on Setup::DEFAULT,
    trusting_a_time_equal_to_the_clock_is_caught: TrustClockTie on Setup::CLOCKED,
    ignoring_the_directory_against_the_clock_is_caught: IgnoreDirectoryClock on CLOCKED_NO_IDS,
    a_gitignore_deciding_before_its_directory_s_own_file_is_caught: GitIgnoreFirst on Setup::GIT,
    patterns_from_outside_deciding_before_the_tree_s_is_caught: OutsideFirst on Setup::GIT,
    patterns_from_outside_in_every_directory_is_caught: OutsideInEveryDirectory on Setup::GIT,
    entering_a_nested_repository_is_caught: EnterNestedRepositories on Setup::DEFAULT,
    leaving_a_nested_repository_out_silently_is_caught: SkipNestedRepositories on Setup::DEFAULT,
    a_git_file_not_making_a_repository_is_caught: GitFileNotABoundary on Setup::GIT,
    git_s_directory_not_left_out_at_the_root_is_caught: GitDirNotLeftOut on Setup::GIT,
);

/// The setup that `URD_WC_SETUP` names, if any.
fn chosen_setup() -> Option<Setup> {
    let index: usize = std::env::var("URD_WC_SETUP").ok()?.parse().unwrap();
    Some(Setup::ALL[index])
}

/// Replays the seed `URD_WC_SEED` on the chosen setup and prints what broke, then its whole
/// trace: one seed, one run, so a failure seen once is seen again.
#[test]
#[ignore = "a replay, run on purpose"]
fn replay_one_seed() {
    let seed = std::env::var("URD_WC_SEED").unwrap().parse().unwrap();
    let setup = chosen_setup().unwrap_or(Setup::DEFAULT);
    let outcome = trial(seed, setup, Bug::None).unwrap();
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
    let setups = chosen_setup().map_or_else(|| Setup::ALL.to_vec(), |setup| vec![setup]);
    for setup in setups {
        for bug in [
            Bug::None,
            Bug::TrustUnsettled,
            Bug::IgnoreDirectoryTime,
            Bug::TrustOtherBoot,
            Bug::IgnoreFileId,
            Bug::TrustDamagedCache,
            Bug::FilterBasePaths,
            Bug::FollowDirLinks,
            Bug::TrustClockTie,
            Bug::IgnoreDirectoryClock,
            Bug::ClockAfterReads,
            Bug::SyncBeforeReads,
            Bug::TrustUnsynced,
            Bug::IgnoreFileSystem,
            Bug::GitIgnoreFirst,
            Bug::OutsideFirst,
            Bug::OutsideInEveryDirectory,
            Bug::EnterNestedRepositories,
            Bug::SkipNestedRepositories,
            Bug::GitFileNotABoundary,
            Bug::GitDirNotLeftOut,
        ] {
            let mut caught = Vec::new();
            let (mut statuses, mut checked, mut crashes, mut others) = (0, 0, 0, 0);
            for seed in 0..seeds() {
                let outcome = trial(seed, setup, bug).unwrap();
                simulated += outcome.simulated;
                statuses += outcome.statuses;
                checked += outcome.checked;
                crashes += outcome.crashes;
                others += outcome.others;
                if !outcome.violations.is_empty() {
                    caught.push(seed);
                }
            }
            println!(
                "{setup:?} {bug:?}: caught by {}/{} seeds {caught:?}; {statuses} statuses, \
                 {checked} checked, {others} against an older commit, {crashes} power cuts",
                caught.len(),
                seeds()
            );
        }
    }
    let real = started.elapsed();
    println!(
        "{simulated:?} simulated in {real:?}: {:.0}x",
        simulated.as_secs_f64() / real.as_secs_f64()
    );
}
