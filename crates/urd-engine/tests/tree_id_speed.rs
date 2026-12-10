//! The time of git's tree id of a changeset, on a real disk, with `git write-tree` doing the
//! same beside it. A measurement, run by hand in release:
//!
//! ```text
//! cargo test --release -p urd-engine --test tree_id_speed -- --ignored --nocapture --test-threads 1
//! ```
//!
//! - **Ten files in five directories** of a tree of 10,000 files (100 directories of 100,
//!   two levels), the first parent's derived: the question, against `git write-tree` after
//!   `git update-index` of the same ten files in an index whose other trees git keeps.
//! - **A line of 1,000 changesets** of one changed file each, on that tree, derived in one
//!   call.
//! - **The first changeset of a tree of 70,000 files** (700 directories of 100), nothing
//!   derived: the question, against `git write-tree` of a new index of the same files.
//!
//! Each run of a comparison makes Urd and git do the same, one after the other, in turns;
//! the load of the machine is printed beside each figure. The repositories are made under
//! the build's folder for tests (`CARGO_TARGET_TMPDIR`), and removed after each test.
//! `URD_TREE_RUNS` sets the runs (5 by default).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a measurement, which may panic on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a measurement on a real disk, beside git itself"
)]

mod common;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use tokio::time::Instant;

use common::{build_changes, changeset, encoded, path};
use urd_engine::{ContentInfo, Engine, Oid, RepoApi};
use urd_env::RealEnv;
use urd_local::{Local, Options};
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::path::RepoPath;

/// The number of runs: `URD_TREE_RUNS`, 5 by default.
fn runs() -> usize {
    std::env::var("URD_TREE_RUNS")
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

/// The largest memory the process held, in KiB, since the mark was last reset; and resets
/// it. Linux only: `None` elsewhere.
fn peak_memory(reset: bool) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let peak = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))?
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok();
    if reset {
        let _ = std::fs::write("/proc/self/clear_refs", b"5");
    }
    peak
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

/// A folder of the build's folder for tests, empty.
fn folder(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A repository of Urd on a real disk, deferring durability to its barriers.
async fn urd_repo(dir: PathBuf) -> (Local<RealEnv>, impl RepoApi + use<>) {
    let env = RealEnv::new();
    let local = Local::init(env.clone(), &dir, Options::default().with_defer(true))
        .await
        .unwrap();
    let (engine, _) = Engine::init(env, local.clone(), local.meta().clone())
        .await
        .unwrap();
    (local, engine)
}

/// A bare repository of git, and git on it with nothing of the machine's configuration.
struct Git {
    dir: PathBuf,
    repo: PathBuf,
}

impl Git {
    fn new(dir: &Path) -> Self {
        std::fs::write(dir.join("config"), b"").unwrap();
        let git = Self {
            dir: dir.to_path_buf(),
            repo: dir.join("repo.git"),
        };
        let mut init = git.command();
        init.env_remove("GIT_DIR")
            .args(["init", "-q", "--bare"])
            .arg(&git.repo);
        assert!(init.status().unwrap().success());
        git
    }

    fn command(&self) -> Command {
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
            .env("GIT_CONFIG_GLOBAL", self.dir.join("config"))
            .env("HOME", &self.dir)
            .env("GIT_DIR", &self.repo)
            .env("GIT_INDEX_FILE", self.dir.join("index"))
            .current_dir(&self.dir)
            .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"]);
        git
    }

    fn run(&self, args: &[&str], stdin: &[u8]) -> Vec<u8> {
        let mut git = self.command();
        git.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = git.spawn().unwrap();
        let mut input = child.stdin.take().unwrap();
        let stdin = stdin.to_vec();
        let writer = std::thread::spawn(move || {
            let _ = input.write_all(&stdin);
        });
        let output = child.wait_with_output().unwrap();
        writer.join().unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// Writes the blobs `blobs`, with `git fast-import`.
    fn blobs(&self, blobs: &[Vec<u8>]) {
        let mut stream = Vec::new();
        for bytes in blobs {
            stream.extend_from_slice(format!("blob\ndata {}\n", bytes.len()).as_bytes());
            stream.extend_from_slice(bytes);
            stream.push(b'\n');
        }
        self.run(&["fast-import", "--quiet"], &stream);
    }

    /// Puts the files `files` in the index, as `git update-index --index-info` takes them.
    fn index(&self, files: &[(String, Oid)]) {
        let mut lines = String::new();
        for (path, id) in files {
            writeln!(lines, "100644 {id}\t{path}").unwrap();
        }
        self.run(&["update-index", "--index-info"], lines.as_bytes());
    }

    /// `git write-tree`, timed: its time and its tree.
    fn write_tree(&self) -> (Duration, Oid) {
        let start = Instant::now();
        let out = self.run(&["write-tree"], b"");
        let time = start.elapsed();
        (time, Oid::from_hex(out.trim_ascii()).unwrap())
    }
}

/// The contents of file `n` in the version `version` of the files.
fn bytes(version: u64, n: u64) -> Vec<u8> {
    format!("contents {version} {n}\n").into_bytes()
}

fn write(bytes: &[u8]) -> FileChange {
    FileChange::Change {
        content: ContentId::of(bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
        copy_from: None,
    }
}

fn git_id(bytes: &[u8]) -> Oid {
    ContentInfo::of(bytes).1.git.unwrap()
}

/// Puts `files` (path, contents) through `engine` with a changeset of `parents`, made known;
/// gives its id.
async fn put_changeset<A: RepoApi>(
    engine: &A,
    parents: &[ChangesetId],
    files: &[(RepoPath, Vec<u8>)],
    millis: i64,
) -> ChangesetId {
    let contents: Vec<Vec<u8>> = files.iter().map(|(_, bytes)| bytes.clone()).collect();
    for chunk in contents.chunks(1_000) {
        engine.put_contents(chunk.to_vec()).await.unwrap();
    }
    let changes: BTreeMap<RepoPath, FileChange> = files
        .iter()
        .map(|(path, bytes)| (path.clone(), write(bytes)))
        .collect();
    let (file_changes, nodes) = build_changes(parents, &changes);
    for chunk in nodes.chunks(1_000) {
        let nodes = chunk.iter().map(|node| node.bytes.clone()).collect();
        engine.put_change_lists(nodes).await.unwrap();
    }
    let mut made = changeset(parents, BTreeMap::new(), millis);
    made.file_changes = file_changes;
    let (bytes, id) = encoded(&made);
    engine.put_changesets(vec![bytes]).await.unwrap();
    id
}

/// The path of file `n` of a tree of `dirs` directories of 100 files, in two levels.
fn file(n: u64) -> String {
    let dir = n / 100;
    format!("t{}/s{}/f{:02}", dir / 10, dir % 10, n % 100)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
#[ignore = "a measurement on a real disk, run by hand in release"]
fn ten_files_in_five_directories_beside_git_write_tree() {
    let dir = folder("tree-id-ten");
    let runtime = runtime();
    let (local, engine) = runtime.block_on(urd_repo(dir.join("urd")));
    let git = Git::new(&dir);

    // The tree of 10,000 files, in both.
    let files: Vec<(String, Vec<u8>)> = (0..10_000).map(|n| (file(n), bytes(0, n))).collect();
    let urd_files: Vec<(RepoPath, Vec<u8>)> = files
        .iter()
        .map(|(text, bytes)| (path(text), bytes.clone()))
        .collect();
    let mut tip = runtime.block_on(async {
        let first = put_changeset(&engine, &[], &urd_files, 0).await;
        engine.git_tree(first).await.unwrap().unwrap();
        local.barrier().await.unwrap();
        first
    });
    git.blobs(
        &files
            .iter()
            .map(|(_, bytes)| bytes.clone())
            .collect::<Vec<_>>(),
    );
    git.index(
        &files
            .iter()
            .map(|(path, bytes)| (path.clone(), git_id(bytes)))
            .collect::<Vec<_>>(),
    );
    git.write_tree();

    let (mut urd_times, mut barriers, mut git_times) = (Vec::new(), Vec::new(), Vec::new());
    for run in 0..runs() {
        // Two files in each of five directories, in five directories above them.
        let version = 1 + run as u64;
        let changed: Vec<(String, Vec<u8>)> = [0, 23, 45, 67, 89]
            .iter()
            .flat_map(|dir| [dir * 100 + 10, dir * 100 + 11])
            .map(|n| (file(n), bytes(version, n)))
            .collect();
        let urd = |tip: ChangesetId| {
            runtime.block_on(async {
                let files: Vec<(RepoPath, Vec<u8>)> = changed
                    .iter()
                    .map(|(text, bytes)| (path(text), bytes.clone()))
                    .collect();
                let child =
                    put_changeset(&engine, &[tip], &files, i64::try_from(version).unwrap()).await;
                local.barrier().await.unwrap();
                let start = Instant::now();
                let id = engine.git_tree(child).await.unwrap().unwrap();
                let derived = start.elapsed();
                let start = Instant::now();
                local.barrier().await.unwrap();
                (child, id, derived, start.elapsed())
            })
        };
        let in_git = || {
            git.blobs(
                &changed
                    .iter()
                    .map(|(_, bytes)| bytes.clone())
                    .collect::<Vec<_>>(),
            );
            git.index(
                &changed
                    .iter()
                    .map(|(path, bytes)| (path.clone(), git_id(bytes)))
                    .collect::<Vec<_>>(),
            );
            git.write_tree()
        };
        // In turns: Urd first in even runs, git first in odd ones.
        let ((child, id, derived, barrier), (git_time, git_tree)) = if run % 2 == 0 {
            let urd = urd(tip);
            (urd, in_git())
        } else {
            let git = in_git();
            (urd(tip), git)
        };
        assert_eq!(id, git_tree, "the same tree");
        println!(
            "run {run}: urd {:.3} ms (+ barrier {:.3} ms), git write-tree {:.3} ms; load {}",
            ms(derived),
            ms(barrier),
            ms(git_time),
            load()
        );
        urd_times.push(derived);
        barriers.push(barrier);
        git_times.push(git_time);
        tip = child;
    }
    let (urd, barrier, git) = (median(urd_times), median(barriers), median(git_times));
    println!(
        "ten files in five directories, medians: urd {:.3} ms (+ barrier {:.3} ms), git \
         write-tree {:.3} ms, ratio {:.2} ({:.2} with the barrier)",
        ms(urd),
        ms(barrier),
        ms(git),
        urd.as_secs_f64() / git.as_secs_f64(),
        (urd + barrier).as_secs_f64() / git.as_secs_f64()
    );
    runtime.block_on(local.close()).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// 1,000 changesets of one file each on a line from `tip`, made known through `engine`,
/// their git trees not derived; gives the last.
async fn line<A: RepoApi>(engine: &A, mut tip: ChangesetId, version: u64) -> ChangesetId {
    let mut batch = Vec::new();
    for i in 0..1_000_u64 {
        let n = (i * 7_919 + version) % 10_000;
        let contents = bytes(version * 10_000 + i, n);
        engine.put_contents(vec![contents.clone()]).await.unwrap();
        let made = changeset(
            &[tip],
            [(path(&file(n)), write(&contents))].into(),
            i64::try_from(version * 10_000 + i).unwrap(),
        );
        let (bytes, id) = encoded(&made);
        batch.push(bytes);
        tip = id;
        if batch.len() == 100 {
            engine
                .put_changesets(std::mem::take(&mut batch))
                .await
                .unwrap();
        }
    }
    tip
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_line_of_1000_changesets_derived_in_one_call_in_memory() {
    let runtime = runtime();
    let (engine, _) = runtime
        .block_on(Engine::init(
            RealEnv::new(),
            urd_store::MemObjects::new(),
            urd_meta::MemMeta::new(),
        ))
        .unwrap();
    let files: Vec<(RepoPath, Vec<u8>)> =
        (0..10_000).map(|n| (path(&file(n)), bytes(0, n))).collect();
    let mut tip = runtime.block_on(async {
        let first = put_changeset(&engine, &[], &files, 0).await;
        engine.git_tree(first).await.unwrap().unwrap();
        first
    });
    let mut each = Vec::new();
    for run in 0..runs() {
        let version = 1 + run as u64;
        let derived = runtime.block_on(async {
            tip = line(&engine, tip, version).await;
            let start = Instant::now();
            engine.git_tree(tip).await.unwrap().unwrap();
            start.elapsed()
        });
        println!(
            "run {run}: 1,000 changesets in memory in {:.1} ms, {:.3} ms each; load {}",
            ms(derived),
            ms(derived) / 1_000.0,
            load()
        );
        each.push(derived / 1_000);
    }
    println!(
        "a line of 1,000 changesets in memory, median: {:.3} ms each",
        ms(median(each))
    );
}

#[test]
#[ignore = "a measurement on a real disk, run by hand in release"]
fn a_line_of_1000_changesets_derived_in_one_call() {
    let dir = folder("tree-id-line");
    let runtime = runtime();
    let (local, engine) = runtime.block_on(urd_repo(dir.join("urd")));
    let files: Vec<(RepoPath, Vec<u8>)> =
        (0..10_000).map(|n| (path(&file(n)), bytes(0, n))).collect();
    let mut tip = runtime.block_on(async {
        let first = put_changeset(&engine, &[], &files, 0).await;
        engine.git_tree(first).await.unwrap().unwrap();
        local.barrier().await.unwrap();
        first
    });
    let mut each = Vec::new();
    for run in 0..runs() {
        let version = 1 + run as u64;
        let (derived, barrier) = runtime.block_on(async {
            tip = line(&engine, tip, version).await;
            local.barrier().await.unwrap();
            let start = Instant::now();
            engine.git_tree(tip).await.unwrap().unwrap();
            let derived = start.elapsed();
            let start = Instant::now();
            local.barrier().await.unwrap();
            (derived, start.elapsed())
        });
        println!(
            "run {run}: 1,000 changesets in {:.1} ms, {:.3} ms each (+ barrier {:.3} ms); \
             load {}",
            ms(derived),
            ms(derived) / 1_000.0,
            ms(barrier),
            load()
        );
        each.push(derived / 1_000);
    }
    println!(
        "a line of 1,000 changesets, median: {:.3} ms each",
        ms(median(each))
    );
    runtime.block_on(local.close()).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[ignore = "a measurement on a real disk, run by hand in release"]
fn the_first_changeset_of_70_000_files_beside_git_write_tree() {
    let dir = folder("tree-id-first");
    let runtime = runtime();
    let (local, engine) = runtime.block_on(urd_repo(dir.join("urd")));
    let git = Git::new(&dir);
    let (mut urd_times, mut git_times, mut peaks) = (Vec::new(), Vec::new(), Vec::new());
    for run in 0..runs() {
        // Another version of every file in each run: nothing is recorded.
        let version = run as u64;
        let files: Vec<(String, Vec<u8>)> =
            (0..70_000).map(|n| (file(n), bytes(version, n))).collect();
        let urd = || {
            runtime.block_on(async {
                let urd_files: Vec<(RepoPath, Vec<u8>)> = files
                    .iter()
                    .map(|(text, bytes)| (path(text), bytes.clone()))
                    .collect();
                let first =
                    put_changeset(&engine, &[], &urd_files, i64::try_from(version).unwrap()).await;
                local.barrier().await.unwrap();
                peak_memory(true);
                let before = peak_memory(false);
                let start = Instant::now();
                let id = engine.git_tree(first).await.unwrap().unwrap();
                let derived = start.elapsed();
                let peak = peak_memory(false);
                local.barrier().await.unwrap();
                (id, derived, before.zip(peak))
            })
        };
        let in_git = || {
            git.blobs(
                &files
                    .iter()
                    .map(|(_, bytes)| bytes.clone())
                    .collect::<Vec<_>>(),
            );
            let _ = std::fs::remove_file(dir.join("index"));
            git.index(
                &files
                    .iter()
                    .map(|(path, bytes)| (path.clone(), git_id(bytes)))
                    .collect::<Vec<_>>(),
            );
            git.write_tree()
        };
        let ((id, derived, memory), (git_time, git_tree)) = if run % 2 == 0 {
            let urd = urd();
            (urd, in_git())
        } else {
            let git = in_git();
            (urd(), git)
        };
        assert_eq!(id, git_tree, "the same tree");
        println!(
            "run {run}: urd {:.1} ms, git write-tree {:.1} ms; peak memory (KiB) before and \
             during: {memory:?}; load {}",
            ms(derived),
            ms(git_time),
            load()
        );
        urd_times.push(derived);
        git_times.push(git_time);
        peaks.extend(memory);
    }
    let (urd, git) = (median(urd_times), median(git_times));
    println!(
        "the first changeset of 70,000 files, medians: urd {:.1} ms, git write-tree {:.1} ms, \
         ratio {:.2}; peaks {peaks:?}",
        ms(urd),
        ms(git),
        urd.as_secs_f64() / git.as_secs_f64()
    );
    runtime.block_on(local.close()).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}
