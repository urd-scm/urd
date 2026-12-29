//! The merge in sandboxed workers: the filter kills a worker at a forbidden call, the limits
//! of time and memory hold, a worker that fails is replaced, and the workers merge as the
//! merge in process does.
//!
//! The workers are `urd-syntax-worker`, a program built for these tests that is a worker
//! and nothing else, as `urd` and `urdd` are when started with the worker's argument.

#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a test reads its corpus from the disk, starts threads and reads the clock"
)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use urd_syntax::sandbox::{Answer, Config, Died, Failure, Pool, Probe, Unavailable};
use urd_syntax::{Language, Merged, NotHandled, merge, merge_path};

/// The signal of a system call the filter forbids.
const SIGSYS: i32 = 31;

fn worker() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_urd-syntax-worker"))
}

fn pool_of(workers: usize, timeout: Duration) -> Pool {
    Pool::new(Config {
        workers,
        timeout,
        program: Some(worker()),
        spares: 0,
    })
    .unwrap()
}

/// A pool that keeps `spares` fresh workers ahead for its leases.
fn pool_with_spares(workers: usize, spares: usize, timeout: Duration) -> Pool {
    Pool::new(Config {
        workers,
        timeout,
        program: Some(worker()),
        spares,
    })
    .unwrap()
}

fn pool() -> Pool {
    pool_of(2, Duration::from_secs(10))
}

const BASE: &[u8] = b"fn one() -> u32 {\n    1\n}\n";
const OURS: &[u8] = b"fn one() -> u32 {\n    1\n}\n\nfn two() -> u32 {\n    2\n}\n";
const THEIRS: &[u8] = b"fn one() -> u32 {\n    1\n}\n\nfn three() -> u32 {\n    3\n}\n";
const MERGED: &[u8] =
    b"fn one() -> u32 {\n    1\n}\n\nfn two() -> u32 {\n    2\n}\n\nfn three() -> u32 {\n    3\n}\n";

/// The answer the merge in process gives, as a pool says it.
fn in_process(merged: Merged) -> Answer {
    match merged {
        Merged::Clean(merged) => Answer::Clean(merged),
        Merged::Conflicts(_) => Answer::Conflicts,
        Merged::NotHandled(why) => Answer::NotHandled(why),
    }
}

#[test]
fn a_pool_starts_no_worker_until_a_merge_needs_one_and_then_keeps_it() {
    let pool = pool();
    assert_eq!(pool.stats().started, 0);
    assert_eq!(pool.stats().live, 0);
    // A side unchanged needs no grammar, and no worker.
    assert_eq!(
        pool.merge_path("lib.rs", BASE, BASE, THEIRS),
        Answer::Clean(THEIRS.to_vec())
    );
    assert_eq!(
        pool.merge_path("notes.txt", BASE, OURS, OURS),
        Answer::Clean(OURS.to_vec())
    );
    assert_eq!(pool.stats().started, 0);
    for _ in 0..5 {
        assert_eq!(
            pool.merge_path("lib.rs", BASE, OURS, THEIRS),
            Answer::Clean(MERGED.to_vec())
        );
    }
    let stats = pool.stats();
    assert_eq!((stats.started, stats.live, stats.merges), (1, 1, 5));
}

#[test]
fn a_worker_answers_conflicts_and_merges_not_handled() {
    let pool = pool();
    let ours = b"fn one() -> u32 {\n    2\n}\n";
    let theirs = b"fn one() -> u32 {\n    3\n}\n";
    assert_eq!(
        pool.merge_path("a.rs", BASE, ours, theirs),
        Answer::Conflicts
    );
    assert_eq!(
        pool.merge_path("a.unknown", BASE, ours, theirs),
        Answer::NotHandled(NotHandled::UnknownLanguage)
    );
    assert_eq!(
        pool.merge(Language::Rust, BASE, b"fn (", theirs),
        Answer::NotHandled(NotHandled::Unparsable(urd_syntax::Side::Ours))
    );
    let big = vec![b'x'; urd_syntax::sandbox::protocol::MAX_INPUT + 1];
    assert_eq!(
        pool.merge(Language::Rust, &big, ours, theirs),
        Answer::NotHandled(NotHandled::TooLarge)
    );
    // A header that is C, C++ or Objective-C: the candidates tried as in process.
    let base = b"int a(void);\n";
    let ours = b"int a(void);\nint b(void);\n";
    let theirs = b"int a(void);\nint c(void);\n";
    assert_eq!(
        pool.merge_path("x.h", base, ours, theirs),
        in_process(merge_path("x.h", base, ours, theirs))
    );
}

#[test]
fn every_call_a_taken_over_worker_would_try_kills_it_and_the_pool_replaces_it() {
    let pool = pool_of(1, Duration::from_secs(10));
    assert_eq!(pool.probe(Probe::Echo), Ok(42));
    let probes = [
        Probe::Open,
        Probe::Socket,
        Probe::Exec,
        Probe::Spawn,
        Probe::MapExecutable,
        Probe::WriteError,
        Probe::ReadOutput,
    ];
    for probe in probes {
        assert_eq!(
            pool.probe(probe),
            Err(Failure::Died(Died {
                code: None,
                signal: Some(SIGSYS)
            })),
            "{probe:?}"
        );
        assert_eq!(pool.probe(Probe::Echo), Ok(42), "replaced after {probe:?}");
    }
    let stats = pool.stats();
    assert_eq!(stats.died, probes.len() as u64);
    assert_eq!(stats.started, probes.len() as u64 + 1);
    assert_eq!(
        pool.merge_path("lib.rs", BASE, OURS, THEIRS),
        Answer::Clean(MERGED.to_vec())
    );
}

/// Starts a worker with `extra` arguments after the worker's, sends it `probe`, and
/// returns its answer, if it answered, and how it ended.
fn probe_alone(extra: &[&str], probe: Probe) -> (Option<u64>, std::process::ExitStatus) {
    use std::io::Write as _;
    use urd_syntax::sandbox::protocol::{
        self, Hello, MAX_ANSWER, MAX_HELLO, Reply, Request, read_frame,
    };
    let mut child = std::process::Command::new(worker())
        .arg(urd_syntax::sandbox::WORKER_ARG)
        .args(extra)
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut answers = child.stdout.take().unwrap();
    let hello = read_frame(&mut answers, MAX_HELLO).unwrap().unwrap();
    assert_eq!(protocol::decode_hello(&hello), Ok(Hello::Ready));
    let mut requests = child.stdin.take().unwrap();
    requests
        .write_all(&protocol::encode_request(&Request::Probe(probe)))
        .unwrap();
    let answer = match read_frame(&mut answers, MAX_ANSWER) {
        Ok(Some(body)) => match protocol::decode_reply(&body) {
            Ok(Reply::Probed(value)) => Some(value),
            other => panic!("{other:?}"),
        },
        _ => None,
    };
    drop(requests);
    (answer, child.wait().unwrap())
}

#[test]
fn the_filter_is_what_kills_and_the_limits_hold_behind_it() {
    use std::os::unix::process::ExitStatusExt as _;
    // With its filter logging the calls it forbids instead of killing, a worker lives
    // through the same calls: the signal came from the filter. Behind it, the limits still
    // refuse: no new descriptor, so no file and no socket, and a program run in its place
    // can't open its libraries.
    for probe in [Probe::Open, Probe::Socket] {
        let (answer, status) = probe_alone(&[], probe);
        assert_eq!((answer, status.signal()), (None, Some(SIGSYS)), "{probe:?}");
        let (answer, status) = probe_alone(&[urd_syntax::sandbox::LOG_CALLS_ARG], probe);
        assert_eq!((answer, status.code()), (Some(0), Some(0)), "{probe:?}");
    }
    let (answer, status) = probe_alone(&[], Probe::Exec);
    assert_eq!((answer, status.signal()), (None, Some(SIGSYS)));
    // The program runs and fails, or there is no `/bin/true` and the call returns.
    let (_, status) = probe_alone(&[urd_syntax::sandbox::LOG_CALLS_ARG], Probe::Exec);
    assert_ne!(status.signal(), Some(SIGSYS));
}

#[test]
fn a_worker_past_its_time_is_killed_and_replaced() {
    let pool = pool_of(1, Duration::from_millis(300));
    assert_eq!(pool.probe(Probe::Echo), Ok(42));
    let start = Instant::now();
    assert_eq!(pool.probe(Probe::Spin), Err(Failure::TimedOut));
    let took = start.elapsed();
    assert!(took >= Duration::from_millis(300), "{took:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_eq!(pool.stats().timed_out, 1);
    assert_eq!(pool.probe(Probe::Echo), Ok(42));
}

#[test]
fn a_worker_may_not_map_more_than_its_address_space() {
    let pool = pool_of(1, Duration::from_secs(10));
    assert_eq!(pool.probe(Probe::TryAllocate(128 << 20)), Ok(1));
    assert_eq!(pool.probe(Probe::TryAllocate(2 << 30)), Ok(0));
    // An allocation that fails ends the worker.
    assert!(matches!(
        pool.probe(Probe::Allocate(2 << 30)),
        Err(Failure::Died(_))
    ));
    assert_eq!(pool.probe(Probe::Echo), Ok(42));
}

#[test]
fn a_worker_that_ends_mid_answer_or_answers_garbage_is_replaced() {
    let pool = pool_of(1, Duration::from_secs(10));
    for probe in [Probe::Exit, Probe::HalfAnswer] {
        assert_eq!(
            pool.probe(probe),
            Err(Failure::Died(Died {
                code: Some(9),
                signal: None
            })),
            "{probe:?}"
        );
        assert_eq!(pool.probe(Probe::Echo), Ok(42));
    }
    assert_eq!(pool.probe(Probe::Garbage), Err(Failure::Garbage));
    assert_eq!(pool.probe(Probe::Echo), Ok(42));
    let stats = pool.stats();
    assert_eq!((stats.died, stats.garbage, stats.started), (2, 1, 4));
}

#[test]
fn concurrent_requests_share_at_most_the_bound_of_workers() {
    let pool = pool_of(2, Duration::from_secs(30));
    std::thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| {
                for _ in 0..4 {
                    assert_eq!(
                        pool.merge_path("lib.rs", BASE, OURS, THEIRS),
                        Answer::Clean(MERGED.to_vec())
                    );
                }
            });
        }
    });
    let stats = pool.stats();
    assert_eq!(stats.merges, 24);
    assert!(stats.started <= 2, "{stats:?}");
    assert!(stats.live <= 2, "{stats:?}");
}

#[test]
fn a_worker_that_crashes_mid_request_fails_that_request_alone() {
    let pool = pool_of(2, Duration::from_secs(30));
    std::thread::scope(|scope| {
        let crashing = scope.spawn(|| {
            for _ in 0..5 {
                assert!(matches!(pool.probe(Probe::Exit), Err(Failure::Died(_))));
            }
        });
        for _ in 0..10 {
            assert_eq!(
                pool.merge_path("lib.rs", BASE, OURS, THEIRS),
                Answer::Clean(MERGED.to_vec())
            );
        }
        crashing.join().unwrap();
    });
    assert_eq!(pool.stats().died, 5);
}

#[test]
fn a_program_that_is_no_worker_makes_the_pool_unavailable() {
    let echo = Pool::new(Config {
        program: Some(PathBuf::from("/bin/echo")),
        ..Config::default()
    })
    .unwrap();
    assert_eq!(echo.check(), Err(Unavailable::NotAWorker));
    assert_eq!(
        echo.merge_path("lib.rs", BASE, OURS, THEIRS),
        Answer::Failed(Failure::Unavailable(Unavailable::NotAWorker))
    );
    assert_eq!(echo.unavailable(), Some(Unavailable::NotAWorker));
    // Tried once: a pool that can't run workers stops starting them.
    assert_eq!(echo.stats().started, 1);

    let missing = Pool::new(Config {
        program: Some(PathBuf::from("/nonexistent/urd")),
        ..Config::default()
    })
    .unwrap();
    assert_eq!(
        missing.check(),
        Err(Unavailable::Program(std::io::ErrorKind::NotFound))
    );
    assert_eq!(pool().check(), Ok(()));
}

#[test]
fn the_pool_is_the_syntax_step_of_a_ladder() {
    let pool = pool();
    let ladder = urd_text::Ladder {
        syntax: Some(&pool),
        ..urd_text::Ladder::default()
    };
    let resolution = ladder.resolve("src/lib.rs", BASE, OURS, THEIRS).unwrap();
    assert_eq!(resolution.content().as_deref(), Some(MERGED));
}

/// The three versions of each case of `tests/corpus`, by language.
fn corpus() -> Vec<(Language, String, [Vec<u8>; 3])> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
    let mut cases = Vec::new();
    for &language in Language::ALL {
        let Ok(entries) = std::fs::read_dir(dir.join(language.name())) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries.map(|entry| entry.unwrap().path()).collect();
        paths.sort();
        for path in paths {
            let text = std::fs::read(&path).unwrap();
            let mut sections: Vec<(String, Vec<u8>)> = Vec::new();
            for line in text.split_inclusive(|&byte| byte == b'\n') {
                if let Some(header) = line.strip_prefix(b"@@@") {
                    let header = String::from_utf8_lossy(header).trim().to_owned();
                    sections.push((header, Vec::new()));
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
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            cases.push((language, name, [take("base"), take("ours"), take("theirs")]));
        }
    }
    cases
}

#[test]
fn the_corpus_merges_in_workers_as_in_process() {
    let pool = pool_of(4, Duration::from_secs(30));
    let cases = corpus();
    assert!(cases.len() > 300, "{} cases", cases.len());
    let mut differ = Vec::new();
    for (language, name, [base, ours, theirs]) in &cases {
        for (ours, theirs) in [(ours, theirs), (theirs, ours)] {
            let expected = in_process(merge(*language, base, ours, theirs));
            let got = pool.merge(*language, base, ours, theirs);
            if got != expected {
                differ.push(format!(
                    "{}/{name}: {got:?} in a worker, {expected:?} in process",
                    language.name()
                ));
            }
        }
    }
    assert!(differ.is_empty(), "{}", differ.join("\n"));
    let stats = pool.stats();
    assert_eq!((stats.died, stats.timed_out, stats.garbage), (0, 0, 0));
}

#[test]
fn a_lease_takes_a_fresh_worker_for_its_merges_and_retires_it_when_dropped() {
    let pool = pool();
    let lease = pool.checkout();
    // A side unchanged needs no worker.
    assert_eq!(
        lease.merge_path("lib.rs", BASE, BASE, THEIRS),
        Answer::Clean(THEIRS.to_vec())
    );
    assert_eq!(pool.stats().started, 0);
    for _ in 0..3 {
        assert_eq!(
            lease.merge_path("lib.rs", BASE, OURS, THEIRS),
            Answer::Clean(MERGED.to_vec())
        );
    }
    let stats = pool.stats();
    assert_eq!((stats.started, stats.leases, stats.live), (1, 1, 1));
    drop(lease);
    let stats = pool.stats();
    assert_eq!((stats.retired, stats.live), (1, 0));
    // The next lease has a worker of its own.
    let lease = pool.checkout();
    assert_eq!(
        lease.merge_path("lib.rs", BASE, OURS, THEIRS),
        Answer::Clean(MERGED.to_vec())
    );
    drop(lease);
    let stats = pool.stats();
    assert_eq!(
        (stats.started, stats.leases, stats.retired, stats.reused),
        (2, 2, 2, 0)
    );
    // A lease that merged nothing took no worker.
    drop(pool.checkout());
    assert_eq!(pool.stats().leases, 2);
}

#[test]
fn spares_are_started_ahead_and_a_lease_takes_one() {
    let pool = pool_with_spares(4, 2, Duration::from_secs(10));
    pool.prepare();
    let stats = pool.stats();
    assert_eq!((stats.started, stats.live), (2, 2));
    assert!(stats.start_time > Duration::ZERO);
    let lease = pool.checkout();
    assert_eq!(
        lease.merge_path("lib.rs", BASE, OURS, THEIRS),
        Answer::Clean(MERGED.to_vec())
    );
    drop(lease);
    // Taken and retired, a spare is replaced.
    pool.prepare();
    let stats = pool.stats();
    assert_eq!(
        (
            stats.leases,
            stats.retired,
            stats.started,
            stats.live,
            stats.reused
        ),
        (1, 1, 3, 2, 0)
    );
    // Spares serve leases alone: a request of a shared pool starts a worker of its own.
    assert_eq!(
        pool.merge_path("lib.rs", BASE, OURS, THEIRS),
        Answer::Clean(MERGED.to_vec())
    );
    assert_eq!(pool.stats().started, 4);
}

#[test]
fn spares_that_fail_to_start_are_not_started_again_and_again_nor_by_a_lease_that_merges_nothing() {
    // A program that ends at once, never saying it is ready.
    let pool = Pool::new(Config {
        workers: 4,
        timeout: Duration::from_secs(10),
        program: Some(PathBuf::from("/bin/true")),
        spares: 2,
    })
    .unwrap();
    pool.prepare();
    let failed = pool.stats().start_failed;
    assert!((1..=2).contains(&failed), "{:?}", pool.stats());
    // A lease that merges nothing starts none either, and one that needs a worker tries
    // once, then the merge by lines goes on.
    drop(pool.checkout());
    assert_eq!(pool.stats().start_failed, failed);
    let lease = pool.checkout();
    assert!(matches!(
        lease.merge_path("lib.rs", BASE, OURS, THEIRS),
        Answer::Failed(_)
    ));
    drop(lease);
    std::thread::sleep(Duration::from_millis(200));
    let stats = pool.stats();
    assert!(stats.start_failed <= failed + 2, "{stats:?}");
    assert_eq!(stats.live, 0, "{stats:?}");
}

#[test]
fn a_worker_that_fails_in_a_lease_is_replaced_by_a_fresh_one_for_the_next_file() {
    let pool = pool();
    let lease = pool.checkout();
    assert_eq!(lease.probe(Probe::Echo), Ok(42));
    assert!(matches!(lease.probe(Probe::Exit), Err(Failure::Died(_))));
    assert_eq!(lease.probe(Probe::Garbage), Err(Failure::Garbage));
    assert_eq!(
        lease.merge_path("lib.rs", BASE, OURS, THEIRS),
        Answer::Clean(MERGED.to_vec())
    );
    drop(lease);
    let stats = pool.stats();
    assert_eq!(
        (
            stats.started,
            stats.died,
            stats.garbage,
            stats.retired,
            stats.live
        ),
        (3, 1, 1, 1, 0)
    );
}

#[test]
fn a_lease_never_takes_a_worker_that_served_another() {
    let pool = pool_of(1, Duration::from_secs(10));
    assert_eq!(
        pool.merge_path("lib.rs", BASE, OURS, THEIRS),
        Answer::Clean(MERGED.to_vec())
    );
    assert_eq!(pool.stats().live, 1);
    // The worker that served the request waits, idle, in the one place: the lease retires
    // it and starts its own.
    let lease = pool.checkout();
    assert_eq!(
        lease.merge_path("lib.rs", BASE, OURS, THEIRS),
        Answer::Clean(MERGED.to_vec())
    );
    let stats = pool.stats();
    assert_eq!((stats.started, stats.live, stats.reused), (2, 1, 0));
    drop(lease);
}

#[test]
fn a_lease_waits_for_a_place_at_most_its_time() {
    let pool = pool_of(1, Duration::from_millis(300));
    let first = pool.checkout();
    assert_eq!(
        first.merge_path("lib.rs", BASE, OURS, THEIRS),
        Answer::Clean(MERGED.to_vec())
    );
    let second = pool.checkout();
    let start = Instant::now();
    assert!(matches!(
        second.merge_path("lib.rs", BASE, OURS, THEIRS),
        Answer::Failed(Failure::Start(_))
    ));
    assert!(start.elapsed() >= Duration::from_millis(300));
    drop(first);
    assert_eq!(
        second.merge_path("lib.rs", BASE, OURS, THEIRS),
        Answer::Clean(MERGED.to_vec())
    );
}

#[test]
fn a_lease_is_the_syntax_step_of_a_ladder() {
    let pool = pool();
    let lease = pool.checkout();
    let ladder = urd_text::Ladder {
        syntax: Some(&lease),
        ..urd_text::Ladder::default()
    };
    let resolution = ladder.resolve("src/lib.rs", BASE, OURS, THEIRS).unwrap();
    assert_eq!(resolution.content().as_deref(), Some(MERGED));
}
