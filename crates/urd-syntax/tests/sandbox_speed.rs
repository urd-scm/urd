//! What a merge in a worker costs more than the same merge in process: the pipes, the
//! frames, the check of the answer's tokens. Run by hand, in release:
//!
//! ```sh
//! cargo test --release -p urd-syntax --features sandbox-test --test sandbox_speed -- --ignored --nocapture
//! ```
//!
//! The files are the three versions of each case of `tests/corpus`, or, with
//! `URD_SYNTAX_SAMPLE` naming a folder, of each folder in it that holds files `base`, `ours`
//! and `theirs`, the folder's name being the merged file's path after a first `-`, with
//! `_` for `/`. Each file is merged three times each way and the fastest kept; the extra
//! time is the worker's less the process's. Files under 64 KiB must cost at most 2 ms more
//! at the median.
//!
//! A worker for a lease, which serves one caller and is then retired, starts in at most
//! 20 ms on average, and a pool with spares hides that start: the first merge of a lease
//! costs no more than a merge in a worker already started.

#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a measure, which panics on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "a measure reads its sample from the disk and the clock"
)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use urd_syntax::sandbox::{Answer, Config, Pool};
use urd_syntax::{Merged, merge_path};

/// A case: the merged file's path, and its three versions.
struct Case {
    path: String,
    versions: [Vec<u8>; 3],
}

fn sample() -> Vec<Case> {
    let mut cases = Vec::new();
    if let Some(dir) = std::env::var_os("URD_SYNTAX_SAMPLE") {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        dirs.sort();
        for dir in dirs {
            let read = |name: &str| std::fs::read(dir.join(name)).ok();
            let (Some(base), Some(ours), Some(theirs)) =
                (read("base"), read("ours"), read("theirs"))
            else {
                continue;
            };
            let name = dir.file_name().unwrap().to_string_lossy().into_owned();
            let path = name
                .split_once('-')
                .map_or(&*name, |(_, path)| path)
                .replace('_', "/");
            cases.push(Case {
                path,
                versions: [base, ours, theirs],
            });
        }
        return cases;
    }
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
    for language in std::fs::read_dir(&corpus).unwrap() {
        let language = language.unwrap().path();
        let name = language.file_name().unwrap().to_string_lossy().into_owned();
        let Some(language) = urd_syntax::Language::ALL
            .iter()
            .find(|candidate| candidate.name() == name)
        else {
            continue;
        };
        let extension = language.extensions().first().copied().unwrap_or("txt");
        for file in std::fs::read_dir(corpus.join(&name)).unwrap() {
            let text = std::fs::read(file.unwrap().path()).unwrap();
            let mut sections: Vec<(String, Vec<u8>)> = Vec::new();
            for line in text.split_inclusive(|&byte| byte == b'\n') {
                if let Some(header) = line.strip_prefix(b"@@@") {
                    sections.push((
                        String::from_utf8_lossy(header).trim().to_owned(),
                        Vec::new(),
                    ));
                } else if let Some((_, body)) = sections.last_mut() {
                    body.extend_from_slice(line);
                }
            }
            let take = |name: &str| {
                sections
                    .iter()
                    .find(|(header, _)| header == name)
                    .map(|(_, body)| body.clone())
                    .unwrap()
            };
            cases.push(Case {
                path: format!("file.{extension}"),
                versions: [take("base"), take("ours"), take("theirs")],
            });
        }
    }
    cases
}

/// The fastest of three runs of `run`.
fn fastest(mut run: impl FnMut()) -> Duration {
    (0..3)
        .map(|_| {
            let start = Instant::now();
            run();
            start.elapsed()
        })
        .min()
        .unwrap()
}

fn percentile(sorted: &[Duration], at: usize) -> Duration {
    sorted[(sorted.len() * at / 100).min(sorted.len() - 1)]
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn a_merge_in_a_worker_costs_little_more_than_in_process() {
    let pool = Pool::new(Config {
        workers: 1,
        timeout: Duration::from_secs(30),
        program: Some(PathBuf::from(env!("CARGO_BIN_EXE_urd-syntax-worker"))),
        spares: 0,
    })
    .unwrap();
    pool.check().unwrap();
    let cases = sample();
    let (mut small, mut large) = (Vec::new(), Vec::new());
    let mut slowest = Vec::new();
    let (mut process_total, mut worker_total) = (Duration::ZERO, Duration::ZERO);
    for case in &cases {
        let [base, ours, theirs] = &case.versions;
        // A side unchanged needs no grammar: neither way parses.
        if base == ours || base == theirs || ours == theirs {
            continue;
        }
        let expected = match merge_path(&case.path, base, ours, theirs) {
            Merged::Clean(merged) => Answer::Clean(merged),
            Merged::Conflicts(_) => Answer::Conflicts,
            Merged::NotHandled(why) => Answer::NotHandled(why),
        };
        assert_eq!(
            pool.merge_path(&case.path, base, ours, theirs),
            expected,
            "{}",
            case.path
        );
        let in_process = fastest(|| {
            let _ = merge_path(&case.path, base, ours, theirs);
        });
        let in_worker = fastest(|| {
            let _ = pool.merge_path(&case.path, base, ours, theirs);
        });
        process_total += in_process;
        worker_total += in_worker;
        let extra = in_worker.saturating_sub(in_process);
        let size = base.len().max(ours.len()).max(theirs.len());
        slowest.push((extra, in_process, case.path.clone(), size));
        if size < 64 << 10 {
            small.push(extra);
        } else {
            large.push(extra);
        }
    }
    small.sort();
    large.sort();
    let say = |name: &str, extras: &[Duration]| {
        if let Some(&max) = extras.last() {
            println!(
                "{name}: {} files, extra time p50 {:?}, p90 {:?}, max {max:?}",
                extras.len(),
                percentile(extras, 50),
                percentile(extras, 90),
            );
        }
    };
    slowest.sort_by_key(|slow| std::cmp::Reverse(slow.0));
    for (extra, in_process, path, size) in slowest.iter().take(5) {
        println!("  {extra:?} more than {in_process:?}: {path}, {size} bytes");
    }
    say("under 64 KiB", &small);
    say("64 KiB and more", &large);
    println!(
        "in all: {process_total:?} in process, {worker_total:?} in a worker ({} merged)",
        small.len() + large.len()
    );
    assert_ne!(small.len(), 0, "no file under 64 KiB was merged");
    assert!(
        percentile(&small, 50) <= Duration::from_millis(2),
        "{:?}",
        percentile(&small, 50)
    );
    assert_eq!(pool.stats().started, 1);
}

/// The three versions of a merge of Rust that needs the grammar.
const BASE: &[u8] = b"fn one() -> u32 {\n    1\n}\n";
const OURS: &[u8] = b"fn one() -> u32 {\n    1\n}\n\nfn two() -> u32 {\n    2\n}\n";
const THEIRS: &[u8] = b"fn one() -> u32 {\n    1\n}\n\nfn three() -> u32 {\n    3\n}\n";

/// The time of the first merge of each of `leases` leases of `pool`, one after the other,
/// each dropped before the next, 40 ms apart, as lands come: sorted.
fn first_merges(pool: &Pool, leases: usize) -> Vec<Duration> {
    let mut times: Vec<Duration> = (0..leases)
        .map(|_| {
            std::thread::sleep(Duration::from_millis(40));
            let lease = pool.checkout();
            let start = Instant::now();
            assert!(matches!(
                lease.merge_path("lib.rs", BASE, OURS, THEIRS),
                Answer::Clean(_)
            ));
            start.elapsed()
        })
        .collect();
    times.sort();
    times
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn a_worker_starts_in_20_ms_and_spares_hide_it() {
    let program = Some(PathBuf::from(env!("CARGO_BIN_EXE_urd-syntax-worker")));
    let cold = Pool::new(Config {
        workers: 2,
        timeout: Duration::from_secs(30),
        program: program.clone(),
        spares: 0,
    })
    .unwrap();
    let without = first_merges(&cold, 30);
    let stats = cold.stats();
    let start = stats.start_time / u32::try_from(stats.started).unwrap();
    let warm = Pool::new(Config {
        workers: 4,
        timeout: Duration::from_secs(30),
        program,
        spares: 2,
    })
    .unwrap();
    warm.prepare();
    let with = first_merges(&warm, 30);
    let warm_stats = warm.stats();
    println!(
        "a worker starts in {start:?} on average ({} started); the first merge of a lease: \
         p50 {:?} without spares, p50 {:?} with two",
        stats.started,
        percentile(&without, 50),
        percentile(&with, 50),
    );
    assert_eq!((stats.leases, stats.retired, stats.reused), (30, 30, 0));
    assert_eq!((warm_stats.leases, warm_stats.reused), (30, 0));
    assert!(start <= Duration::from_millis(20), "{start:?}");
    assert!(
        percentile(&with, 50) < percentile(&without, 50),
        "{with:?} against {without:?}"
    );
}
