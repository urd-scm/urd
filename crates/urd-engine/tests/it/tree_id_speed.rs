//! The time of git's tree id of a changeset, on a real disk, with `git write-tree` doing the
//! same beside it. A measurement, run by hand in release:
//!
//! ```text
//! cargo test --release -p urd-engine --test it -- --ignored --nocapture --test-threads 1 \
//!   tree_id_speed::
//! ```
//!
//! - **Ten files in five directories** of a tree of 10,000 files (100 directories of 100,
//!   two levels), the first parent's derived by another engine: the question, asked of an
//!   engine that holds nothing yet, against `git write-tree` after `git update-index` of
//!   the same ten files in an index whose other trees git keeps.
//! - **A line of 1,000 changesets** of one changed file each, on that tree, derived in one
//!   call; and the same line with one question per changeset, in order, beside `git
//!   fast-import` of the same commits.
//! - **The shape of git.git**: a root of 563 files, a directory of 1,204 and one of 292; a
//!   line of 1,000 changesets that each change one file in each of the three, one question
//!   per changeset, beside `git fast-import` of the same commits; with the time SHA-1 takes
//!   over git's trees of the three directories.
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

use crate::common;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::future::Future;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use tokio::time::Instant;

use common::{build_changes, changeset, encoded, path};
use urd_engine::{ContentInfo, Engine, Oid, RepoApi};
use urd_env::{Boot, Env, RealEnv};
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

/// Another engine over the repository `local`, which holds nothing yet.
async fn fresh_engine(local: &Local<RealEnv>) -> impl RepoApi + use<> {
    Engine::open(RealEnv::new(), local.clone(), local.meta().clone())
        .await
        .unwrap()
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

    /// `git fast-import` of `commits` on the branch `main`, each the files it writes, the
    /// first on `parent` if one is given: its time, and the tree of each commit.
    fn import(
        &self,
        parent: Option<&str>,
        commits: &[Vec<(String, Vec<u8>)>],
    ) -> (Duration, Vec<Oid>) {
        let mut stream = Vec::new();
        for (n, files) in commits.iter().enumerate() {
            stream.extend_from_slice(
                format!(
                    "commit refs/heads/main\nmark :{}\ncommitter A <a@b> {} +0000\ndata 0\n",
                    n + 1,
                    1_700_000_000 + n
                )
                .as_bytes(),
            );
            if n == 0
                && let Some(parent) = parent
            {
                stream.extend_from_slice(format!("from {parent}\n").as_bytes());
            }
            for (path, bytes) in files {
                stream.extend_from_slice(format!("M 100644 inline {path}\n").as_bytes());
                stream.extend_from_slice(format!("data {}\n", bytes.len()).as_bytes());
                stream.extend_from_slice(bytes);
                stream.push(b'\n');
            }
            stream.push(b'\n');
        }
        let start = Instant::now();
        self.run(&["fast-import", "--quiet", "--force"], &stream);
        let time = start.elapsed();
        let range = format!("-{}", commits.len());
        let out = self.run(&["log", &range, "--format=%T", "main"], b"");
        let mut trees: Vec<Oid> = out
            .split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| Oid::from_hex(line).unwrap())
            .collect();
        trees.reverse();
        (time, trees)
    }

    /// The id of the commit at the tip of `main`.
    fn tip(&self) -> String {
        let out = self.run(&["rev-parse", "main"], b"");
        String::from_utf8(out.trim_ascii().to_vec()).unwrap()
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
                let cold = fresh_engine(&local).await;
                let start = Instant::now();
                let id = cold.git_tree(child).await.unwrap().unwrap();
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
        // In turns: Urd first in even runs (a tuple is made in order), git first in odd ones.
        let ((child, id, derived, barrier), (git_time, git_tree)) = if run % 2 == 0 {
            (urd(tip), in_git())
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
async fn line<A: RepoApi>(engine: &A, tip: ChangesetId, version: u64) -> ChangesetId {
    let line = line_of(engine, tip, &one_file_each(version)).await;
    *line.last().unwrap()
}

/// The files each changeset of a line of 1,000 writes, on the tree of 10,000 files: one
/// each.
fn one_file_each(version: u64) -> Vec<Vec<(String, Vec<u8>)>> {
    (0..1_000_u64)
        .map(|i| {
            let n = (i * 7_919 + version) % 10_000;
            vec![(file(n), bytes(version * 10_000 + i, n))]
        })
        .collect()
}

/// A line of changesets from `tip`, each writing the files `commits` gives it, made known
/// through `engine`, their git trees not derived; gives them in order.
async fn line_of<A: RepoApi>(
    engine: &A,
    mut tip: ChangesetId,
    commits: &[Vec<(String, Vec<u8>)>],
) -> Vec<ChangesetId> {
    let mut batch = Vec::new();
    let mut ids = Vec::new();
    for files in commits {
        let contents: Vec<Vec<u8>> = files.iter().map(|(_, bytes)| bytes.clone()).collect();
        engine.put_contents(contents).await.unwrap();
        let changes = files
            .iter()
            .map(|(text, bytes)| (path(text), write(bytes)))
            .collect();
        let made = changeset(&[tip], changes, i64::try_from(ids.len()).unwrap());
        let (bytes, id) = encoded(&made);
        batch.push(bytes);
        ids.push(id);
        tip = id;
        if batch.len() == 100 {
            engine
                .put_changesets(std::mem::take(&mut batch))
                .await
                .unwrap();
        }
    }
    if !batch.is_empty() {
        engine.put_changesets(batch).await.unwrap();
    }
    ids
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

/// Asks `engine` git's tree of each of `ids`, one question each, in order, and checks the
/// last against `last`: the time per question.
async fn one_call_each<A: RepoApi>(engine: &A, ids: &[ChangesetId], last: Oid) -> Duration {
    let start = Instant::now();
    let mut id = None;
    for &changeset in ids {
        id = Some(engine.git_tree(changeset).await.unwrap().unwrap());
    }
    let time = start.elapsed();
    assert_eq!(id, Some(last), "the same tree as git's");
    time / u32::try_from(ids.len()).unwrap()
}

/// Runs a line of 1,000 changesets on the base `files`, made by `commits(version)`, in Urd
/// and in git, each run in turns: Urd's time per question of git's tree, one per changeset,
/// and git's time per commit of `git fast-import`. Prints each run as `what` says, and
/// returns the medians, with the files of the last tip.
fn line_beside_git(
    what: &str,
    files: &[(String, Vec<u8>)],
    commits: impl Fn(u64) -> Vec<Vec<(String, Vec<u8>)>>,
) -> (Duration, Duration, BTreeMap<String, Vec<u8>>) {
    let dir = folder(&format!("tree-id-{what}"));
    let runtime = runtime();
    let (local, engine) = runtime.block_on(urd_repo(dir.join("urd")));
    let git = Git::new(&dir);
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
    git.import(None, &[files.to_vec()]);
    let mut now: BTreeMap<String, Vec<u8>> = files.iter().cloned().collect();
    let (mut urd_times, mut git_times) = (Vec::new(), Vec::new());
    for run in 0..runs() {
        let version = 1 + run as u64;
        let line = commits(version);
        let parent = git.tip();
        let in_git = || git.import(Some(&parent), &line);
        let urd = |git_last: Oid| {
            runtime.block_on(async {
                let ids = line_of(&engine, tip, &line).await;
                local.barrier().await.unwrap();
                let each = one_call_each(&engine, &ids, git_last).await;
                local.barrier().await.unwrap();
                (each, *ids.last().unwrap())
            })
        };
        // In turns: Urd first in even runs, git first in odd ones. Urd's answer is checked
        // against git's, so git's tree is computed first, untimed, when Urd goes first.
        let ((each, last), git_each) = if run % 2 == 0 {
            let expected = {
                let mut files = now.clone();
                for commit in &line {
                    files.extend(commit.iter().cloned());
                }
                tree_of(&files)
            };
            let urd = urd(expected);
            let (time, _) = in_git();
            (urd, time / 1_000)
        } else {
            let (time, trees) = in_git();
            (urd(*trees.last().unwrap()), time / 1_000)
        };
        for commit in &line {
            now.extend(commit.iter().cloned());
        }
        println!(
            "run {run}: urd {:.3} ms per changeset, git fast-import {:.3} ms per commit; \
             load {}",
            ms(each),
            ms(git_each),
            load()
        );
        urd_times.push(each);
        git_times.push(git_each);
        tip = last;
    }
    runtime.block_on(local.close()).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    (median(urd_times), median(git_times), now)
}

/// Git's tree of `files`, each a regular file, built here with `urd-git`.
fn tree_of(files: &BTreeMap<String, Vec<u8>>) -> Oid {
    trees_of(files)[""]
}

/// An entry of git's tree being made: its mode, its name and its id.
type Listed = (Vec<u8>, Vec<u8>, Oid);

/// Git's tree of every directory of `files`, by path (`""` for the root), and the bytes of
/// each.
fn trees_with_bytes(files: &BTreeMap<String, Vec<u8>>) -> BTreeMap<String, (Oid, Vec<u8>)> {
    use urd_git::oid::{Kind, oid};
    use urd_git::tree::{self, Entry};

    let mut dirs: BTreeMap<String, Vec<Listed>> = BTreeMap::new();
    for (path, bytes) in files {
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        dirs.entry(dir.to_owned()).or_default().push((
            b"100644".to_vec(),
            name.as_bytes().to_vec(),
            git_id(bytes),
        ));
        // Every directory above, so that each is listed even with no file of its own.
        let mut above = dir;
        while !above.is_empty() {
            let parent = above.rsplit_once('/').map_or("", |(parent, _)| parent);
            dirs.entry(parent.to_owned()).or_default();
            above = parent;
        }
    }
    let mut done: BTreeMap<String, (Oid, Vec<u8>)> = BTreeMap::new();
    // The deepest first: a directory's path is longer than its parent's.
    let mut order: Vec<String> = dirs.keys().cloned().collect();
    order.sort_by_key(|dir| {
        std::cmp::Reverse(dir.matches('/').count() + usize::from(!dir.is_empty()))
    });
    for dir in order {
        let mut listed = dirs[&dir].clone();
        for (inner, (id, _)) in &done {
            let parent = inner.rsplit_once('/').map_or("", |(parent, _)| parent);
            if parent == dir && !inner.is_empty() {
                let name = inner
                    .rsplit_once('/')
                    .map_or(inner.as_str(), |(_, name)| name);
                listed.push((b"40000".to_vec(), name.as_bytes().to_vec(), *id));
            }
        }
        let mut entries: Vec<Entry<'_>> = listed
            .iter()
            .map(|(mode, name, id)| Entry::new(mode, name, *id).unwrap())
            .collect();
        entries.sort_by(tree::order);
        let bytes = tree::write(&entries);
        let id = oid(Kind::Tree, &bytes).unwrap();
        done.insert(dir, (id, bytes));
    }
    done
}

/// Git's tree of every directory of `files`, by path.
fn trees_of(files: &BTreeMap<String, Vec<u8>>) -> BTreeMap<String, Oid> {
    trees_with_bytes(files)
        .into_iter()
        .map(|(dir, (id, _))| (dir, id))
        .collect()
}

#[test]
#[ignore = "a measurement on a real disk, run by hand in release"]
fn a_line_of_1000_changesets_one_call_each_beside_git_fast_import() {
    let files: Vec<(String, Vec<u8>)> = (0..10_000).map(|n| (file(n), bytes(0, n))).collect();
    let (urd, git, _) = line_beside_git("line-each", &files, one_file_each);
    println!(
        "a line of 1,000 changesets, one question each, medians: urd {:.3} ms per changeset, \
         git fast-import {:.3} ms per commit",
        ms(urd),
        ms(git)
    );
}

/// The files of the shape of git.git: 563 at the root, 1,204 in `t` and 292 in
/// `Documentation`, numbered from 0 in that order.
fn git_shape(n: u64) -> String {
    match n {
        0..563 => format!("r{n:03}"),
        563..1_767 => format!("t/t{:04}", n - 563),
        _ => format!("Documentation/d{:03}", n - 1_767),
    }
}

/// The files each changeset of a line of 1,000 writes, in the shape of git.git: one in each
/// of the three directories.
fn three_files_each(version: u64) -> Vec<Vec<(String, Vec<u8>)>> {
    (0..1_000_u64)
        .map(|i| {
            [i % 563, 563 + (i * 7) % 1_204, 1_767 + (i * 13) % 292]
                .into_iter()
                .map(|n| (git_shape(n), bytes(version * 10_000 + i, n)))
                .collect()
        })
        .collect()
}

#[test]
#[ignore = "a measurement on a real disk, run by hand in release"]
fn a_line_of_1000_changesets_in_the_shape_of_git_git_beside_git_fast_import() {
    let files: Vec<(String, Vec<u8>)> = (0..2_059).map(|n| (git_shape(n), bytes(0, n))).collect();
    let (urd, git, tip) = line_beside_git("git-shape", &files, three_files_each);

    // SHA-1, with its detection of collision attacks, over git's trees of the three
    // directories of the last tip: what each changeset can't avoid.
    let trees = trees_with_bytes(&tip);
    let total: usize = trees.values().map(|(_, bytes)| bytes.len()).sum();
    let mut times = Vec::new();
    for _ in 0..200 {
        let start = Instant::now();
        for (_, bytes) in trees.values() {
            std::hint::black_box(urd_git::oid::oid(urd_git::oid::Kind::Tree, bytes).unwrap());
        }
        times.push(start.elapsed());
    }
    let sha1 = median(times);
    println!(
        "the shape of git.git, medians: urd {:.3} ms per changeset, git fast-import {:.3} ms \
         per commit; SHA-1 of the three trees ({total} bytes) {:.3} ms, {:.0}% of urd's",
        ms(urd),
        ms(git),
        ms(sha1),
        100.0 * sha1.as_secs_f64() / urd.as_secs_f64()
    );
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

/// The world of a real disk, counting the blocking works it runs: each is a round trip to a
/// thread that may wait for the disk.
#[derive(Clone)]
struct Counted {
    real: RealEnv,
    works: Arc<AtomicU64>,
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
        self.works.fetch_add(1, Ordering::Relaxed);
        self.real.blocking(work)
    }
}

/// The lines of the count of round trips: what each is, its base, and its changesets.
type Shape<'a> = (
    &'a str,
    &'a [(String, Vec<u8>)],
    fn(u64) -> Vec<Vec<(String, Vec<u8>)>>,
);

#[test]
#[ignore = "a count on a real disk, run by hand in release"]
fn blocking_round_trips_per_changeset_of_a_line() {
    let ten_thousand: Vec<(String, Vec<u8>)> =
        (0..10_000).map(|n| (file(n), bytes(0, n))).collect();
    let git_git: Vec<(String, Vec<u8>)> = (0..2_059).map(|n| (git_shape(n), bytes(0, n))).collect();
    let shapes: [Shape<'_>; 2] = [
        (
            "a tree of 10,000 files, one file each",
            &ten_thousand,
            one_file_each,
        ),
        (
            "the shape of git.git, three files each",
            &git_git,
            three_files_each,
        ),
    ];
    for (what, files, commits) in shapes {
        let dir = folder("tree-id-round-trips");
        let runtime = runtime();
        let env = Counted {
            real: RealEnv::new(),
            works: Arc::new(AtomicU64::new(0)),
        };
        let urd_files: Vec<(RepoPath, Vec<u8>)> = files
            .iter()
            .map(|(text, bytes)| (path(text), bytes.clone()))
            .collect();
        let line = &commits(1)[..100];
        let (questions, puts) = runtime.block_on(async {
            let options = Options::default().with_defer(true);
            let local = Local::init(env.clone(), &dir.join("urd"), options)
                .await
                .unwrap();
            let (engine, _) = Engine::init(env.clone(), local.clone(), local.meta().clone())
                .await
                .unwrap();
            let first = put_changeset(&engine, &[], &urd_files, 0).await;
            engine.git_tree(first).await.unwrap().unwrap();
            local.barrier().await.unwrap();
            let start = env.works.load(Ordering::Relaxed);
            let ids = line_of(&engine, first, line).await;
            let puts = env.works.load(Ordering::Relaxed) - start;
            local.barrier().await.unwrap();
            let start = env.works.load(Ordering::Relaxed);
            for &id in &ids {
                engine.git_tree(id).await.unwrap().unwrap();
            }
            let questions = env.works.load(Ordering::Relaxed) - start;
            local.close().await.unwrap();
            (questions, puts)
        });
        let per_changeset = |works: u64| f64::from(u32::try_from(works).unwrap()) / 100.0;
        println!(
            "{what}: {:.2} blocking round trips per question of git's tree, one question per \
             changeset of a line of 100; {:.2} per changeset to make it known",
            per_changeset(questions),
            per_changeset(puts),
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
