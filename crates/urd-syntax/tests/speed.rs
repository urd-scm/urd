//! What a merge costs: a Rust file of 2,000 lines in which both sides changed the same 20
//! lines (each side a different argument of one call: 20 hunks a line merge leaves in
//! conflict), merged clean. Run by hand, built for release:
//!
//! ```text
//! cargo test --release -p urd-syntax --test speed -- --ignored --nocapture
//! ```
//!
//! It prints the median of 20 merges against the budget, 50 ms. It measures, and fails
//! only if the merge is not clean: timings on a shared machine vary too much for a verdict.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "a measure by hand, on the real clock"
)]

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use urd_syntax::{Language, Merged, merge};

/// A file of `functions` functions of 20 lines; in the functions `changed` names, the
/// call on line 10 has its first argument changed by `ours`, its third by `theirs`.
fn file(functions: usize, changed: &[usize], ours: bool, theirs: bool) -> Vec<u8> {
    let mut text = String::new();
    for index in 0..functions {
        writeln!(text, "/// Step {index} of the pipeline.").unwrap();
        writeln!(
            text,
            "pub fn step_{index}(input: &[u32], limit: usize) -> Vec<u32> {{"
        )
        .unwrap();
        writeln!(text, "    let mut out = Vec::with_capacity(input.len());").unwrap();
        writeln!(
            text,
            "    for (position, value) in input.iter().enumerate() {{"
        )
        .unwrap();
        writeln!(text, "        if position >= limit {{").unwrap();
        writeln!(text, "            break;").unwrap();
        writeln!(text, "        }}").unwrap();
        writeln!(text, "        out.push(value.wrapping_mul({index}));").unwrap();
        writeln!(text, "    }}").unwrap();
        let first = if ours && changed.contains(&index) {
            "out.len() + 1"
        } else {
            "out.len()"
        };
        let third = if theirs && changed.contains(&index) {
            "\"step-renamed\""
        } else {
            "\"step\""
        };
        writeln!(text, "    record({first}, {index}, {third});").unwrap();
        writeln!(text, "    let total: u32 = out.iter().sum();").unwrap();
        writeln!(text, "    if total > {index} {{").unwrap();
        writeln!(text, "        out.push(total);").unwrap();
        writeln!(text, "    }}").unwrap();
        writeln!(text, "    out.sort_unstable();").unwrap();
        writeln!(text, "    out.dedup();").unwrap();
        writeln!(text, "    out.truncate(limit);").unwrap();
        writeln!(text, "    out").unwrap();
        writeln!(text, "}}").unwrap();
        writeln!(text).unwrap();
    }
    text.into_bytes()
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn two_thousand_lines_twenty_hunks() {
    let changed: Vec<usize> = (0..100).step_by(5).collect();
    let base = file(100, &changed, false, false);
    let ours = file(100, &changed, true, false);
    let theirs = file(100, &changed, false, true);
    let expected = file(100, &changed, true, true);
    assert_eq!(base.iter().filter(|&&byte| byte == b'\n').count(), 2000);
    let mut times = Vec::new();
    for _ in 0..20 {
        let start = Instant::now();
        let merged = merge(Language::Rust, &base, &ours, &theirs);
        times.push(start.elapsed());
        assert!(
            merged == Merged::Clean(expected.clone()),
            "not the merge expected"
        );
    }
    times.sort();
    let median = times[times.len() / 2];
    let budget = Duration::from_millis(50);
    println!(
        "2,000 lines, 20 hunks: median {:.2} ms (min {:.2} ms), {} the budget of 50 ms",
        median.as_secs_f64() * 1e3,
        times[0].as_secs_f64() * 1e3,
        if median <= budget { "within" } else { "OVER" }
    );
}
