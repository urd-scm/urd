//! One seed gives one trial, event for event; different seeds give different trials. Runs
//! are compared by their traces.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use crate::support;

use support::trial::trial;
use urd_env::sim::Trace;
use urd_segstore::Bug;

fn run(seed: u64) -> Trace {
    trial(seed, Bug::None).unwrap().trace
}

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
        let (a, b) = (run(seed), run(seed));
        assert!(a == b, "seed {seed}: {}", difference(&a, &b));
        assert!(a.len() > 1000, "seed {seed}: a trace of {} events", a.len());
    }
}

#[test]
fn different_seeds_give_different_traces() {
    let traces: Vec<Trace> = (2..5).map(run).collect();
    for (i, a) in traces.iter().enumerate() {
        for b in &traces[i + 1..] {
            assert_ne!(a.digest(), b.digest());
        }
    }
}
