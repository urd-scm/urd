//! The import of a whole repository, timed, beside git's own round trip through a stream:
//! printed, not asserted, since a machine shared with other work gives times that vary.
//!
//! They read the repository `URD_IMPORT_BENCH_REPO` names, which they never write to, and
//! are skipped without it. What they make goes under the build's folder for tests
//! (`CARGO_TARGET_TMPDIR`, `import-bench/`). Run them in a release build, one at a time:
//!
//! ```sh
//! URD_IMPORT_BENCH_REPO=/path/to/git.git \
//!   cargo test --release -p urd-import --test it -- --ignored --nocapture \
//!   --test-threads 1 import_speed::git_round_trip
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
//!   whole import, and the changesets put twice counted;
//! - `blocking_round_trips_of_a_whole_import`: every branch and tag imported into a new
//!   repository, in a world that counts its blocking works: each is a round trip to a
//!   thread that may wait for the disk or for git. They are printed by the call of the
//!   repository that made them (`put_changesets`, `git_tree`, …; `none` for what no call
//!   made: the readers of git, and the stores' own tasks) and by what ran (the function the
//!   work was made in), in all and per commit imported.
//!
//! One reads the repository of Urd that `URD_IMPORT_BENCH_STORE` names (the directory that
//! holds its `objects` and its `meta`: `.urd/store` as `urd` makes it), and leaves it as it
//! is:
//!
//! - `the_records_of_a_repository_by_kind`: every key of its metadata store, grouped by
//!   kind (the parts of the key before the first that is an id or a name of its own: `map/`,
//!   `once/derived/graph/…/`), with the count, the bytes of the keys and of the values, and
//!   the bytes per changeset indexed; and the sizes of the metadata store's file and of the
//!   segments.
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

use crate::imports;

use std::collections::BTreeMap;
use std::future::Future;
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use urd_engine::Engine;
use urd_env::{Boot, Env, RealEnv};
use urd_import::config::Config;
use urd_import::git::GitRepository;
use urd_import::names::propose;
use urd_import::pipeline::{Import, Report, Stage, Watch, import};
use urd_import::source::Repository as _;
use urd_local::{Local, Options};
use urd_meta::{KeyRange, MetaBackend as _};

use imports::probe::{CALL, Probe, Seen};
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
fn after_a_stop<E: Env>(local: &Local<E>, seen: &Mutex<Seen>) {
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
    import_in(RealEnv::new(), dir, repo, seen, on_put).await
}

/// [`import_into`], in the world `env`.
async fn import_in<E: Env>(
    env: E,
    dir: &Path,
    repo: &Path,
    seen: Arc<Mutex<Seen>>,
    on_put: Option<Arc<dyn Fn(usize) + Send + Sync>>,
) -> Report {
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
        let mut out = io::stdout().lock();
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

/// The name the test harness knows the test `name` of this file by: its path in the test
/// program, whose modules the files are.
fn test_path(name: &str) -> String {
    let module = module_path!()
        .split_once("::")
        .map_or("", |(_, module)| module);
    format!("{module}::{name}")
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
            let nanos = SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos();
            10 + u64::from(nanos) % 590
        });
    println!("an import killed after {after} s, load before {}", load());
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &test_path("import_child"),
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

/// The blocking works counted, by the call of the repository that made each and by the
/// function each was made in.
type Works = BTreeMap<(&'static str, &'static str), u64>;

/// The world of a real disk, counting the blocking works it runs: each is a round trip to a
/// thread that may wait for the disk or for git.
#[derive(Clone)]
struct Counted {
    real: RealEnv,
    works: Arc<Mutex<Works>>,
}

impl Env for Counted {
    type Fs = <RealEnv as Env>::Fs;
    type Net = <RealEnv as Env>::Net;

    fn now(&self) -> SystemTime {
        self.real.now()
    }

    fn fill_random(&self, buf: &mut [u8]) -> io::Result<()> {
        self.real.fill_random(buf)
    }

    fn fs(&self) -> &Self::Fs {
        self.real.fs()
    }

    fn net(&self) -> &Self::Net {
        self.real.net()
    }

    fn boot(&self) -> io::Result<Boot> {
        self.real.boot()
    }

    fn blocking<T, F>(&self, work: F) -> impl Future<Output = T> + Send
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let call = CALL.try_with(|call| *call).unwrap_or("none");
        *self
            .works
            .lock()
            .unwrap()
            .entry((call, std::any::type_name::<F>()))
            .or_default() += 1;
        self.real.blocking(work)
    }
}

/// The name of a function as `type_name` gives a closure made in it, shorter: without the
/// arguments of generic types and without the closures' own parts, so that the works of one
/// function in two worlds or of two types count together.
fn function(name: &str) -> String {
    let mut short = String::new();
    // For each `<` open: whether it was kept (it opens `<impl …>`) or opens arguments,
    // which are left out with all they hold.
    let mut open: Vec<bool> = Vec::new();
    let mut skipped = 0_usize;
    let mut previous = ' ';
    for char in name.chars() {
        match char {
            '<' => {
                let arguments = skipped > 0 || previous.is_alphanumeric() || previous == '_';
                open.push(!arguments);
                if arguments {
                    skipped += 1;
                } else {
                    short.push(char);
                }
            }
            // The arrow of a function's type closes nothing.
            '>' if previous == '-' => {
                if skipped == 0 {
                    short.push(char);
                }
            }
            '>' => match open.pop() {
                Some(false) => skipped -= 1,
                _ => short.push(char),
            },
            _ if skipped == 0 => short.push(char),
            _ => {}
        }
        previous = char;
    }
    short.replace("::{{closure}}", "")
}

#[test]
fn a_function_is_named_without_arguments_or_closures() {
    assert_eq!(
        function(
            "urd_meta::local::<impl urd_meta::MetaBackend for urd_meta::local::LocalMeta<a::B<C>>>\
             ::get_many::{{closure}}::{{closure}}"
        ),
        "urd_meta::local::<impl urd_meta::MetaBackend for urd_meta::local::LocalMeta>::get_many"
    );
    assert_eq!(function("a::f<fn(u8) -> u8, Vec<u8>>::{{closure}}"), "a::f");
}

#[test]
#[ignore = "a count on a real disk, run by hand in release"]
fn blocking_round_trips_of_a_whole_import() {
    let Some(repo) = repository() else { return };
    let dir = work().join("urd-counted");
    clear(&dir);
    let env = Counted {
        real: RealEnv::new(),
        works: Arc::default(),
    };
    println!(
        "blocking round trips of a whole import, load before {}",
        load()
    );
    let report = runtime().block_on(import_in(
        env.clone(),
        &dir,
        &repo,
        Arc::new(Mutex::new(Seen::default())),
        None,
    ));
    println!("  load after {}", load());
    print_report(&report);
    let commits = report.commits.imported.max(1) as f64;
    let mut calls: BTreeMap<&str, u64> = BTreeMap::new();
    let mut works: BTreeMap<(&str, String), u64> = BTreeMap::new();
    for (&(call, work), &count) in env.works.lock().unwrap().iter() {
        *calls.entry(call).or_default() += count;
        *works.entry((call, function(work))).or_default() += count;
    }
    let total: u64 = calls.values().sum();
    println!(
        "  {total} blocking works, {:.2} per commit imported ({} commits)",
        total as f64 / commits,
        report.commits.imported
    );
    println!("| call | work | count | per commit |");
    println!("|---|---|---|---|");
    let mut calls: Vec<(&str, u64)> = calls.into_iter().collect();
    calls.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
    for (call, count) in calls {
        println!(
            "| `{call}` | all | {count} | {:.2} |",
            count as f64 / commits
        );
        let mut rows: Vec<(&String, u64)> = works
            .iter()
            .filter(|((of, _), _)| *of == call)
            .map(|((_, work), &count)| (work, count))
            .collect();
        rows.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
        for (work, count) in rows {
            println!("| | `{work}` | {count} | {:.2} |", count as f64 / commits);
        }
    }
    clear(&dir);
}

/// The kind of the key `key` of a metadata store: its parts before the first that is not a
/// short word, and never its last, which names the entry itself.
fn kind(key: &[u8]) -> String {
    let parts: Vec<&[u8]> = key.split(|&byte| byte == b'/').collect();
    let mut kind = String::new();
    for part in &parts[..parts.len().saturating_sub(1)] {
        let word = !part.is_empty()
            && part.len() <= 20
            && part.iter().all(|&byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_.".contains(&byte)
            });
        if !word {
            break;
        }
        kind.push_str(std::str::from_utf8(part).unwrap());
        kind.push('/');
    }
    kind
}

/// The kinds of `kinds` (keys, bytes of keys, bytes of values) with each kind that an
/// ancestor kind outnumbers a hundred times counted in that ancestor: an id whose bytes
/// hold a `/` after a few letters makes a kind of its own by chance.
fn merged(mut kinds: BTreeMap<String, (u64, u64, u64)>) -> BTreeMap<String, (u64, u64, u64)> {
    let mut names: Vec<String> = kinds.keys().cloned().collect();
    names.sort_by_key(|name| std::cmp::Reverse(name.matches('/').count()));
    for name in names {
        let count = kinds[&name].0;
        let ancestor = kinds
            .iter()
            .filter(|(other, _)| other.len() < name.len() && name.starts_with(other.as_str()))
            .max_by_key(|(_, row)| row.0)
            .map(|(other, row)| (other.clone(), row.0));
        if let Some((ancestor, most)) = ancestor
            && most >= 100 * count
        {
            let (count, keys, values) = kinds.remove(&name).unwrap();
            let row = kinds.get_mut(&ancestor).unwrap();
            *row = (row.0 + count, row.1 + keys, row.2 + values);
        }
    }
    kinds
}

#[test]
fn a_kind_outnumbered_by_an_ancestor_counts_in_it() {
    let kinds = BTreeMap::from([
        ("objects/".to_owned(), (1000, 10, 20)),
        ("objects/od/".to_owned(), (9, 1, 1)),
        ("objects/od/w/".to_owned(), (1, 1, 1)),
        ("tag/".to_owned(), (5, 1, 1)),
        ("tag/v/".to_owned(), (1, 1, 1)),
    ]);
    assert_eq!(
        merged(kinds),
        BTreeMap::from([
            ("objects/".to_owned(), (1010, 12, 22)),
            ("tag/".to_owned(), (5, 1, 1)),
            ("tag/v/".to_owned(), (1, 1, 1)),
        ])
    );
}

#[test]
fn a_kind_is_the_words_before_an_id_or_a_name() {
    assert_eq!(
        kind(b"once/derived/graph/0000000001/\x01\x02/\xff"),
        "once/derived/graph/0000000001/"
    );
    assert_eq!(kind(b"tag/v1.0.0"), "tag/");
    assert_eq!(
        kind(b"map/git/0123456789abcdef0123456789abcdef01234567"),
        "map/git/"
    );
    assert_eq!(kind(b"format"), "");
}

#[test]
#[ignore = "a measurement of a repository's records, run by hand in release"]
fn the_records_of_a_repository_by_kind() {
    const PAGE: usize = 10_000;
    let Some(store) = std::env::var_os("URD_IMPORT_BENCH_STORE").map(PathBuf::from) else {
        eprintln!("URD_IMPORT_BENCH_STORE is not set: nothing to measure");
        return;
    };
    // Per kind: keys, bytes of the keys, bytes of the values.
    let kinds = runtime().block_on(async {
        let local = Local::open_reading(RealEnv::new(), &store, Options::default())
            .await
            .unwrap();
        let mut kinds: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
        let mut range = KeyRange::all();
        loop {
            let page = local.meta().scan(range.clone(), PAGE).await.unwrap().value;
            for (key, entry) in &page {
                let row = kinds.entry(kind(key)).or_default();
                row.0 += 1;
                row.1 += key.len() as u64;
                row.2 += entry.value.len() as u64;
            }
            match page.last() {
                Some((last, _)) if page.len() == PAGE => range = range.after(last),
                _ => break,
            }
        }
        local.close().await.unwrap();
        merged(kinds)
    });
    let changesets = kinds.get("idx/cs/").map_or(0, |row| row.0).max(1);
    println!("the records of {}; load {}", store.display(), load());
    println!("| kind | keys | keys MiB | values MiB | bytes per changeset |");
    println!("|---|---|---|---|---|");
    let mut total = (0, 0, 0);
    for (kind, &(count, keys, values)) in &kinds {
        println!(
            "| `{kind}` | {count} | {:.1} | {:.1} | {:.0} |",
            mib(keys),
            mib(values),
            (keys + values) as f64 / changesets as f64
        );
        total = (total.0 + count, total.1 + keys, total.2 + values);
    }
    println!(
        "| all | {} | {:.1} | {:.1} | {:.0} |",
        total.0,
        mib(total.1),
        mib(total.2),
        (total.1 + total.2) as f64 / changesets as f64
    );
    println!(
        "{changesets} changesets indexed; the metadata store's file {:.1} MiB, the segments \
         {:.1} MiB",
        mib(size(&store.join("meta"))),
        mib(size(&store.join("objects")))
    );
}
