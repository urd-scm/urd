//! What a merge costs: a Rust file of 2,000 lines in which both sides changed the same 20
//! lines (each side a different argument of one call: 20 hunks a line merge leaves in
//! conflict), merged clean. Run by hand, built for release:
//!
//! ```text
//! cargo test --release -p urd-syntax --test it -- --ignored --nocapture speed::
//! ```
//!
//! It prints the median of 20 merges against the budget, 50 ms, in time on the clock and,
//! on Linux, in time on the processor (which a busy machine doesn't inflate), with what
//! one parse of the base costs for comparison. It measures, and fails only if the merge is
//! not clean: timings on a shared machine vary too much for a verdict.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "a measure by hand, on the real clock and the thread's processor time"
)]

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use urd_syntax::{Language, Merged, merge};

/// A file of `functions` functions of 20 lines; in the functions `changed` names, the
/// call on line 10 has its first argument changed by `ours`, its third by `theirs`.
fn file(functions: usize, changed: &[usize], ours: bool, theirs: bool) -> Vec<u8> {
    let mut text = String::new();
    for index in 0..functions {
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
        write!(
            text,
            "/// Step {index} of the pipeline.
pub fn step_{index}(input: &[u32], limit: usize) -> Vec<u32> {{
    let mut out = Vec::with_capacity(input.len());
    for (position, value) in input.iter().enumerate() {{
        if position >= limit {{
            break;
        }}
        out.push(value.wrapping_mul({index}));
    }}
    record({first}, {index}, {third});
    let total: u32 = out.iter().sum();
    if total > {index} {{
        out.push(total);
    }}
    out.sort_unstable();
    out.dedup();
    out.truncate(limit);
    out
}}

"
        )
        .unwrap();
    }
    text.into_bytes()
}

/// The time this thread has spent on a processor, where the system says (Linux).
fn processor_time() -> Option<Duration> {
    let stat = std::fs::read_to_string("/proc/thread-self/schedstat").ok()?;
    let nanos: u64 = stat.split_whitespace().next()?.parse().ok()?;
    Some(Duration::from_nanos(nanos))
}

/// Runs `f` 20 times: the medians of the time on the clock and on the processor.
fn measure(mut f: impl FnMut()) -> (Duration, Option<Duration>) {
    let mut clock = Vec::new();
    let mut processor = Vec::new();
    for _ in 0..20 {
        let (start, start_processor) = (Instant::now(), processor_time());
        f();
        clock.push(start.elapsed());
        if let (Some(before), Some(after)) = (start_processor, processor_time()) {
            processor.push(after.saturating_sub(before));
        }
    }
    clock.sort();
    processor.sort();
    (
        clock[clock.len() / 2],
        processor.get(processor.len() / 2).copied(),
    )
}

fn millis(duration: Duration) -> String {
    format!("{:.2} ms", duration.as_secs_f64() * 1e3)
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn two_thousand_lines_twenty_hunks() {
    let changed: Vec<usize> = (0..100).step_by(5).collect();
    let base = file(100, &changed, false, false);
    let ours = file(100, &changed, true, false);
    let theirs = file(100, &changed, false, true);
    let expected = file(100, &changed, true, true);
    assert_eq!(base.split(|&byte| byte == b'\n').count(), 2001);
    assert_eq!(
        merge(Language::Rust, &base, &ours, &theirs),
        Merged::Clean(expected.clone()),
        "not the merge expected"
    );
    let (clock, processor) = measure(|| {
        merge(Language::Rust, &base, &ours, &theirs);
    });
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&Language::Rust.grammar().unwrap())
        .unwrap();
    let (parse_clock, parse_processor) = measure(|| {
        parser.parse(&base, None).unwrap();
    });
    let budget = Duration::from_millis(50);
    let verdict = processor.unwrap_or(clock) <= budget;
    println!(
        "2,000 lines, 20 hunks: merge {} on the clock{}, {} the budget of 50 ms; one parse of the base {} on the clock{}",
        millis(clock),
        processor.map_or(String::new(), |time| format!(
            ", {} on the processor",
            millis(time)
        )),
        if verdict { "within" } else { "OVER" },
        millis(parse_clock),
        parse_processor.map_or(String::new(), |time| format!(
            ", {} on the processor",
            millis(time)
        )),
    );
}
