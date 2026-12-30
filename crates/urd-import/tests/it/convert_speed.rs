//! How fast every commit of a repository is converted, against git doing the same work:
//! printed, not asserted, since a machine shared with other work gives times that vary.
//! Git's side and the conversion's run in turn, a round after another, and the fastest of
//! each is kept; the load of the machine is printed beside every time.
//!
//! Git's own work for the changes of every commit against its first parent is
//!
//! ```sh
//! git rev-list --all | git diff-tree --stdin -r --no-renames --root --diff-merges=first-parent
//! ```
//!
//! The conversion's side walks the same commits through the reader over git, parents
//! first, reads each commit, and either gives the changes of its tree (the first step), or
//! makes its changeset too, each content's id given by a function of the test, as if every
//! blob were known already (both steps).
//!
//! They read the repository the variable `URD_IMPORT_BENCH_REPO` names, which they never
//! write to, and are skipped without it. Run them in a release build:
//!
//! ```sh
//! URD_IMPORT_BENCH_REPO=/path/to/git.git \
//!   cargo test --release -p urd-import --test it -- --ignored --nocapture --test-threads 1 \
//!     convert_speed::
//! ```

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
    reason = "counts and times shown as rates"
)]

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use urd_git::commit::Commit;
use urd_git::oid::{Kind, Oid};
use urd_import::changes::{Change, Trees, changes};
use urd_import::config::Config;
use urd_import::convert::{self, Parent};
use urd_import::git::GitRepository;
use urd_import::source::{Head, ObjectReader, Repository};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::Object as _;
use urd_types::{Domain, Hash};

/// How many times each side runs.
const ROUNDS: usize = 2;

/// The bytes of trees kept from one commit to the next.
const KEPT: usize = 64 << 20;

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

/// The peak memory of this process, in MiB, if the system tells.
fn peak() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmHWM:"))?;
    let kib: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib / 1024.0)
}

fn seconds(time: Duration) -> String {
    format!("{:.2} s", time.as_secs_f64())
}

/// A side of the measure: its name, what it counts, how it runs, and the slot of its best
/// time.
type Side = (&'static str, &'static str, fn(&PathBuf) -> Run, usize);

/// What one side found: its time, the commits it went through, and the paths it said
/// changed.
struct Run {
    time: Duration,
    commits: usize,
    paths: usize,
}

/// Git alone: `rev-list --all` into `diff-tree`, its output read and counted.
fn git_alone(repo: &PathBuf) -> Run {
    let start = Instant::now();
    let mut rev_list = git(repo)
        .args(["rev-list", "--all"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut diff_tree = git(repo)
        .args([
            "diff-tree",
            "--stdin",
            "-r",
            "--no-renames",
            "--root",
            "--diff-merges=first-parent",
        ])
        .stdin(Stdio::from(rev_list.stdout.take().unwrap()))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut commits = 0;
    let mut paths = 0;
    for line in BufReader::new(diff_tree.stdout.take().unwrap()).split(b'\n') {
        if line.unwrap().first() == Some(&b':') {
            paths += 1;
        } else {
            commits += 1;
        }
    }
    assert!(rev_list.wait().unwrap().success());
    assert!(diff_tree.wait().unwrap().success());
    Run {
        time: start.elapsed(),
        commits,
        paths,
    }
}

/// Every commit `repo` reaches from its references, as `--all` does.
fn reach(source: &GitRepository) -> Vec<Oid> {
    let mut reach: Vec<Oid> = source
        .references()
        .unwrap()
        .iter()
        .map(|r| r.target)
        .collect();
    if let Ok(Head::Detached(id)) = source.head() {
        reach.push(id);
    }
    reach
}

/// The content id the measure gives a blob, as if it were known already.
fn content_id(blob: Oid) -> ContentId {
    ContentId::from_hash(Hash::of(Domain::Content, blob.as_bytes()))
}

/// The conversion: every commit walked parents first, read, and its changes given; with
/// `both`, its changeset made and its id computed too.
fn conversion(repo: &PathBuf, both: bool) -> Run {
    let source = GitRepository::open(repo).unwrap();
    let start = Instant::now();
    let reach = reach(&source);
    let mut reader = source.reader().unwrap();
    let mut trees = Trees::new(KEPT);
    // The tree and the changeset of each commit converted, for its children.
    let mut done: BTreeMap<Oid, (Oid, ChangesetId)> = BTreeMap::new();
    let mut commits = 0;
    let mut paths = 0;
    for step in source.commits(&reach, &[]).unwrap() {
        let step = step.unwrap();
        let object = reader.read(step.id, u64::MAX).unwrap().unwrap();
        assert_eq!(object.kind, Kind::Commit);
        let bytes = object.bytes.unwrap();
        let commit = Commit::parse(&bytes).unwrap();
        let tree = commit.tree().unwrap();
        let parents: Vec<Parent> = step
            .parents
            .iter()
            .map(|p| {
                let (tree, changeset) = done[p];
                Parent { changeset, tree }
            })
            .collect();
        let changeset = if both {
            let mut counted = 0;
            let converted = convert::convert(
                &mut reader,
                &mut trees,
                &commit,
                step.id,
                &parents,
                |blob| {
                    counted += 1;
                    Ok::<_, std::convert::Infallible>((content_id(blob), 0))
                },
                |_| {},
                Config::default(),
            )
            .unwrap();
            paths += counted;
            converted.changeset.id()
        } else {
            let first = parents.first().map(|parent| parent.tree);
            for change in changes(&mut reader, &mut trees, first, tree, Config::default()) {
                if matches!(
                    change.unwrap(),
                    Change::File { .. } | Change::Outside { .. }
                ) {
                    paths += 1;
                }
            }
            ChangesetId::of(step.id.as_bytes())
        };
        done.insert(step.id, (tree, changeset));
        commits += 1;
    }
    Run {
        time: start.elapsed(),
        commits,
        paths,
    }
}

#[test]
#[ignore = "a measurement on a large repository: see the top of the file"]
fn every_commit_against_git() {
    let Some(repo) = repository() else {
        return;
    };
    println!("load before: {}", load());
    let mut best = [Duration::MAX; 3];
    for round in 0..ROUNDS {
        let git_side = (
            "git rev-list | git diff-tree",
            "paths changed",
            git_alone as fn(&PathBuf) -> Run,
            0,
        );
        let sides: [Side; 4] = [
            git_side,
            (
                "the first step",
                "files and entries kept outside changed",
                |repo| conversion(repo, false),
                1,
            ),
            git_side,
            (
                "both steps",
                "contents asked for",
                |repo| conversion(repo, true),
                2,
            ),
        ];
        for (name, what, side, slot) in sides {
            let before = load();
            let run = side(&repo);
            best[slot] = best[slot].min(run.time);
            println!(
                "round {round}: {name}: {} for {} commits, {} {what}; load {before} before, {} after",
                seconds(run.time),
                run.commits,
                run.paths,
                load()
            );
        }
    }
    println!(
        "best: git {}, the first step {} ({:.2}x git), both steps {} ({:.2}x git); peak memory {:.0} MiB",
        seconds(best[0]),
        seconds(best[1]),
        best[1].as_secs_f64() / best[0].as_secs_f64(),
        seconds(best[2]),
        best[2].as_secs_f64() / best[0].as_secs_f64(),
        peak().unwrap_or(f64::NAN)
    );
}

/// A reader that counts what it gives: answers, their bytes, and the distinct ids.
struct Counted<R> {
    inner: R,
    answers: usize,
    bytes: u64,
    ids: std::collections::BTreeSet<Oid>,
    distinct_bytes: u64,
}

impl<R: ObjectReader> ObjectReader for Counted<R> {
    fn read_many<'a, I>(
        &'a mut self,
        ids: I,
        limit: u64,
    ) -> impl Iterator<
        Item = Result<(Oid, Option<urd_import::source::Object>), urd_import::error::Error>,
    > + 'a
    where
        I: IntoIterator<Item = Oid>,
        I::IntoIter: 'a,
    {
        let (answers, bytes, seen, distinct) = (
            &mut self.answers,
            &mut self.bytes,
            &mut self.ids,
            &mut self.distinct_bytes,
        );
        self.inner.read_many(ids, limit).inspect(move |answer| {
            if let Ok((id, Some(object))) = answer {
                *answers += 1;
                *bytes += object.size;
                if seen.insert(*id) {
                    *distinct += object.size;
                }
            }
        })
    }
}

#[test]
#[ignore = "a measurement on a large repository: see the top of the file"]
fn what_the_first_step_reads() {
    let Some(repo) = repository() else {
        return;
    };
    let source = GitRepository::open(&repo).unwrap();
    let reach = reach(&source);
    let mut commits = source.reader().unwrap();
    let walk: Vec<_> = source
        .commits(&reach, &[])
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut trees: BTreeMap<Oid, Oid> = BTreeMap::new();
    for answer in commits.read_many(walk.iter().map(|step| step.id), u64::MAX) {
        let (id, object) = answer.unwrap();
        let bytes = object.unwrap().bytes.unwrap();
        trees.insert(id, Commit::parse(&bytes).unwrap().tree().unwrap());
    }
    let mut reader = Counted {
        inner: source.reader().unwrap(),
        answers: 0,
        bytes: 0,
        ids: std::collections::BTreeSet::new(),
        distinct_bytes: 0,
    };
    let start = Instant::now();
    let mut kept = Trees::new(KEPT);
    for step in &walk {
        let old = step.parents.first().map(|p| trees[p]);
        for change in changes(
            &mut reader,
            &mut kept,
            old,
            trees[&step.id],
            Config::default(),
        ) {
            change.unwrap();
        }
    }
    println!(
        "{} commits: {} trees read, {:.0} MB; {} distinct, {:.0} MB; {}; load {}",
        walk.len(),
        reader.answers,
        reader.bytes as f64 / 1e6,
        reader.ids.len(),
        reader.distinct_bytes as f64 / 1e6,
        seconds(start.elapsed()),
        load()
    );
}

/// The first step on `readers` threads, each with a reader of its own, the commits shared
/// out in runs: the trees of every commit are read first, through one reader.
fn first_step_on(repo: &PathBuf, readers: usize) -> Duration {
    let source = GitRepository::open(repo).unwrap();
    let start = Instant::now();
    let reach = reach(&source);
    let mut reader = source.reader().unwrap();
    let walk: Vec<_> = source
        .commits(&reach, &[])
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut trees: BTreeMap<Oid, Oid> = BTreeMap::new();
    for answer in reader.read_many(walk.iter().map(|step| step.id), u64::MAX) {
        let (id, object) = answer.unwrap();
        let bytes = object.unwrap().bytes.unwrap();
        trees.insert(id, Commit::parse(&bytes).unwrap().tree().unwrap());
    }
    let pairs: Vec<(Option<Oid>, Oid)> = walk
        .iter()
        .map(|step| (step.parents.first().map(|p| trees[p]), trees[&step.id]))
        .collect();
    let chunk = pairs.len().div_ceil(readers);
    std::thread::scope(|scope| {
        for part in pairs.chunks(chunk) {
            let source = &source;
            scope.spawn(move || {
                let mut reader = source.reader().unwrap();
                let mut trees = Trees::new(KEPT);
                for &(old, new) in part {
                    for change in changes(&mut reader, &mut trees, old, new, Config::default()) {
                        change.unwrap();
                    }
                }
            });
        }
    });
    start.elapsed()
}

#[test]
#[ignore = "a measurement on a large repository: see the top of the file"]
fn the_first_step_on_several_readers() {
    let Some(repo) = repository() else {
        return;
    };
    for readers in [1, 2, 4, 8] {
        let before = load();
        let git = git_alone(&repo);
        println!(
            "git rev-list | git diff-tree: {}; load {before} before",
            seconds(git.time)
        );
        let before = load();
        let time = first_step_on(&repo, readers);
        println!(
            "the first step on {readers} readers: {} ({:.2}x git); load {before} before, {} after",
            seconds(time),
            time.as_secs_f64() / git.time.as_secs_f64(),
            load()
        );
    }
}
