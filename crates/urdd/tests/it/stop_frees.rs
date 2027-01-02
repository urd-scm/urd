//! A stop frees every repository, whatever it cut: once the server's run returns, the store
//! of each repository opens at once, its lock free, and nothing of the server touches the
//! disk any more: nor the replica of the cluster's directory, which is closed. The data
//! folder's lock is freed last: nothing of the server touches the disk after it.
//!
//! Each test stops a server, in the simulation, at every moment of one call in turn, a
//! millisecond apart: on a disk where every operation takes a millisecond, so that the
//! call's work spans many moments, and with a stop's time limit of a millisecond, so that
//! the stop cuts the call wherever it is.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use common::signin::delete_repo;
use urd_auth::{Op, Repos, Token};
use urd_engine::RepoApi as _;
use urd_env::sim::{DiskFaults, Event, EventKind, SimBuilder, SimEnv};
use urd_env::{Env, Net};
use urd_local::{Local, Options as LocalOptions};
use urd_rpc::RemoteClient;
use urdd::{
    CommandError, Config, CreateError, FolderError, Limits, Options, RepoName, Server, admin,
    folder, tokens,
};

const SERVER: &str = "server";
const PORT: u16 = 7700;
const ADMIN_PORT: u16 = 7701;
const REPO: &str = "mono";

/// The start of the simulations' wall clock.
const EPOCH: SystemTime = SystemTime::UNIX_EPOCH;

/// How long after its run returned the server is watched for a touch of its disk: longer
/// than the tick of the replica of the cluster's directory, a second, at each of which it
/// reads the directory while it is open.
const QUIET: Duration = Duration::from_secs(3);

/// The most moments a test tries: past them, the call was never answered.
const MOMENTS: u64 = 2_000;

/// What the server and its client share in one run.
#[derive(Default)]
struct Shared {
    /// The token the client sends, once the server minted it and listens.
    token: Option<Token>,
    /// Set by the client as its call starts, which the stop counts from.
    started: bool,
    /// Whether the call was answered, once it ended.
    answered: Option<bool>,
    /// When the server's run returned, and when the watch of its disk ended.
    quiet: Option<(SystemTime, SystemTime)>,
    /// What the server found wrong after its run.
    violations: Vec<String>,
    /// Set once the server looked.
    checked: bool,
}

type Share = Arc<Mutex<Shared>>;

fn lock(shared: &Share) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A disk on which every operation takes a millisecond, and every sync two.
fn slow() -> DiskFaults {
    DiskFaults {
        min_latency: Duration::from_millis(1),
        max_latency: Duration::from_millis(1),
        min_sync_latency: Duration::from_millis(2),
        max_sync_latency: Duration::from_millis(2),
        ..DiskFaults::default()
    }
}

/// The data folder on the server's disk.
fn data() -> PathBuf {
    PathBuf::from("/data")
}

/// Where the server keeps its replica of the cluster's directory.
fn cluster() -> PathBuf {
    data().join(urd_ca::store::CLUSTER_DIR)
}

/// Makes the data folder, its repository and a token of an administrator.
async fn make(env: &SimEnv) -> io::Result<Token> {
    let config = Config {
        limits: Limits {
            stop_time: Duration::from_millis(1),
            ..Limits::default()
        },
        ..Config::default()
    };
    let dir = data();
    match folder::init(env, &dir, &config).await {
        Ok(()) | Err(FolderError::Exists { .. }) => {}
        Err(error) => return Err(io::Error::other(error)),
    }
    match admin::create(env, &dir, REPO).await {
        Ok(_) | Err(CommandError::Create(CreateError::Exists { .. })) => {}
        Err(error) => return Err(io::Error::other(error)),
    }
    let day = Duration::from_hours(24);
    tokens::mint(env, &dir, "trial", &Repos::All, Op::Admin, day)
        .await
        .map_err(io::Error::other)
}

/// The server: serves until `after` past the start of the client's call, then stops; once
/// its run returned, watches that nothing touches its disk for [`QUIET`], then opens the
/// store of the repository.
async fn server(env: SimEnv, shared: Share, after: Duration) -> io::Result<()> {
    let token = make(&env).await?;
    let dir = data();
    // Found before the run: a repository deleted keeps its directory, in the trash.
    let store = folder::find(&env, &dir, &RepoName::new(REPO).unwrap())
        .await
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no repository"))?
        .join(folder::STORE_DIR);
    let server = Server::open(env.clone(), &dir, Options::default())
        .await
        .map_err(io::Error::other)?;
    let listener = env.net().bind(PORT).await?;
    let admin = env.net().bind(ADMIN_PORT).await?;
    lock(&shared).token = Some(token);
    let asked = Arc::clone(&shared);
    let stop = async move {
        while !lock(&asked).started {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        tokio::time::sleep(after).await;
    };
    server
        .run(listener, admin, stop)
        .await
        .map_err(io::Error::other)?;
    let returned = env.now();
    tokio::time::sleep(QUIET).await;
    lock(&shared).quiet = Some((returned, env.now()));
    match Local::open(env.clone(), &store, LocalOptions::default()).await {
        Ok(local) => drop(local.close().await),
        Err(error) => lock(&shared).violations.push(format!(
            "the repository was not closed when the run returned: {error}"
        )),
    }
    lock(&shared).checked = true;
    Ok(())
}

/// A client of the repository, with the server's token once it has minted one.
async fn client(shared: &Share, env: &SimEnv) -> RemoteClient {
    let token = loop {
        if let Some(token) = lock(shared).token.clone() {
            break token;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    };
    RemoteClient::new(env, &format!("http://{SERVER}:{PORT}/{REPO}"))
        .unwrap()
        .with_timeout(Duration::from_secs(30))
        .with_token(&token)
}

/// What a run found wrong, and whether its call was answered.
struct Found {
    violations: Vec<String>,
    answered: bool,
}

/// Runs a server stopped `after` past the start of the call that `call` makes with its
/// client, once `ready` made its own.
fn stopped<R, RF, C, CF>(after: Duration, ready: R, call: C) -> Found
where
    R: Fn(RemoteClient) -> RF + 'static,
    RF: Future<Output = ()>,
    C: Fn(RemoteClient) -> CF + 'static,
    CF: Future<Output = bool>,
{
    let mut sim = SimBuilder::new(1)
        .epoch(EPOCH)
        .duration(Duration::from_secs(120))
        .build();
    let shared = Share::default();
    let host = Arc::clone(&shared);
    sim.host(SERVER, move |env| server(env, Arc::clone(&host), after))
        .unwrap();
    sim.set_disk_faults(SERVER, slow()).unwrap();
    let asking = Arc::clone(&shared);
    let (ready, call) = (Arc::new(ready), Arc::new(call));
    sim.client("client", move |env| {
        let (shared, ready, call) = (Arc::clone(&asking), Arc::clone(&ready), Arc::clone(&call));
        async move {
            let repo = client(&shared, &env).await;
            ready(repo.clone()).await;
            lock(&shared).started = true;
            let answered = call(repo).await;
            lock(&shared).answered = Some(answered);
            while !lock(&shared).checked {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok(())
        }
    })
    .unwrap();
    sim.run().unwrap();
    let trace = sim.trace();
    let mut shared = lock(&shared);
    let mut violations = std::mem::take(&mut shared.violations);
    let (returned, watched) = shared.quiet.expect("the server never stopped");
    let (from, to) = (since(returned), since(watched));
    let (directory, touched): (Vec<String>, Vec<String>) = trace
        .events()
        .iter()
        .filter(|event| event.host == SERVER && event.kind == EventKind::Disk)
        .filter(|event| event.at > from && event.at < to)
        .map(ToString::to_string)
        .partition(|event| event.contains(&format!("{}/", cluster().display())));
    if !directory.is_empty() {
        violations.push(format!(
            "the replica of the cluster's directory was not closed when the run returned: \
             {directory:#?}"
        ));
    }
    if !touched.is_empty() {
        violations.push(format!(
            "the disk was touched after the run returned: {touched:#?}"
        ));
    }
    violations.extend(after_freed(trace.events(), from));
    Found {
        violations,
        answered: shared.answered.unwrap_or(false),
    }
}

/// What the server did to its disk, in `events`, once it freed its data folder's lock, up to
/// `returned`, when its run returned: nothing, as the folder is freed last, so that no other
/// server takes it while a store of this one is open.
fn after_freed(events: &[Event], returned: Duration) -> Option<String> {
    let freed = format!("unlock {} ", data().join(folder::LOCK_FILE).display());
    let mine: Vec<&Event> = events
        .iter()
        .filter(|event| event.host == SERVER && event.kind == EventKind::Disk)
        .filter(|event| event.at <= returned)
        .collect();
    let last = mine
        .iter()
        .rposition(|event| event.detail.starts_with(&freed))?;
    let after: Vec<String> = mine[last + 1..].iter().map(ToString::to_string).collect();
    (!after.is_empty())
        .then(|| format!("the disk was touched after the folder was freed: {after:#?}"))
}

/// The simulated time of the wall-clock time `at`.
fn since(at: SystemTime) -> Duration {
    at.duration_since(EPOCH).unwrap()
}

/// Stops a server at each millisecond of the call `call` in turn, until a stop comes after
/// its answer: every run must free the repository.
fn at_every_moment<R, RF, C, CF>(ready: R, call: C)
where
    R: Fn(RemoteClient) -> RF + Clone + 'static,
    RF: Future<Output = ()>,
    C: Fn(RemoteClient) -> CF + Clone + 'static,
    CF: Future<Output = bool>,
{
    for moment in 0..MOMENTS {
        let found = stopped(Duration::from_millis(moment), ready.clone(), call.clone());
        assert!(
            found.violations.is_empty(),
            "stopped {moment} ms into the call: {:#?}",
            found.violations
        );
        if found.answered {
            eprintln!("answered when stopped {moment} ms into the call");
            return;
        }
    }
    panic!("the call was never answered in {MOMENTS} ms");
}

#[test]
fn a_stop_at_any_moment_of_an_opening_frees_the_repository() {
    // The first call opens the repository, on its way in.
    at_every_moment(
        |_| async {},
        |repo| async move { repo.has_contents(&[]).await.is_ok() },
    );
}

#[test]
fn a_stop_at_any_moment_of_a_delete_frees_the_repository() {
    // The repository open, its delete closes it, alone, as the stop begins.
    at_every_moment(
        |repo| async move { drop(repo.has_contents(&[]).await.unwrap()) },
        |repo| async move { delete_repo(&repo, REPO).await.is_ok() },
    );
}
