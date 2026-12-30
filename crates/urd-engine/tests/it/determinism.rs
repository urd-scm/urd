//! One seed gives one trial, event for event; different seeds give different trials. Runs
//! are compared by their traces.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

mod common;
mod harness;

use harness::trial;
use urd_env::sim::Trace;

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
fn the_same_seed_twice_gives_the_same_trace() {
    for seed in [0, 1] {
        let (a, b) = (trial(seed), trial(seed));
        assert!(
            a.trace == b.trace,
            "seed {seed}: {}",
            difference(&a.trace, &b.trace)
        );
        assert_eq!(a.stats, b.stats, "seed {seed}");
        assert!(
            a.trace.len() > 1000,
            "seed {seed}: a trace of {} events",
            a.trace.len()
        );
    }
}

#[test]
fn different_seeds_give_different_traces() {
    let traces: Vec<Trace> = (2..5).map(|seed| trial(seed).trace).collect();
    for (i, a) in traces.iter().enumerate() {
        for b in &traces[i + 1..] {
            assert_ne!(a.digest(), b.digest());
        }
    }
}
