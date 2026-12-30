//! `urd import git` on a simulated disk, from a repository of git on the real one: cut by a
//! power cut right after it said a batch was imported, the batch is there when the machine
//! boots again, and the import run again ends as one run would; and a command started
//! during an import gives up waiting for the repository's lock, and says it is in use.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "the repository of git is on the real disk, in a directory of its own"
)]

use crate::support;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use support::git;
use support::{Ran, init, no_vars, urd};
use urd_cli::repo;
use urd_cli::repository::Location;
use urd_cli::{Call, Exit};
use urd_engine::Oid;
use urd_engine::{RepoApi, SourceId, SourceName};
use urd_env::sim::{DiskFaults, SimBuilder, SimEnv};
use urd_types::id::ChangesetId;

const HOST: &str = "machine";

/// What a repository holds of an import: its refs and its tags, by name, and the changeset
/// each commit is mapped to.
type State = (
    BTreeMap<String, ChangesetId>,
    BTreeMap<String, ChangesetId>,
    Vec<Option<ChangesetId>>,
);

/// A directory of the real disk for the repository of git, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("urd-cli-{name}-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Standard error, which the test reads while the command runs.
#[derive(Clone, Default)]
struct Shared(Rc<RefCell<Vec<u8>>>);

impl io::Write for Shared {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Shared {
    /// The most commits a progress line said were imported.
    fn imported(&self) -> u64 {
        let text = String::from_utf8_lossy(&self.0.borrow()).into_owned();
        text.split('\r')
            .filter_map(|line| {
                let rest = line.split("imported ").nth(1)?;
                rest.split(|c: char| !c.is_ascii_digit())
                    .next()?
                    .parse()
                    .ok()
            })
            .max()
            .unwrap_or(0)
    }
}

/// The disk of the import: every operation takes 1 to 3 ms, and a sync 2 to 6 ms, so that a
/// batch takes seconds of the simulation's time.
fn slow_disk() -> DiskFaults {
    DiskFaults {
        min_latency: Duration::from_millis(1),
        max_latency: Duration::from_millis(3),
        min_sync_latency: Duration::from_millis(2),
        max_sync_latency: Duration::from_millis(6),
        ..DiskFaults::default()
    }
}

/// Runs `urd import git <repo>` in `w`, its standard error a terminal written to `err`.
async fn import(env: &SimEnv, w: &Path, repo: &Path, err: &mut Shared) -> Exit {
    let call = Call {
        args: ["import", "git", repo.to_str().unwrap()]
            .iter()
            .map(OsString::from)
            .collect(),
        cwd: w.to_path_buf(),
        vars: no_vars(),
        stdout_is_terminal: false,
        stderr_is_terminal: true,
        utc_offset: || Some(0),
        stdin: urd_cli::Stdin::empty(),
    };
    let mut out = Vec::new();
    urd_cli::run(env.clone(), call, &mut out, err).await
}

/// What the repository in `w` holds: its refs and tags by name, and the changeset each of
/// `commits` is mapped to.
async fn end_state(env: &SimEnv, w: &Path, commits: &[Oid]) -> State {
    let opened = repo::open(env, &Location::of_top(w.to_path_buf()))
        .await
        .unwrap();
    let api = &opened.engine;
    let refs = api
        .refs(None, 1000)
        .await
        .unwrap()
        .refs
        .into_iter()
        .map(|(name, reference)| (name.as_str().to_owned(), reference.head))
        .collect();
    let tags = api
        .tags(None, 1000)
        .await
        .unwrap()
        .tags
        .into_iter()
        .map(|(name, tag)| (name.as_str().to_owned(), tag.changeset))
        .collect();
    let source = SourceName::new("git").unwrap();
    let mut mapped = Vec::new();
    if api.declaration(&source).await.unwrap().is_some() {
        for chunk in commits.chunks(1000) {
            let ids: Vec<SourceId> = chunk
                .iter()
                .map(|commit| SourceId::new(commit.as_bytes().to_vec()).unwrap())
                .collect();
            mapped.extend(api.mapped_ids(&source, &ids).await.unwrap());
        }
    } else {
        mapped = vec![None; commits.len()];
    }
    opened.local.close().await.unwrap();
    (refs, tags, mapped)
}

/// The commits of the line in `repo`, parents first.
fn commits_of(repo: &git::Repo) -> Vec<Oid> {
    let listed = repo.git(&["rev-list", "--reverse", "master"]);
    String::from_utf8(listed)
        .unwrap()
        .lines()
        .map(|hex| Oid::from_hex(hex.as_bytes()).unwrap())
        .collect()
}

#[test]
fn an_import_cut_after_a_batch_keeps_it_and_ends_as_one_run_when_run_again() {
    if !git::available() {
        return;
    }
    let scratch = Scratch::new("import-cut");
    // Two batches and a little more.
    let line = git::line(&scratch.0, "line.git", 1100);
    let commits = Rc::new(commits_of(&line));
    let repo_dir = line.dir.clone();
    let mut sim = SimBuilder::new(11)
        .duration(Duration::from_secs(7200))
        .build();
    let err = Shared::default();
    let boots = Rc::new(Cell::new(0));
    let ready = Rc::new(Cell::new(false));
    let found: Rc<RefCell<Option<(u64, State, State)>>> = Rc::default();
    {
        let (err, boots, ready, found, commits) = (
            err.clone(),
            boots.clone(),
            ready.clone(),
            found.clone(),
            commits.clone(),
        );
        sim.host(HOST, move |env: SimEnv| {
            let boot = boots.get();
            boots.set(boot + 1);
            let (mut err, ready, found, commits, repo_dir) = (
                err.clone(),
                ready.clone(),
                found.clone(),
                commits.clone(),
                repo_dir.clone(),
            );
            async move {
                let w = Path::new("/w");
                if boot == 0 {
                    init(&env, w).await;
                    ready.set(true);
                    let exit = import(&env, w, &repo_dir, &mut err).await;
                    panic!("the import ended before the cut: {exit:?}");
                }
                // What the cut left: at least what the import said was imported.
                let (_, _, left) = end_state(&env, w, &commits).await;
                let durable = left.iter().filter(|mapped| mapped.is_some()).count() as u64;
                // Run again, to its end.
                let mut again = Shared::default();
                let exit = import(&env, w, &repo_dir, &mut again).await;
                assert_eq!(exit, Exit::Ok);
                let resumed = end_state(&env, w, &commits).await;
                // One run, uncut, in another repository.
                let other = Path::new("/other");
                init(&env, other).await;
                let exit = import(&env, other, &repo_dir, &mut Shared::default()).await;
                assert_eq!(exit, Exit::Ok);
                let whole = end_state(&env, other, &commits).await;
                *found.borrow_mut() = Some((durable, resumed, whole));
                std::future::pending().await
            }
        })
        .unwrap();
    }
    while !ready.get() {
        sim.step().unwrap();
    }
    sim.set_disk_faults(HOST, slow_disk()).unwrap();
    // Until the import says a batch is imported, which it says once the batch is durable.
    let deadline = sim.elapsed() + Duration::from_secs(3600);
    while err.imported() == 0 {
        assert!(sim.elapsed() < deadline, "no batch said imported");
        sim.step().unwrap();
    }
    let said = err.imported();
    sim.crash(HOST).unwrap();
    sim.set_disk_faults(HOST, DiskFaults::default()).unwrap();
    sim.restart(HOST).unwrap();
    let deadline = sim.elapsed() + Duration::from_secs(3600);
    while found.borrow().is_none() {
        assert!(sim.elapsed() < deadline, "the runs after the cut hang");
        sim.step().unwrap();
    }
    let (durable, resumed, whole) = found.borrow_mut().take().unwrap();
    assert!(said >= 1000, "{said}");
    assert!(
        durable >= said,
        "the import said {said} commits were imported; {durable} were after the cut"
    );
    assert_eq!(resumed, whole);
    assert!(resumed.2.iter().all(Option::is_some));
    assert_eq!(resumed.0.keys().collect::<Vec<_>>(), ["main"]);
    assert_eq!(resumed.1.keys().collect::<Vec<_>>(), ["end"]);
}

#[test]
fn a_command_started_during_an_import_gives_up_and_says_the_repository_is_in_use() {
    if !git::available() {
        return;
    }
    let scratch = Scratch::new("import-lock");
    // Long enough for the import to hold the lock past the status's wait, which starts at
    // one second and lasts five: on the slow disk, 1,000 commits take about nine seconds.
    let line = git::line(&scratch.0, "line.git", 1000);
    let repo_dir = line.dir.clone();
    let mut sim = SimBuilder::new(12)
        .duration(Duration::from_secs(7200))
        .build();
    let ran: Rc<RefCell<Option<(Exit, Ran, Ran)>>> = Rc::default();
    {
        let ran = ran.clone();
        sim.client("test", move |env: SimEnv| {
            let ran = ran.clone();
            async move {
                let w = Path::new("/w");
                init(&env, w).await;
                let importing = async {
                    let exit = import(&env, w, &repo_dir, &mut Shared::default()).await;
                    let elapsed = tokio::time::Instant::now();
                    (exit, elapsed)
                };
                let waiting = async {
                    // Once the import holds the lock.
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let started = tokio::time::Instant::now();
                    let status = urd(&env, w, &no_vars(), &["status", "--json"]).await;
                    (status, started.elapsed())
                };
                let ((exit, ended), (status, waited)) = tokio::join!(importing, waiting);
                assert!(
                    waited >= repo::LOCK_WAIT,
                    "the status waited {waited:?}, the import ended at {ended:?}"
                );
                let after = urd(&env, w, &no_vars(), &["status", "--json"]).await;
                *ran.borrow_mut() = Some((exit, status, after));
                Ok(())
            }
        })
        .unwrap();
    }
    sim.set_disk_faults("test", slow_disk()).unwrap();
    sim.run().unwrap();
    let (exit, status, after) = ran.borrow_mut().take().unwrap();
    assert_eq!(exit, Exit::Ok);
    assert_eq!(status.exit, Exit::Retry, "{status:?}");
    let document: serde_json::Value = serde_json::from_str(&status.out).unwrap();
    assert_eq!(document["code"], "in-use");
    // The lock records nothing of its holder: the message names no command.
    assert!(
        document["message"]
            .as_str()
            .unwrap()
            .starts_with("the repository is in use: another command holds its lock"),
        "{document}"
    );
    assert_eq!(after.exit, Exit::Ok, "{after:?}");
}
