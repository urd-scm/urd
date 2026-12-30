//! One seed gives one trial, event for event; different seeds give different trials.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use support::trial::{Setup, trial};
use urd_env::sim::Trace;
use urd_wc::Bug;

/// Where two traces part, for a failure message.
fn difference(a: &Trace, b: &Trace) -> String {
    match a.first_difference(b) {
        None => "none".to_owned(),
        Some(at) => format!(
            "event {at}: {:?} / {:?}",
            a.events().get(at).map(ToString::to_string),
            b.events().get(at).map(ToString::to_string)
        ),
    }
}

#[test]
fn one_seed_gives_one_trial() {
    let first = trial(7, Setup::DEFAULT, Bug::None).unwrap();
    let second = trial(7, Setup::DEFAULT, Bug::None).unwrap();
    assert_eq!(
        first.trace.digest(),
        second.trace.digest(),
        "the runs part at {}",
        difference(&first.trace, &second.trace)
    );
    assert_eq!(first.statuses, second.statuses);
    assert_eq!(first.read, second.read);
    assert!(first.trace.events().len() > 1000);
}

#[test]
fn one_seed_gives_one_trial_with_the_clock_of_the_file_system() {
    for seed in [6, 7] {
        let first = trial(seed, Setup::CLOCKED, Bug::None).unwrap();
        let second = trial(seed, Setup::CLOCKED, Bug::None).unwrap();
        assert_eq!(
            first.trace.digest(),
            second.trace.digest(),
            "seed {seed}: the runs part at {}",
            difference(&first.trace, &second.trace)
        );
        let synced = first
            .trace
            .events()
            .iter()
            .filter(|event| event.detail.starts_with("sync_fs "))
            .count();
        assert!(synced > 0, "seed {seed}: no status synced the file system");
    }
}

#[test]
fn different_seeds_give_different_trials() {
    let a = trial(1, Setup::DEFAULT, Bug::None).unwrap();
    let b = trial(2, Setup::DEFAULT, Bug::None).unwrap();
    assert_ne!(a.trace.digest(), b.trace.digest());
}
