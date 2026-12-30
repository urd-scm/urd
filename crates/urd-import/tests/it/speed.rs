//! How fast a repository is read through git, against git alone on the same work: printed,
//! not asserted, since a machine shared with other work gives times that vary. Each
//! measure runs git alone and the reader back to back, in turn, and keeps the fastest of
//! each.
//!
//! They read the repository the variable `URD_IMPORT_BENCH_REPO` names, which they never
//! write to, and are skipped without it. Run them in a release build:
//!
//! ```sh
//! URD_IMPORT_BENCH_REPO=/path/to/git.git \
//!   cargo test --release -p urd-import --test it -- --ignored --nocapture --test-threads 1 \
//!     speed:: --skip _speed::
//! ```
//!
//! `URD_IMPORT_BENCH_OBJECTS` reads only that many objects, for a quicker run. On Linux,
//! the processor time of each side and the peak memory of the reader's process and of git's
//! are given too, from `/proc`.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a measurement may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a measurement of real processes on the real clock"
)]
#![allow(
    clippy::cast_precision_loss,
    reason = "counts and sizes shown as rates"
)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use urd_git::oid::{Kind, Oid, oid};
use urd_import::git::GitRepository;
use urd_import::source::{ObjectReader, Repository};

/// How many times each side runs.
const ROUNDS: usize = 2;

/// The repository to read, if one is named.
fn repository() -> Option<PathBuf> {
    let repo = std::env::var_os("URD_IMPORT_BENCH_REPO").map(PathBuf::from);
    if repo.is_none() {
        eprintln!("URD_IMPORT_BENCH_REPO is not set: nothing to measure");
    }
    repo
}

/// Git on `repo`, with nothing of the machine's configuration, as the reader runs it.
fn git(repo: &PathBuf) -> Command {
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
        .env("LC_ALL", "C")
        .env("GIT_DIR", repo);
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

/// The processor time (user and system) of this process so far, and of its children that
/// were waited for, if the system tells.
fn cpu() -> Option<(Duration, Duration)> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // The fields after the name, which ends with the last ')': utime, stime, cutime,
    // cstime are the 14th to the 17th of the line.
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let field = |at: usize| fields.get(at).and_then(|f| f.parse::<u64>().ok());
    // Linux counts in hundredths of a second.
    let time = |ticks: u64| Duration::from_millis(ticks * 10);
    Some((time(field(11)? + field(12)?), time(field(13)? + field(14)?)))
}

/// The processor time of this process and of its children waited for, from `before` to
/// now.
fn cpu_since(before: Option<(Duration, Duration)>) -> (Option<Duration>, Option<Duration>) {
    match before.zip(cpu()) {
        Some(((own, children), (own_now, children_now))) => (
            Some(own_now.saturating_sub(own)),
            Some(children_now.saturating_sub(children)),
        ),
        None => (None, None),
    }
}

/// The peak memory of the process `pid`, in MiB, if the system tells.
fn peak(pid: &str) -> Option<f64> {
    memory(pid, "VmHWM:")
}

/// The memory the process `pid` holds now, in MiB, if the system tells.
fn resident(pid: &str) -> Option<f64> {
    memory(pid, "VmRSS:")
}

/// The field `name` of the status of the process `pid`, in MiB.
fn memory(pid: &str, name: &str) -> Option<f64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status.lines().find(|line| line.starts_with(name))?;
    let kib: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib / 1024.0)
}

/// Every object id of `repo`, in the order `--unordered` gives, with its kind and size.
fn objects(repo: &PathBuf) -> Vec<(Oid, Kind, u64)> {
    let out = git(repo)
        .args([
            "cat-file",
            "--batch-all-objects",
            "--unordered",
            "--batch-check=%(objectname) %(objecttype) %(objectsize)",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let mut all: Vec<(Oid, Kind, u64)> = out
        .stdout
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            let fields: Vec<&[u8]> = line.split(|&b| b == b' ').collect();
            (
                Oid::from_hex(fields[0]).unwrap(),
                Kind::from_name(fields[1]).unwrap(),
                std::str::from_utf8(fields[2]).unwrap().parse().unwrap(),
            )
        })
        .collect();
    if let Some(count) = std::env::var("URD_IMPORT_BENCH_OBJECTS")
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
    {
        all.truncate(count);
    }
    all
}

/// Git alone: `git cat-file --batch` fed `ids` by another thread, its output to nothing.
/// Its time and its processor time.
fn git_cat_file(repo: &PathBuf, ids: &[Oid]) -> (Duration, Option<Duration>) {
    let mut input = Vec::with_capacity(ids.len() * 41);
    for id in ids {
        writeln!(input, "{id}").unwrap();
    }
    let mut command = git(repo);
    command
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    let before = cpu();
    let start = Instant::now();
    let mut child = command.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || {
        stdin.write_all(&input).unwrap();
    });
    writer.join().unwrap();
    assert!(child.wait().unwrap().success());
    let time = start.elapsed();
    (time, cpu_since(before).1)
}

/// What one reading of every id measured.
struct Reading {
    time: Duration,
    /// The processor time of this process.
    own: Option<Duration>,
    /// The processor time of git.
    git: Option<Duration>,
    /// The peak memory of this process and of git, in MiB.
    peaks: (Option<f64>, Option<f64>),
    bytes: u64,
}

/// The reader: every id read, bytes and check, the caller hashing each object once more if
/// `rehash`.
fn reader(repo: &PathBuf, ids: &[Oid], rehash: bool) -> Reading {
    let source = GitRepository::open(repo).unwrap();
    let before = cpu();
    let start = Instant::now();
    let mut reader = source.reader().unwrap();
    let pid = reader.process_id().to_string();
    let mut bytes = 0;
    for answer in reader.read_many(ids.iter().copied(), u64::MAX) {
        let (id, object) = answer.unwrap();
        let object = object.unwrap();
        let data = object.bytes.unwrap();
        if rehash {
            assert_eq!(oid(object.kind, &data).unwrap(), id);
        }
        bytes += data.len() as u64;
    }
    let git_peak = peak(&pid);
    drop(reader);
    let time = start.elapsed();
    let (own, git) = cpu_since(before);
    Reading {
        time,
        own,
        git,
        peaks: (peak("self"), git_peak),
        bytes,
    }
}

fn seconds(time: Duration) -> String {
    format!("{:.2} s", time.as_secs_f64())
}

fn maybe(time: Option<Duration>) -> String {
    time.map_or_else(|| "?".to_owned(), seconds)
}

#[test]
#[ignore = "a measurement on a large repository: see the top of the file"]
fn objects_through_one_reader() {
    let Some(repo) = repository() else {
        return;
    };
    let all = objects(&repo);
    let ids: Vec<Oid> = all.iter().map(|(id, _, _)| *id).collect();
    let size: u64 = all.iter().map(|(_, _, size)| size).sum();
    println!(
        "{} objects, {:.0} MB of bytes; load before: {}",
        ids.len(),
        size as f64 / 1e6,
        load()
    );
    let mut best_git = Duration::MAX;
    let mut best_reader = Duration::MAX;
    for round in 0..ROUNDS {
        let (git_time, git_cpu) = git_cat_file(&repo, &ids);
        best_git = best_git.min(git_time);
        println!(
            "round {round}: git cat-file --batch alone {} (git's processor {}); load {}",
            seconds(git_time),
            maybe(git_cpu),
            load()
        );
        let reading = reader(&repo, &ids, false);
        assert_eq!(reading.bytes, size);
        best_reader = best_reader.min(reading.time);
        println!(
            "round {round}: one reader {} (its processor {}, git's {}; peak memory {:.0} MiB, git's {:.0} MiB); load {}",
            seconds(reading.time),
            maybe(reading.own),
            maybe(reading.git),
            reading.peaks.0.unwrap_or(f64::NAN),
            reading.peaks.1.unwrap_or(f64::NAN),
            load()
        );
    }
    // The check's share: the same reading with every object hashed once more by the
    // caller, on the same thread; the difference is what one check costs.
    let twice = reader(&repo, &ids, true);
    println!(
        "one reader hashing twice {} (its processor {}): one check costs about {}",
        seconds(twice.time),
        maybe(twice.own),
        seconds(twice.time.saturating_sub(best_reader))
    );
    println!(
        "best: git {}, reader {}: {:.2}x git; {:.0} objects/s, {:.0} MB/s through the reader",
        seconds(best_git),
        seconds(best_reader),
        best_reader.as_secs_f64() / best_git.as_secs_f64(),
        ids.len() as f64 / best_reader.as_secs_f64(),
        size as f64 / 1e6 / best_reader.as_secs_f64()
    );
}

#[test]
#[ignore = "a measurement on a large repository: see the top of the file"]
fn objects_through_four_readers() {
    let Some(repo) = repository() else {
        return;
    };
    let ids: Vec<Oid> = objects(&repo).into_iter().map(|(id, _, _)| id).collect();
    println!("{} objects; load before: {}", ids.len(), load());
    let source = GitRepository::open(&repo).unwrap();
    for readers in [1, 2, 4] {
        let chunk = ids.len().div_ceil(readers);
        let start = Instant::now();
        std::thread::scope(|scope| {
            for part in ids.chunks(chunk) {
                let source = &source;
                scope.spawn(move || {
                    let mut reader = source.reader().unwrap();
                    let mut count = 0;
                    for answer in reader.read_many(part.iter().copied(), u64::MAX) {
                        assert!(answer.unwrap().1.is_some());
                        count += 1;
                    }
                    assert_eq!(count, part.len());
                });
            }
        });
        let time = start.elapsed();
        println!(
            "{readers} readers, the ids in {readers} runs: {} ({:.0} objects/s); load {}",
            seconds(time),
            ids.len() as f64 / time.as_secs_f64(),
            load()
        );
    }
}

#[test]
#[ignore = "a measurement on a large repository: see the top of the file"]
fn commits_parents_first() {
    let Some(repo) = repository() else {
        return;
    };
    let source = GitRepository::open(&repo).unwrap();
    let references = source.references().unwrap();
    let mut reach: Vec<Oid> = references.iter().map(|r| r.target).collect();
    if let Ok(urd_import::source::Head::Detached(id)) = source.head() {
        reach.push(id);
    }
    println!("{} references; load before: {}", references.len(), load());
    let mut best_git = Duration::MAX;
    let mut best_reader = Duration::MAX;
    for round in 0..ROUNDS {
        let start = Instant::now();
        let mut child = git(&repo)
            .args([
                "rev-list",
                "--topo-order",
                "--reverse",
                "--parents",
                "--all",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = 0;
        for line in BufReader::new(child.stdout.take().unwrap()).split(b'\n') {
            line.unwrap();
            lines += 1;
        }
        assert!(child.wait().unwrap().success());
        let git_time = start.elapsed();
        best_git = best_git.min(git_time);
        let start = Instant::now();
        let mut walk = source.commits(&reach, &[]).unwrap();
        let mut count = 0;
        for commit in walk.by_ref() {
            commit.unwrap();
            count += 1;
        }
        let time = start.elapsed();
        best_reader = best_reader.min(time);
        assert_eq!(count, lines);
        println!(
            "round {round}: {count} commits; git rev-list alone {}, the walk {}; load {}",
            seconds(git_time),
            seconds(time),
            load()
        );
    }
    println!(
        "best: git {}, the walk {}: {:.3}x git",
        seconds(best_git),
        seconds(best_reader),
        best_reader.as_secs_f64() / best_git.as_secs_f64()
    );
}

#[test]
#[ignore = "a measurement on a large repository: see the top of the file"]
fn references_peeled() {
    let Some(repo) = repository() else {
        return;
    };
    let source = GitRepository::open(&repo).unwrap();
    println!("load before: {}", load());
    let mut best_git = Duration::MAX;
    let mut best_reader = Duration::MAX;
    let mut count = 0;
    for _ in 0..50 {
        let start = Instant::now();
        let out = git(&repo)
            .args([
                "for-each-ref",
                "--format=%(objectname)%00%(*objectname)%00%(*objecttype)%00%(symref)%00%(refname)",
            ])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        best_git = best_git.min(start.elapsed());
        assert!(out.status.success());
        let start = Instant::now();
        count = source.references().unwrap().len();
        best_reader = best_reader.min(start.elapsed());
        assert_eq!(count, out.stdout.split(|&b| b == b'\n').count() - 1);
    }
    println!(
        "{count} references: git for-each-ref alone {:.2} ms, the reader {:.2} ms: {:.3}x git; load {}",
        best_git.as_secs_f64() * 1e3,
        best_reader.as_secs_f64() * 1e3,
        best_reader.as_secs_f64() / best_git.as_secs_f64(),
        load()
    );
}

#[test]
#[ignore = "a measurement on a large repository: see the top of the file"]
fn memory_stays_flat() {
    let Some(repo) = repository() else {
        return;
    };
    let ids: Vec<Oid> = objects(&repo).into_iter().map(|(id, _, _)| id).collect();
    let source = GitRepository::open(&repo).unwrap();
    let mut reader = source.reader().unwrap();
    let pid = reader.process_id().to_string();
    let before = resident("self");
    let marks = [ids.len() / 100, ids.len() / 10, ids.len() / 2, ids.len()];
    let mut read = 0;
    let mut largest = 0;
    let mut answers = reader.read_many(ids.iter().copied(), u64::MAX);
    for mark in marks {
        while read < mark {
            let (_, object) = answers.next().unwrap().unwrap();
            largest = largest.max(object.unwrap().size);
            read += 1;
        }
        println!(
            "after {read} objects: memory held {:.1} MiB (before reading {:.1} MiB), peak {:.1} MiB; git's held {:.1} MiB; the largest object so far {:.2} MiB",
            resident("self").unwrap_or(f64::NAN),
            before.unwrap_or(f64::NAN),
            peak("self").unwrap_or(f64::NAN),
            resident(&pid).unwrap_or(f64::NAN),
            largest as f64 / f64::from(1 << 20)
        );
    }
}
