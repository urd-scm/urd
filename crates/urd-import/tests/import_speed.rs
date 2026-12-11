//! The import of a whole repository, timed, beside git's own round trip through a stream:
//! printed, not asserted, since a machine shared with other work gives times that vary.
//!
//! They read the repository `URD_IMPORT_BENCH_REPO` names, which they never write to, and
//! are skipped without it. What they make goes under the build's folder for tests
//! (`CARGO_TARGET_TMPDIR`, `import-bench/`). Run them in a release build, one at a time:
//!
//! ```sh
//! URD_IMPORT_BENCH_REPO=/path/to/git.git \
//!   cargo test --release -p urd-import --test import_speed -- --ignored --nocapture \
//!   --test-threads 1 git_round_trip
//! ```
//!
//! - `git_round_trip`: `git fast-export --all --signed-tags=verbatim --reencode=no
//!   --tag-of-filtered-object=drop | git fast-import` into a new bare repository, then `git
//!   rev-list --all`;
//! - `a_whole_import`: every branch and tag imported into a new repository of `urd-local`
//!   (kept, as the reference of the next), with the time and bytes of each stage, what was
//!   held, the peak memory of the process and its memory every ten seconds, and the sizes of
//!   both repositories; `URD_IMPORT_READERS` readers (4 by default);
//! - `the_same_import_again`: the import run again on that repository, finished;
//! - `an_import_killed_then_run_again`: an import in a process of its own, killed after
//!   `URD_IMPORT_KILL_AFTER` seconds (else a time drawn from the clock, up to ten minutes),
//!   then run again to its end: its ids, map and references are compared with those of the
//!   whole import, and the changesets put twice counted.
//!
//! Every import here is watched: one that makes no progress for `URD_IMPORT_WATCH_SECS`
//! seconds (120 by default) prints what each of its stages waits on, its readers, and what
//! the repository's barrier, store of objects and metadata store are doing; then the
//! store's again every minute, until the import goes on, or for
//! `URD_IMPORT_STALL_EXIT_SECS` seconds (600 by default), after which the process ends
//! with a failure.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a measurement may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a measurement of real processes on the real clock and a real disk"
)]
#![allow(
    clippy::cast_precision_loss,
    reason = "counts and sizes shown as rates"
)]

mod imports;
mod support;

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use urd_engine::Engine;
use urd_env::RealEnv;
use urd_import::config::Config;
use urd_import::git::GitRepository;
use urd_import::names::propose;
use urd_import::pipeline::{Import, Report, Stage, Watch, import};
use urd_import::source::Repository as _;
use urd_local::{Local, Options};

use imports::probe::{Probe, Seen};
use imports::{End, end_state, source};

/// The repository to read, if one is named.
fn repository() -> Option<PathBuf> {
    let repo = std::env::var_os("URD_IMPORT_BENCH_REPO").map(PathBuf::from);
    if repo.is_none() {
        eprintln!("URD_IMPORT_BENCH_REPO is not set: nothing to measure");
    }
    repo
}

/// Where the measurements make what they make.
fn work() -> PathBuf {
    let work = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("import-bench");
    std::fs::create_dir_all(&work).unwrap();
    work
}

/// Git, with nothing of the machine's configuration.
fn git() -> Command {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            git.env_remove(name);
        }
    }
    git.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("LC_ALL", "C");
    git
}

/// The load of the machine, as the system gives it.
fn load() -> String {
    std::fs::read_to_string("/proc/loadavg").map_or_else(
        |_| "unknown".to_owned(),
        |load| {
            load.split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ")
        },
    )
}

/// A line of `/proc/self/status`, in MiB.
fn memory(field: &str) -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with(field))?;
    let kib: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib / 1024.0)
}

/// The bytes of the files under `path`.
fn size(path: &Path) -> u64 {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if !metadata.is_dir() {
        return metadata.len();
    }
    std::fs::read_dir(path)
        .unwrap()
        .map(|entry| size(&entry.unwrap().path()))
        .sum()
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1 << 20)
}

/// Removes `path` if it is there.
fn clear(path: &Path) {
    if path.exists() {
        std::fs::remove_dir_all(path).unwrap();
    }
}

/// How long an import may make no progress before its watchdog says what it waits on and
/// the measurement stops: `URD_IMPORT_WATCH_SECS` seconds, 120 by default.
fn watch_after() -> Duration {
    let seconds = std::env::var("URD_IMPORT_WATCH_SECS")
        .ok()
        .and_then(|seconds| seconds.parse().ok())
        .unwrap_or(120);
    Duration::from_secs(seconds)
}

/// Once a stop of the import is told: prints what the store does every minute, says if the
/// import goes on, and if it is still stopped after `URD_IMPORT_STALL_EXIT_SECS` seconds
/// (600 by default), ends the process with a failure: a measurement that stopped is a
/// failed one, and what it waited on is all it gives.
fn after_a_stop(local: &Local<RealEnv>, seen: &Mutex<Seen>) {
    let exit_after = Duration::from_secs(
        std::env::var("URD_IMPORT_STALL_EXIT_SECS")
            .ok()
            .and_then(|seconds| seconds.parse().ok())
            .unwrap_or(600),
    );
    let puts = || seen.lock().unwrap().puts.len();
    let (start, at_stop) = (Instant::now(), puts());
    loop {
        std::thread::sleep(Duration::from_secs(60));
        let still = start.elapsed().as_secs_f64();
        if puts() != at_stop {
            eprintln!(
                "  the import went on, {still:.0} s after its stop was told; the store: {}",
                local.activity()
            );
            return;
        }
        eprintln!(
            "  still stopped, {still:.0} s after; load {}; the store: {}",
            load(),
            local.activity()
        );
        if start.elapsed() >= exit_after {
            std::process::exit(3);
        }
    }
}

/// Prints the stages, what was held and what became of the commits of `report`.
fn print_report(report: &Report) {
    let stage = |name: &str, stage: &Stage| {
        println!(
            "  {name:<9} {:>10.1} s {:>9} things {:>10.1} MiB",
            stage.time.as_secs_f64(),
            stage.count,
            mib(stage.bytes)
        );
    };
    let stages = &report.stages;
    println!(
        "  total     {:>10.1} s, {} readers, batches of {}, {} batches",
        stages.total.as_secs_f64(),
        report.readers,
        report.batch,
        report.batches
    );
    stage("walk", &stages.walk);
    stage("read", &stages.read);
    stage("lookup", &stages.lookup);
    stage("convert", &stages.convert);
    stage("upload", &stages.upload);
    stage("put", &stages.put);
    stage("verify", &stages.verify);
    stage("map", &stages.map);
    stage("barriers", &stages.barriers);
    stage("refs", &stages.refs);
    println!("  commits: {:?}", report.commits);
    println!("  held at most: {:?}", report.held);
    let refused = report
        .refs
        .iter()
        .filter(|done| matches!(done.outcome, urd_import::pipeline::RefOutcome::Refused(_)))
        .count();
    let tags_refused: Vec<String> = report
        .tags
        .iter()
        .filter(|done| matches!(done.outcome, urd_import::pipeline::TagOutcome::Refused(_)))
        .map(|done| format!("{}: {:?}", done.name, done.outcome))
        .collect();
    println!(
        "  refs: {} ({refused} refused); tags: {} ({} refused: {tags_refused:?})",
        report.refs.len(),
        report.tags.len(),
        tags_refused.len()
    );
    println!(
        "  not verifiable: {}, not verified: {}",
        report.not_verifiable.len(),
        report.not_verified.len()
    );
}

/// Imports `repo` into the repository of `urd-local` at `dir`, made if it is not there,
/// through a probe that calls `on_put` after each put; gives the report.
async fn import_into(
    dir: &Path,
    repo: &Path,
    seen: Arc<Mutex<Seen>>,
    on_put: Option<Arc<dyn Fn(usize) + Send + Sync>>,
) -> Report {
    let env = RealEnv::new();
    let options = Options::default().with_defer(true);
    let local = match Local::open(env.clone(), dir, options.clone()).await {
        Ok(local) => local,
        Err(_) => Local::init(env.clone(), dir, options).await.unwrap(),
    };
    let (engine, _) = Engine::init(env.clone(), local.clone(), local.meta().clone())
        .await
        .unwrap();
    let mut api = Probe::new(engine, Arc::clone(&seen));
    api.on_put = on_put;
    let git = GitRepository::open(repo).unwrap();
    let proposal = propose(&git.references().unwrap(), &git.head().unwrap());
    let readers = std::env::var("URD_IMPORT_READERS")
        .ok()
        .and_then(|readers| readers.parse().ok())
        .unwrap_or(4);
    let barrier = {
        let local = local.clone();
        move || {
            let local = local.clone();
            async move { local.barrier().await }
        }
    };
    let watch = {
        let (local, seen) = (local.clone(), Arc::clone(&seen));
        Watch::new(watch_after(), move |stall| {
            eprintln!("{stall}\n  the store: {}", local.activity());
            let (local, seen) = (local.clone(), Arc::clone(&seen));
            std::thread::spawn(move || after_a_stop(&local, &seen));
        })
    };
    let report = import(
        &env,
        git,
        &api,
        barrier,
        Import::new(source(), Config::default())
            .with_proposal(&proposal)
            .with_readers(readers)
            .with_watch(watch),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    local.close().await.unwrap();
    report
}

/// The end state of the repository at `dir` for every commit the references of `repo`
/// reach.
async fn end_of(dir: &Path, repo: &Path) -> End {
    let env = RealEnv::new();
    let local = Local::open(env.clone(), dir, Options::default())
        .await
        .unwrap();
    let (engine, _) = Engine::init(env, local.clone(), local.meta().clone())
        .await
        .unwrap();
    let git = GitRepository::open(repo).unwrap();
    let proposal = propose(&git.references().unwrap(), &git.head().unwrap());
    let reach: Vec<_> = proposal
        .refs
        .iter()
        .chain(&proposal.tags)
        .map(|named| named.reference.target)
        .collect();
    let commits: Vec<_> = git
        .commits(&reach, &[])
        .unwrap()
        .map(|commit| commit.unwrap().id)
        .collect();
    let end = end_state(&engine, &source(), &commits).await;
    local.close().await.unwrap();
    end
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn git_round_trip() {
    let Some(repo) = repository() else { return };
    let dest = work().join("fast-import.git");
    clear(&dest);
    let init = git()
        .args(["init", "-q", "--bare"])
        .arg(&dest)
        .status()
        .unwrap();
    assert!(init.success());
    println!("git round trip, load before {}", load());
    let start = Instant::now();
    let mut export = git()
        .env("GIT_DIR", &repo)
        // A tag of a tree, as git.git has, stops the export at its end without the last
        // option, which drops such tags.
        .args([
            "fast-export",
            "--all",
            "--signed-tags=verbatim",
            "--reencode=no",
            "--tag-of-filtered-object=drop",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stream = export.stdout.take().unwrap();
    let import = git()
        .env("GIT_DIR", &dest)
        .args(["fast-import", "--quiet"])
        .stdin(stream)
        .status()
        .unwrap();
    assert!(export.wait().unwrap().success());
    assert!(import.success());
    let took = start.elapsed();
    println!(
        "  fast-export | fast-import: {:.1} s, load after {}; the repository made: {:.1} MiB",
        took.as_secs_f64(),
        load(),
        mib(size(&dest))
    );
    let start = Instant::now();
    let listed = git()
        .env("GIT_DIR", &repo)
        .args(["rev-list", "--all"])
        .output()
        .unwrap();
    assert!(listed.status.success());
    println!(
        "  rev-list --all: {:.2} s, {} commits; the repository read: {:.1} MiB",
        start.elapsed().as_secs_f64(),
        String::from_utf8_lossy(&listed.stdout).lines().count(),
        mib(size(&repo))
    );
    clear(&dest);
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_whole_import() {
    let Some(repo) = repository() else { return };
    let dir = work().join("urd-whole");
    clear(&dir);
    println!("a whole import, load before {}", load());
    let done = Arc::new(AtomicBool::new(false));
    let seen = Arc::new(Mutex::new(Seen::default()));
    let watcher = {
        let (done, seen) = (Arc::clone(&done), Arc::clone(&seen));
        std::thread::spawn(move || {
            let start = Instant::now();
            while !done.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(10));
                let put = seen.lock().unwrap().puts.len();
                println!(
                    "  at {:>5} s: {:>7.0} MiB held, {put} changesets put, load {}",
                    start.elapsed().as_secs(),
                    memory("VmRSS:").unwrap_or(0.0),
                    load()
                );
            }
        })
    };
    let report = runtime().block_on(import_into(&dir, &repo, seen, None));
    done.store(true, Ordering::Relaxed);
    watcher.join().unwrap();
    println!("  load after {}", load());
    print_report(&report);
    println!(
        "  peak memory {:.0} MiB; the store {:.1} MiB, git's packed repository {:.1} MiB",
        memory("VmHWM:").unwrap_or(0.0),
        mib(size(&dir)),
        mib(size(&repo))
    );
}

#[test]
#[ignore = "a measurement, run by hand in release, after `a_whole_import`"]
fn the_same_import_again() {
    let Some(repo) = repository() else { return };
    let dir = work().join("urd-whole");
    assert!(dir.exists(), "run a_whole_import first");
    println!("the same import again, load before {}", load());
    let report = runtime().block_on(import_into(
        &dir,
        &repo,
        Arc::new(Mutex::new(Seen::default())),
        None,
    ));
    println!("  load after {}", load());
    print_report(&report);
}

/// The import an import killed runs, in a process of its own: it prints the changesets put
/// so far after each put.
#[test]
#[ignore = "run by `an_import_killed_then_run_again` in a process of its own"]
fn import_child() {
    let Some(dir) = std::env::var_os("URD_IMPORT_CHILD_DIR").map(PathBuf::from) else {
        return;
    };
    let repo = repository().unwrap();
    let on_put: Arc<dyn Fn(usize) + Send + Sync> = Arc::new(|count| {
        let mut out = std::io::stdout().lock();
        writeln!(out, "put {count}").unwrap();
        out.flush().unwrap();
    });
    runtime().block_on(import_into(
        &dir,
        &repo,
        Arc::new(Mutex::new(Seen::default())),
        Some(on_put),
    ));
}

#[test]
#[ignore = "a measurement, run by hand in release, after `a_whole_import`"]
fn an_import_killed_then_run_again() {
    let Some(repo) = repository() else { return };
    let whole = work().join("urd-whole");
    assert!(whole.exists(), "run a_whole_import first");
    let dir = work().join("urd-killed");
    clear(&dir);
    let after = std::env::var("URD_IMPORT_KILL_AFTER")
        .ok()
        .and_then(|after| after.parse().ok())
        .unwrap_or_else(|| {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos();
            10 + u64::from(nanos) % 590
        });
    println!("an import killed after {after} s, load before {}", load());
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "import_child",
            "--ignored",
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env("URD_IMPORT_CHILD_DIR", &dir)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let put = Arc::new(AtomicUsize::new(0));
    let reader = {
        let put = Arc::clone(&put);
        let out = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                if let Some(count) = line.strip_prefix("put ") {
                    put.store(count.parse().unwrap(), Ordering::SeqCst);
                }
            }
        })
    };
    std::thread::sleep(Duration::from_secs(after));
    child.kill().unwrap();
    child.wait().unwrap();
    reader.join().unwrap();
    let put_before = put.load(Ordering::SeqCst);
    let runtime = runtime();
    let mapped_before = runtime
        .block_on(end_of(&dir, &repo))
        .map
        .iter()
        .filter(|(_, changeset)| changeset.is_some())
        .count();
    println!("  killed: {put_before} changesets put, {mapped_before} commits mapped and durable");
    let start = Instant::now();
    let report = runtime.block_on(import_into(
        &dir,
        &repo,
        Arc::new(Mutex::new(Seen::default())),
        None,
    ));
    println!(
        "  run again: {:.1} s, {} imported, {} skipped; changesets put twice: {}",
        start.elapsed().as_secs_f64(),
        report.commits.imported,
        report.commits.skipped,
        put_before.saturating_sub(mapped_before)
    );
    print_report(&report);
    let (killed, whole) = (
        runtime.block_on(end_of(&dir, &repo)),
        runtime.block_on(end_of(&whole, &repo)),
    );
    assert_eq!(killed.map, whole.map, "the same map");
    assert_eq!(killed.refs, whole.refs, "the same refs");
    assert_eq!(killed.tags, whole.tags, "the same tags");
    println!("  the same ids, map, refs and tags as the whole import");
    assert!(
        put_before.saturating_sub(mapped_before) <= report.batch,
        "more than a batch put twice"
    );
}
