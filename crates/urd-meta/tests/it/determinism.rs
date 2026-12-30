//! One seed gives one run of the trial, byte for byte, in one process and in two.
//!
//! The store runs `redb` and several tokio tasks under the simulation: a clock, a thread or
//! a random draw in either would show here as two traces that part. `URD_META_PROCESS_SEEDS`
//! sets how many seeds the comparison across processes covers (by default
//! [`DEFAULT_PROCESS_SEEDS`]).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::harness;

use std::fmt::Write as _;

use harness::trial;
use urd_env::sim::Trace;

/// The seeds compared across processes by default. Each costs two runs, one per process.
const DEFAULT_PROCESS_SEEDS: u64 = 2;

fn process_seeds() -> u64 {
    std::env::var("URD_META_PROCESS_SEEDS")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(DEFAULT_PROCESS_SEEDS)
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

/// The digests of the traces of `seeds`, one line `seed digest` each, as this process
/// computes them.
fn digests_here(seeds: u64) -> Vec<String> {
    (0..seeds)
        .map(|seed| format!("{seed} {}", hex(&trial(seed).trace.digest())))
        .collect()
}

/// The name the test harness knows the test `name` of this file by: its path in the test
/// program, whose modules the files are.
fn test_path(name: &str) -> String {
    let module = module_path!()
        .split_once("::")
        .map_or("", |(_, module)| module);
    format!("{module}::{name}")
}

/// The same, as another process computes them: this test binary, running
/// [`print_digests`].
#[allow(
    clippy::disallowed_methods,
    reason = "the test compares runs across processes, so it starts one"
)]
fn digests_in_another_process(seeds: u64) -> Vec<String> {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &test_path("print_digests"),
            "--ignored",
            "--nocapture",
        ])
        .env("URD_META_DIGEST_SEEDS", seeds.to_string())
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
#[ignore = "run by the test across processes, in another process"]
fn print_digests() {
    let seeds = std::env::var("URD_META_DIGEST_SEEDS")
        .unwrap()
        .parse()
        .unwrap();
    for line in digests_here(seeds) {
        println!("digest {line}");
    }
}

#[test]
fn the_same_seed_twice_in_one_process_gives_the_same_trace() {
    for seed in [0, 1] {
        let (a, b) = (trial(seed).trace, trial(seed).trace);
        assert!(a == b, "seed {seed}: {}", difference(&a, &b));
        assert!(a.len() > 1000, "seed {seed}: a trace of {} events", a.len());
    }
}

#[test]
fn the_same_seed_in_two_processes_gives_the_same_digest() {
    let seeds = process_seeds();
    let here = digests_here(seeds);
    let there = digests_in_another_process(seeds);
    assert_eq!(here.len(), usize::try_from(seeds).unwrap());
    assert_eq!(here, there);
    println!("{seeds} seeds: the same digests in both processes");
}
