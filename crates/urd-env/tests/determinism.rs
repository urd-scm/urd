//! The determinism tests: one seed gives one run, byte for byte, in one process and in two;
//! different seeds give different runs; and planted non-determinism shows.
//!
//! Each run is the trial of `tests/trial.rs`, faults included, and runs are compared by
//! their traces. `URD_ENV_PROCESS_SEEDS` sets how many seeds the comparison across processes
//! covers (by default [`DEFAULT_PROCESS_SEEDS`]).

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

mod toy;

use std::fmt::Write as _;

use toy::sim::trial;
use toy::{Bug, Plant};
use urd_env::sim::Trace;

/// The seeds compared across processes by default. Each costs two runs, one per process.
const DEFAULT_PROCESS_SEEDS: u64 = 4;

fn process_seeds() -> u64 {
    std::env::var("URD_ENV_PROCESS_SEEDS")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(DEFAULT_PROCESS_SEEDS)
}

fn run(seed: u64, plant: Plant) -> Trace {
    trial(seed, Bug::None, plant).unwrap().trace
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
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

const PLANTS: [(Plant, &str); 5] = [
    (Plant::None, "none"),
    (Plant::OsRandom, "os-random"),
    (Plant::RealClock, "real-clock"),
    (Plant::HashOrder, "hash-order"),
    (Plant::ProcessSeed, "process-seed"),
];

/// The digests of the traces of `seeds`, one line `seed digest` each, as this process
/// computes them.
fn digests_here(seeds: u64, plant: Plant) -> Vec<String> {
    (0..seeds)
        .map(|seed| format!("{seed} {}", hex(&run(seed, plant).digest())))
        .collect()
}

/// The same, as another process computes them: this test binary, running
/// [`print_digests`].
#[allow(
    clippy::disallowed_methods,
    reason = "the test compares runs across processes, so it starts one"
)]
fn digests_in_another_process(seeds: u64, plant: Plant) -> Vec<String> {
    let (_, name) = PLANTS.iter().find(|(p, _)| *p == plant).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "print_digests", "--ignored", "--nocapture"])
        .env("URD_ENV_DIGEST_SEEDS", seeds.to_string())
        .env("URD_ENV_DIGEST_PLANT", name)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("digest "))
        .map(str::to_owned)
        .collect()
}

#[test]
#[ignore = "run by the tests across processes, in another process"]
fn print_digests() {
    let seeds = std::env::var("URD_ENV_DIGEST_SEEDS")
        .unwrap()
        .parse()
        .unwrap();
    let plant = std::env::var("URD_ENV_DIGEST_PLANT").unwrap();
    let (plant, _) = PLANTS.iter().find(|(_, name)| *name == plant).unwrap();
    for line in digests_here(seeds, *plant) {
        println!("digest {line}");
    }
}

#[test]
fn the_same_seed_twice_in_one_process_gives_the_same_trace() {
    for seed in [0, 1] {
        let (a, b) = (run(seed, Plant::None), run(seed, Plant::None));
        assert!(a == b, "seed {seed}: {}", difference(&a, &b));
        assert!(a.len() > 1000, "seed {seed}: a trace of {} events", a.len());
    }
}

#[test]
fn the_same_seed_in_two_processes_gives_the_same_digest() {
    let seeds = process_seeds();
    let here = digests_here(seeds, Plant::None);
    let there = digests_in_another_process(seeds, Plant::None);
    assert_eq!(here.len(), usize::try_from(seeds).unwrap());
    assert_eq!(here, there);
    println!("{seeds} seeds: the same digests in both processes");
}

#[test]
fn different_seeds_give_different_traces() {
    let traces: Vec<Trace> = (0..3).map(|seed| run(seed, Plant::None)).collect();
    for (i, a) in traces.iter().enumerate() {
        for b in &traces[i + 1..] {
            assert_ne!(a.digest(), b.digest());
        }
    }
}

/// Whether the determinism tests see `plant`: the first in this process, or else the
/// second, across processes. Says which did.
fn detected(plant: Plant) -> Option<&'static str> {
    let (a, b) = (run(0, plant), run(0, plant));
    if a != b {
        return Some("in one process");
    }
    let here = digests_here(1, plant);
    let there = digests_in_another_process(1, plant);
    (here != there).then_some("across processes")
}

#[test]
fn tokio_task_ids_do_not_reach_the_trace() {
    // tokio numbers tasks with a counter shared by the whole process, and drops a runtime's
    // tasks in an order that depends on their numbers: a crash must not show it.
    let first = run(0, Plant::None);
    for shift in 1..4 {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            for _ in 0..shift {
                tokio::spawn(async {}).await.unwrap();
            }
        });
        let again = run(0, Plant::None);
        assert!(
            first == again,
            "shift {shift}: {}",
            difference(&first, &again)
        );
    }
}

#[test]
fn planted_os_randomness_is_detected() {
    let by = detected(Plant::OsRandom).expect("not detected");
    println!("detected {by}");
}

#[test]
fn a_planted_real_clock_is_detected() {
    let by = detected(Plant::RealClock).expect("not detected");
    println!("detected {by}");
}

#[test]
fn a_planted_hash_map_order_is_detected() {
    let by = detected(Plant::HashOrder).expect("not detected");
    println!("detected {by}");
}

#[test]
fn a_planted_per_process_seed_is_detected_only_across_processes() {
    assert_eq!(detected(Plant::ProcessSeed), Some("across processes"));
}
