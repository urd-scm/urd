//! The time of reading records on a real disk: one alone, 256 in one call, and 256 one
//! after another. A measurement, run by hand in release:
//!
//! ```text
//! cargo test --release -p urd-local --test it -- --ignored --nocapture records_speed::
//! ```
//!
//! The repository is made under the build's folder for tests (`CARGO_TARGET_TMPDIR`), with
//! 10,000 records, and removed after. The load of the machine is printed beside each
//! figure. `URD_RECORDS_RUNS` sets the runs (5 by default).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a measurement, which may panic on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "a measurement on a real disk: its folder, its clock and the load of the machine"
)]

use std::path::PathBuf;
use std::time::Duration;

use tokio::time::Instant;
use urd_env::RealEnv;
use urd_local::{Local, Options};
use urd_store::ObjectBackend;

fn runs() -> usize {
    std::env::var("URD_RECORDS_RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(5)
}

/// The load of the machine: the averages over 1, 5 and 15 minutes.
fn load() -> String {
    std::fs::read_to_string("/proc/loadavg").map_or_else(
        |_| "unknown".to_owned(),
        |text| {
            text.split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ")
        },
    )
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

fn us(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000_000.0
}

fn key(n: u64) -> Vec<u8> {
    format!("content/info/1/{n:032}").into_bytes()
}

#[test]
#[ignore = "a measurement on a real disk, run by hand in release"]
fn records_read_alone_and_256_in_one_call() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("records-speed");
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let env = RealEnv::new();
        let local = Local::init(env, &dir.join("repo"), Options::default().with_defer(true))
            .await
            .unwrap();
        for n in 0..10_000 {
            local.set_record(key(n), vec![7; 20]).await.unwrap();
        }
        local.barrier().await.unwrap();
        let (mut alone, mut many, mut each) = (Vec::new(), Vec::new(), Vec::new());
        for run in 0..runs() {
            let base = run as u64 * 997;
            let keys: Vec<Vec<u8>> = (0..256).map(|i| key((base + i * 37) % 10_000)).collect();
            // One record alone, 256 times.
            let mut times = Vec::new();
            for key in &keys {
                let start = Instant::now();
                assert!(local.record(key).await.unwrap().is_some());
                times.push(start.elapsed());
            }
            let one = median(times);
            // 256 in one call.
            let start = Instant::now();
            let found = local.records(&keys).await.unwrap();
            let together = start.elapsed();
            assert!(found.iter().all(Option::is_some));
            // 256 one after another.
            let start = Instant::now();
            for key in &keys {
                local.record(key).await.unwrap();
            }
            let after = start.elapsed();
            println!(
                "run {run}: one alone {:.1} µs; 256 in one call {:.1} µs ({:.1}× one); 256 one \
                 after another {:.1} µs; load {}",
                us(one),
                us(together),
                together.as_secs_f64() / one.as_secs_f64(),
                us(after),
                load()
            );
            alone.push(one);
            many.push(together);
            each.push(after);
        }
        let (one, together, after) = (median(alone), median(many), median(each));
        println!(
            "medians: one record alone {:.1} µs; 256 in one call {:.1} µs, {:.1}× one; 256 one \
             after another {:.1} µs",
            us(one),
            us(together),
            together.as_secs_f64() / one.as_secs_f64(),
            us(after)
        );
        local.close().await.unwrap();
    });
    std::fs::remove_dir_all(&dir).unwrap();
}
