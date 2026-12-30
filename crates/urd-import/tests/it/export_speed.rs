//! The export of a whole history, timed beside git's own export: printed, not asserted,
//! since a machine shared with other work gives times that vary.
//!
//! They read the repository of Urd that `import_speed`'s `a_whole_import` made (under the
//! build's folder for tests, `import-bench/urd-whole`) and the repository of git it came
//! from, which `URD_IMPORT_BENCH_REPO` names; they write to neither. What they make goes
//! under `import-bench/` too. Run them in a release build, one at a time, each in a process
//! of its own so that its peak memory is its own:
//!
//! ```sh
//! URD_IMPORT_BENCH_REPO=/path/to/the/repository \
//!   cargo test --release -p urd-import --test it -- --ignored --nocapture \
//!   --test-threads 1 --exact export_speed::<name>
//! ```
//!
//! - `their_export`: git's export of every reference to a file, with the options a history
//!   with a tag of a tag and a tag of a tree needs;
//! - `our_export`: the export of every ref and tag to a file, each ref as the branch git
//!   had for it; the report's counts and reasons;
//! - `our_report`: the report alone;
//! - `their_import` and `our_import`: `git fast-import` of each stream into a new
//!   repository; then, for ours, how many references and commits came back as they were.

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

use std::collections::BTreeMap;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use urd_engine::{Engine, RepoApi};
use urd_env::RealEnv;
use urd_import::export::{Export, Reason, export, report};
use urd_import::git::GitRepository;
use urd_import::names::propose;
use urd_import::source::Repository as _;
use urd_local::{Local, Options};

/// The repository of git, if one is named.
fn repository() -> Option<PathBuf> {
    let repo = std::env::var_os("URD_IMPORT_BENCH_REPO").map(PathBuf::from);
    if repo.is_none() {
        eprintln!("URD_IMPORT_BENCH_REPO is not set: nothing to measure");
    }
    repo
}

/// Where the measurements read and make what they make.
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

fn mib(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1 << 20)
}

/// The references of the repository of git at `repo`, by whole name.
fn references_of(repo: &Path) -> BTreeMap<String, String> {
    let out = git()
        .env("GIT_DIR", repo)
        .args(["for-each-ref", "--format=%(objectname) %(refname)"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            let (id, name) = line.split_once(' ').unwrap();
            (name.to_owned(), id.to_owned())
        })
        .collect()
}

/// The repository of Urd the import made, opened; the export of every ref and tag, each
/// ref as the branch git had for it.
async fn open() -> (impl RepoApi, Local<RealEnv>, Export) {
    let repo = repository().unwrap();
    let dir = work().join("urd-whole");
    assert!(dir.exists(), "run import_speed's a_whole_import first");
    let env = RealEnv::new();
    let local = Local::open(env.clone(), &dir, Options::default())
        .await
        .unwrap();
    let (engine, _) = Engine::init(env, local.clone(), local.meta().clone())
        .await
        .unwrap();
    let git = GitRepository::open(&repo).unwrap();
    let proposal = propose(&git.references().unwrap(), &git.head().unwrap());
    let mut export = Export::everything(&engine).await.unwrap();
    for out in &mut export.refs {
        if let Some(named) = proposal.refs.iter().find(|named| named.name == out.name) {
            let branch = named.reference.name.strip_prefix(b"refs/heads/").unwrap();
            out.branch = urd_git::stream::RefName::new(branch).unwrap();
        }
    }
    (engine, local, export)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn their_export() {
    let Some(repo) = repository() else { return };
    let file = work().join("their.stream");
    println!("git's export, load before {}", load());
    let start = Instant::now();
    let status = git()
        .env("GIT_DIR", &repo)
        .args([
            "fast-export",
            "--all",
            "--signed-tags=verbatim",
            "--reencode=no",
            "--mark-tags",
            "--tag-of-filtered-object=drop",
        ])
        .stdout(std::fs::File::create(&file).unwrap())
        .status()
        .unwrap();
    assert!(status.success());
    println!(
        "  {:.1} s, {:.0} MiB written, load after {}",
        start.elapsed().as_secs_f64(),
        mib(std::fs::metadata(&file).unwrap().len()),
        load()
    );
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn our_export() {
    if repository().is_none() {
        return;
    }
    let file = work().join("our.stream");
    println!("our export, load before {}", load());
    let (took, report) = runtime().block_on(async {
        let (engine, local, export_) = open().await;
        let out = BufWriter::with_capacity(1 << 20, std::fs::File::create(&file).unwrap());
        let start = Instant::now();
        let (report, out) = export(&engine, &export_, out, |_| {}).await.unwrap();
        // Flushed, not synced: git syncs nothing of what it writes to its output either.
        drop(out.into_inner().unwrap());
        let took = start.elapsed();
        local.close().await.unwrap();
        (took, report)
    });
    println!(
        "  {:.1} s, {:.0} MiB written, peak memory {:.0} MiB, load after {}",
        took.as_secs_f64(),
        mib(std::fs::metadata(&file).unwrap().len()),
        memory("VmHWM:").unwrap_or(0.0),
        load()
    );
    println!("  commits: {:?}", report.commits);
    println!("  reasons: {:?}", report.reasons);
    println!("  held at most: {:?}", report.held);
    println!(
        "  refs: {} of {} exact; tags: {} of {} exact",
        report.refs.iter().filter(|out| out.is_exact()).count(),
        report.refs.len(),
        report.tags.iter().filter(|tag| tag.is_exact()).count(),
        report.tags.len()
    );
    let mut tag_reasons: BTreeMap<String, usize> = BTreeMap::new();
    for tag in &report.tags {
        if let Some(reason) = &tag.reason {
            *tag_reasons.entry(format!("{reason:?}")).or_default() += 1;
        }
    }
    println!("  tags by reason: {tag_reasons:?}");
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn our_report() {
    if repository().is_none() {
        return;
    }
    println!("our report alone, load before {}", load());
    let (took, report, own) = runtime().block_on(async {
        let (engine, local, export_) = open().await;
        let start = Instant::now();
        let mut own: BTreeMap<String, usize> = BTreeMap::new();
        let report = report(&engine, &export_, |commit| {
            let kind = match &commit.reason {
                None | Some(Reason::Parent(_)) => return,
                Some(Reason::Header(name)) => {
                    format!("a header `{}`", String::from_utf8_lossy(name))
                }
                Some(Reason::Mode { mode, .. }) => format!("a mode {mode}"),
                Some(Reason::Entry { why, .. }) => format!("an entry: {why}"),
                Some(other) => other.to_string(),
            };
            *own.entry(kind).or_default() += 1;
        })
        .await
        .unwrap();
        let took = start.elapsed();
        local.close().await.unwrap();
        (took, report, own)
    });
    println!(
        "  {:.1} s, peak memory {:.0} MiB, load after {}",
        took.as_secs_f64(),
        memory("VmHWM:").unwrap_or(0.0),
        load()
    );
    println!(
        "  commits: {:?}; reasons: {:?}",
        report.commits, report.reasons
    );
    println!("  commits that differ for a reason of their own: {own:?}");
}

/// `git fast-import` of the stream `name` into a new repository.
fn import_stream(name: &str) -> PathBuf {
    let stream = work().join(format!("{name}.stream"));
    assert!(stream.exists(), "make the stream {name} first");
    let dest = work().join(format!("{name}.git"));
    if dest.exists() {
        std::fs::remove_dir_all(&dest).unwrap();
    }
    assert!(
        git()
            .args(["init", "-q", "--bare"])
            .arg(&dest)
            .status()
            .unwrap()
            .success()
    );
    println!("git fast-import of {name}, load before {}", load());
    let start = Instant::now();
    let status = git()
        .env("GIT_DIR", &dest)
        .args(["fast-import", "--quiet"])
        .stdin(std::fs::File::open(&stream).unwrap())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    println!(
        "  {:.1} s, load after {}",
        start.elapsed().as_secs_f64(),
        load()
    );
    dest
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn their_import() {
    if repository().is_none() {
        return;
    }
    let dest = import_stream("their");
    std::fs::remove_dir_all(dest).unwrap();
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn our_import() {
    let Some(repo) = repository() else { return };
    let dest = import_stream("our");
    let theirs = references_of(&repo);
    let ours = references_of(&dest);
    let same = ours
        .iter()
        .filter(|(name, id)| theirs.get(*name) == Some(id))
        .count();
    println!(
        "  references: {} made, {same} at the id they had in git, of {} there",
        ours.len(),
        theirs.len()
    );
    let listed = |repo: &Path| {
        let out = git()
            .env("GIT_DIR", repo)
            .args(["rev-list", "--all"])
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect::<std::collections::BTreeSet<String>>()
    };
    let (theirs, ours) = (listed(&repo), listed(&dest));
    println!(
        "  commits: {} made, {} at the id they had in git, of {} there",
        ours.len(),
        ours.intersection(&theirs).count(),
        theirs.len()
    );
    std::fs::remove_dir_all(dest).unwrap();
}
