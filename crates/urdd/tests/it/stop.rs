//! The trial of stops during calls: the whole server runs on the simulated environment,
//! a client writes to one of its repositories through the network, several calls at once,
//! and a seeded nemesis stops the server (as SIGTERM does) or cuts its power at moments of
//! the seed, then starts it again. At the end, after one last power cut, every write that
//! was acknowledged must be there: each content, each changeset, and the workspace and the
//! ref at least as far as they were last answered to be.
//!
//! Each stop must also end, and end with every repository closed: once the server's run
//! returns, the repository opens at once, its lock free.
//!
//! `URDD_SEEDS` sets how many seeds the trial tries (by default [`DEFAULT_SEEDS`]), and
//! `URDD_SEED` runs one seed alone, with `replay`.
//!
//! A seed is a trial, event for event: the same seed twice gives the same trace and the
//! same counts, so that a seed that fails can be run again.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use common::{changeset, default_workspace, encoded};
use urd_auth::{Op, Repos, Token};
use urd_engine::{Error, MAX_ITEMS, RefName, RefRules, RepoApi};
use urd_env::sim::{CrashMode, DiskFaults, Sim, SimBuilder, SimEnv, Trace};
use urd_env::{Env, Net};
use urd_local::{Local, Options as LocalOptions};
use urd_rpc::RemoteClient;
use urd_types::id::{ChangesetId, ContentId};
use urdd::{
    CommandError, Config, CreateError, FolderError, Limits, Options, Server, admin, folder, tokens,
};

/// The seeds the trial tries by default.
const DEFAULT_SEEDS: u64 = 8;

/// The simulated time the nemesis runs for, each seed.
const TRIAL: Duration = Duration::from_secs(3);

const SERVER: &str = "server";
const PORT: u16 = 7700;
const ADMIN_PORT: u16 = 7701;
const REPO: &str = "mono";

fn seeds() -> u64 {
    std::env::var("URDD_SEEDS")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(DEFAULT_SEEDS)
}

/// The data folder on the server's disk.
fn data() -> PathBuf {
    PathBuf::from("/data")
}

/// What the trial counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Stats {
    contents: usize,
    commits: usize,
    moves: usize,
    failed_calls: usize,
    stops: usize,
    power_cuts: usize,
    boots: usize,
}

/// What the client, the server and the nemesis share.
#[derive(Default)]
struct Record {
    /// The nemesis asks the server to stop.
    stop: bool,
    /// The clients end.
    finishing: bool,
    /// The contents acknowledged, with their bytes.
    contents: Vec<(ContentId, Vec<u8>)>,
    /// The changesets acknowledged.
    changesets: Vec<ChangesetId>,
    /// The workspace as last answered: its head and version.
    workspace: Option<(ChangesetId, u64)>,
    /// The ref as last answered.
    reference: Option<(ChangesetId, u64)>,
    checked: bool,
    violations: Vec<String>,
    stats: Stats,
    /// The token the clients send: minted by the server once its folder is made.
    token: Option<Token>,
}

type Shared = Arc<Mutex<Record>>;

fn lock(shared: &Shared) -> MutexGuard<'_, Record> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The configuration of the server: a short time for the calls in flight at a stop, so
/// that some stops cut calls.
fn config() -> Config {
    Config {
        limits: Limits {
            stop_time: Duration::from_millis(40),
            ..Limits::default()
        },
        ..Config::default()
    }
}

/// The disk: an operation takes 10 to 100 µs and a sync 1 to 4 ms, so that power cuts land
/// during syncs.
fn healthy() -> DiskFaults {
    DiskFaults {
        min_latency: Duration::from_micros(10),
        max_latency: Duration::from_micros(100),
        min_sync_latency: Duration::from_millis(1),
        max_sync_latency: Duration::from_millis(4),
        ..DiskFaults::default()
    }
}

#[test]
fn every_write_acknowledged_before_a_stop_is_there_after_it() {
    let seeds = seeds();
    let mut total = Stats::default();
    for seed in 0..seeds {
        let Trial {
            violations,
            stats,
            trace,
        } = trial(seed);
        assert!(violations.is_empty(), "seed {seed}: {violations:#?}");
        eprintln!("seed {seed}: {stats:?} {}", digest(&trace));
        assert!(
            stats.contents >= 1 && stats.commits >= 1 && stats.boots >= 2,
            "seed {seed}: the trial did nothing: {stats:?}"
        );
        total.contents += stats.contents;
        total.commits += stats.commits;
        total.moves += stats.moves;
        total.failed_calls += stats.failed_calls;
        total.stops += stats.stops;
        total.power_cuts += stats.power_cuts;
        total.boots += stats.boots;
    }
    println!("{seeds} seeds: {total:?}");
    // Over the run, each kind of event, and calls that a stop or a cut failed.
    let floor = usize::try_from(seeds).unwrap();
    assert!(
        total.stops >= floor
            && total.power_cuts >= floor / 2
            && total.moves >= floor
            && total.failed_calls >= floor,
        "{seeds} seeds did too little: {total:?}"
    );
}

#[test]
#[ignore = "runs alone the seed that URDD_SEED names"]
fn replay() {
    let seed = std::env::var("URDD_SEED")
        .expect("URDD_SEED names the seed to run")
        .parse()
        .expect("URDD_SEED is a number");
    let Trial {
        violations,
        stats,
        trace,
    } = trial(seed);
    eprintln!("seed {seed}: {stats:?} {}", digest(&trace));
    assert!(violations.is_empty(), "seed {seed}: {violations:#?}");
}

/// The seeds that [`the_same_seed_runs_the_same_trial_twice`] runs.
const TWICE: [u64; 2] = [3, 45];

#[test]
fn the_same_seed_runs_the_same_trial_twice() {
    for seed in TWICE {
        let (first, second) = (trial(seed), trial(seed));
        let (a, b) = (first.trace.to_bytes(), second.trace.to_bytes());
        assert!(
            a == b,
            "seed {seed}: the traces part at event {:?}: {:?} / {:?}",
            first.trace.first_difference(&second.trace),
            first
                .trace
                .first_difference(&second.trace)
                .and_then(|at| first.trace.events().get(at))
                .map(ToString::to_string),
            first
                .trace
                .first_difference(&second.trace)
                .and_then(|at| second.trace.events().get(at))
                .map(ToString::to_string),
        );
        assert_eq!(
            format!("{:?} {:?}", first.stats, first.violations),
            format!("{:?} {:?}", second.stats, second.violations),
            "seed {seed}"
        );
        assert!(
            first.stats.boots >= 2 && first.trace.len() > 1000,
            "seed {seed}: the trial did little: {:?}, {} events",
            first.stats,
            first.trace.len()
        );
    }
}

/// What a trial found and did.
struct Trial {
    violations: Vec<String>,
    stats: Stats,
    /// Every event of its simulation.
    trace: Trace,
}

/// The start of the digest of `trace`, in hexadecimal: runs of a seed are the same when
/// theirs are, across processes too.
fn digest(trace: &Trace) -> String {
    trace.digest()[..8]
        .iter()
        .fold(String::new(), |mut digest, byte| {
            let _ = write!(digest, "{byte:02x}");
            digest
        })
}

/// Runs the trial of `seed`: its violations, what it did, and its trace.
fn trial(seed: u64) -> Trial {
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_secs(600))
        .tick(Duration::from_millis(1))
        .build();
    let shared = Shared::default();
    let host = Arc::clone(&shared);
    sim.host(SERVER, move |env| server(env, Arc::clone(&host)))
        .unwrap();
    sim.set_disk_faults(SERVER, healthy()).unwrap();
    let client = Arc::clone(&shared);
    sim.client("client", move |env| writer(env, client))
        .unwrap();
    nemesis(&mut sim, &shared);
    lock(&shared).finishing = true;
    if !sim.is_running(SERVER).unwrap() {
        sim.restart(SERVER).unwrap();
    }
    sim.run().unwrap();
    // What was acknowledged survives even a power cut right after.
    let mut faults = healthy();
    faults.crash_mode = CrashMode::AnySubset;
    sim.set_disk_faults(SERVER, faults).unwrap();
    sim.crash(SERVER).unwrap();
    sim.restart(SERVER).unwrap();
    let checker = Arc::clone(&shared);
    sim.client("checker", move |env| check(env, checker))
        .unwrap();
    sim.run().unwrap();
    let mut record = lock(&shared);
    if !record.checked {
        record
            .violations
            .push("the repository was never checked".to_owned());
    }
    Trial {
        violations: std::mem::take(&mut record.violations),
        stats: record.stats,
        trace: sim.trace(),
    }
}

/// Stops the server, cuts its power, at moments of the seed, for [`TRIAL`].
fn nemesis(sim: &mut Sim<'_>, shared: &Shared) {
    let mut rng = sim.rng("nemesis");
    while sim.elapsed() < TRIAL {
        let pause = rng.duration(Duration::from_millis(20), Duration::from_millis(300));
        sim.run_for(pause).unwrap();
        if !sim.is_running(SERVER).unwrap() {
            sim.restart(SERVER).unwrap();
            continue;
        }
        match rng.below(10) {
            0..=3 => {
                lock(shared).stop = true;
                lock(shared).stats.stops += 1;
                let deadline = sim.elapsed() + Duration::from_secs(30);
                while sim.is_running(SERVER).unwrap() {
                    if sim.elapsed() > deadline {
                        lock(shared)
                            .violations
                            .push("a stop did not end within 30 s".to_owned());
                        break;
                    }
                    sim.step().unwrap();
                }
                sim.restart(SERVER).unwrap();
            }
            4..=6 => {
                let mut faults = healthy();
                faults.crash_mode = if rng.chance(0.5) {
                    CrashMode::Prefix
                } else {
                    CrashMode::AnySubset
                };
                sim.set_disk_faults(SERVER, faults).unwrap();
                sim.crash(SERVER).unwrap();
                sim.restart(SERVER).unwrap();
                lock(shared).stats.power_cuts += 1;
            }
            _ => {}
        }
    }
}

/// The server's software, at each boot: makes the data folder and its repository the first
/// time (or finishes them after a cut), serves until asked to stop, then checks that the
/// repository was closed.
async fn server(env: SimEnv, shared: Shared) -> io::Result<()> {
    lock(&shared).stats.boots += 1;
    let dir = data();
    loop {
        match folder::init(&env, &dir, &config()).await {
            Ok(()) | Err(FolderError::Exists { .. }) => break,
            Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    }
    loop {
        match admin::create(&env, &dir, REPO).await {
            Ok(_) | Err(CommandError::Create(CreateError::Exists { .. })) => break,
            Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    }
    if lock(&shared).token.is_none() {
        let token = tokens::mint(
            &env,
            &dir,
            "trial",
            &Repos::All,
            Op::Write,
            Duration::from_hours(24),
        )
        .await
        .map_err(io::Error::other)?;
        lock(&shared).token = Some(token);
    }
    let server = Server::open(env.clone(), &dir, Options::default())
        .await
        .map_err(io::Error::other)?;
    let listener = env.net().bind(PORT).await?;
    let admin = env.net().bind(ADMIN_PORT).await?;
    let asked = Arc::clone(&shared);
    let stop = async move {
        loop {
            if std::mem::take(&mut lock(&asked).stop) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    server
        .run(listener, admin, stop)
        .await
        .map_err(io::Error::other)?;
    let name = urdd::RepoName::new(REPO).unwrap();
    let store = folder::find(&env, &dir, &name)
        .await
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no repository"))?
        .join(folder::STORE_DIR);
    match Local::open(env.clone(), &store, LocalOptions::default()).await {
        Ok(local) => drop(local.close().await),
        Err(error) => lock(&shared).violations.push(format!(
            "the repository was not closed at the stop: {error}"
        )),
    }
    Ok(())
}

/// A client of the repository, which gives up on a call after `timeout`, with the token
/// of the server, once it has minted one.
async fn client(env: &SimEnv, shared: &Shared, timeout: Duration) -> RemoteClient {
    let token = loop {
        if let Some(token) = lock(shared).token.clone() {
            break token;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    };
    RemoteClient::new(env, &format!("http://{SERVER}:{PORT}/{REPO}"))
        .unwrap()
        .with_timeout(timeout)
        .with_token(&token)
}

/// The writer: three loops at once, until the trial finishes: contents put, changesets
/// created on the default workspace, and a ref moved after them.
async fn writer(env: SimEnv, shared: Shared) -> io::Result<()> {
    let repo = client(&env, &shared, Duration::from_secs(2)).await;
    let seed = env.random_u64()?;
    tokio::join!(
        put_contents(&repo, &shared, "p0", seed),
        put_contents(&repo, &shared, "p1", seed.rotate_left(17)),
        commit(&repo, &shared),
        move_ref(&repo, &shared),
    );
    Ok(())
}

/// Whether the trial finishes.
fn finishing(shared: &Shared) -> bool {
    lock(shared).finishing
}

/// Counts a call that failed, and waits a little before the next.
async fn failed(shared: &Shared) {
    lock(shared).stats.failed_calls += 1;
    tokio::time::sleep(Duration::from_millis(5)).await;
}

/// Puts contents of `tag`, of sizes from a few bytes to 64 KiB, one after the other.
async fn put_contents(repo: &RemoteClient, shared: &Shared, tag: &str, seed: u64) {
    let mut n = 0_u64;
    while !finishing(shared) {
        n += 1;
        let turn = u32::try_from(n % 64).unwrap();
        let size = usize::try_from(seed.rotate_left(turn) % (64 << 10)).unwrap();
        let mut bytes = format!("{tag} {n}\n").into_bytes();
        bytes.resize(bytes.len() + size, b'.');
        match repo.put_contents(vec![bytes.clone()]).await {
            Ok(ids) => {
                let mut record = lock(shared);
                record.contents.push((ids[0], bytes));
                record.stats.contents += 1;
            }
            Err(_) => failed(shared).await,
        }
    }
}

/// Creates changesets on the default workspace, each over the last; after a failure, reads
/// the workspace again, as the creation may have happened.
async fn commit(repo: &RemoteClient, shared: &Shared) {
    let mut known: Option<(Option<ChangesetId>, u64)> = None;
    let mut n = 0_i64;
    while !finishing(shared) {
        let Some((head, version)) = known else {
            match repo.workspace(&default_workspace()).await {
                Ok(Some(workspace)) => known = Some((workspace.head, workspace.version)),
                Ok(None) => panic!("no default workspace"),
                Err(_) => failed(shared).await,
            }
            continue;
        };
        n += 1;
        let bytes = format!("commit {n}\n").into_bytes();
        if repo.put_contents(vec![bytes.clone()]).await.is_err() {
            failed(shared).await;
            continue;
        }
        let parents: Vec<ChangesetId> = head.into_iter().collect();
        let (encoded, id) = encoded(&changeset(&parents, "log.txt", &bytes, n));
        match repo
            .create_changesets(&default_workspace(), vec![encoded], version)
            .await
        {
            Ok(created) => {
                known = Some((Some(created.head), created.version));
                let mut record = lock(shared);
                record.changesets.push(id);
                record.workspace = Some((created.head, created.version));
                record.stats.commits += 1;
            }
            Err(Error::Moved { now: Some(now) }) => known = Some((now.head, now.version)),
            Err(_) => {
                known = None;
                failed(shared).await;
            }
        }
    }
}

/// Moves the ref `main` to the last head of the workspace acknowledged, making it the
/// first time.
async fn move_ref(repo: &RemoteClient, shared: &Shared) {
    let main = RefName::new("main").unwrap();
    let mut known: Option<(ChangesetId, u64)> = None;
    while !finishing(shared) {
        let target = lock(shared).workspace.map(|(head, _)| head);
        let Some(target) = target.filter(|target| Some(*target) != known.map(|(head, _)| head))
        else {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        };
        let answer = match known {
            None => repo.make_ref(&main, target, RefRules::default()).await,
            Some((_, version)) => repo.move_ref(&main, target, version).await,
        };
        match answer {
            Ok(moved) => {
                known = Some((moved.head, moved.version));
                let mut record = lock(shared);
                record.reference = Some((moved.head, moved.version));
                record.stats.moves += 1;
            }
            Err(Error::RefMoved { now }) => known = now.map(|now| (now.head, now.version)),
            // An older head than the ref's, made by a move whose answer was lost.
            Err(Error::Refused(_)) => match repo.reference(&main).await {
                Ok(now) => known = now.map(|now| (now.head, now.version)),
                Err(_) => failed(shared).await,
            },
            Err(_) => {
                known = None;
                failed(shared).await;
                if let Ok(now) = repo.reference(&main).await {
                    known = now.map(|now| (now.head, now.version));
                }
            }
        }
    }
}

/// Checks that everything acknowledged is there.
async fn check(env: SimEnv, shared: Shared) -> io::Result<()> {
    let repo = client(&env, &shared, Duration::from_secs(5)).await;
    // The server boots: wait for it to answer.
    let mut tries = 0;
    while repo.has_contents(&[]).await.is_err() {
        tries += 1;
        assert!(
            tries < 1000,
            "the server never answered after the last restart"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (contents, changesets, workspace, reference) = {
        let record = lock(&shared);
        (
            record.contents.clone(),
            record.changesets.clone(),
            record.workspace,
            record.reference,
        )
    };
    let mut violations = Vec::new();
    for chunk in contents.chunks(MAX_ITEMS) {
        let ids: Vec<ContentId> = chunk.iter().map(|(id, _)| *id).collect();
        let held = repo.has_contents(&ids).await.unwrap();
        for ((id, bytes), held) in chunk.iter().zip(held) {
            if !held {
                violations.push(format!("content {id} acknowledged, then lost"));
            } else if repo.read_content(*id).await.unwrap().as_deref() != Some(&bytes[..]) {
                violations.push(format!("content {id} reads back otherwise"));
            }
        }
    }
    for chunk in changesets.chunks(MAX_ITEMS) {
        let found = repo.changesets(chunk).await.unwrap();
        for (id, found) in chunk.iter().zip(found) {
            if found.is_none() {
                violations.push(format!("changeset {id} acknowledged, then lost"));
            }
        }
    }
    if let Some((head, version)) = workspace {
        let now = repo.workspace(&default_workspace()).await.unwrap().unwrap();
        let reached = match now.head {
            Some(now_head) => repo.is_ancestor(head, now_head).await.unwrap(),
            None => false,
        };
        if now.version < version || !reached {
            violations.push(format!(
                "the workspace was answered at {head} (version {version}), and is at \
                 {:?} (version {})",
                now.head, now.version
            ));
        }
    }
    if let Some((head, version)) = reference {
        let main = RefName::new("main").unwrap();
        match repo.reference(&main).await.unwrap() {
            Some(now)
                if now.version >= version && repo.is_ancestor(head, now.head).await.unwrap() => {}
            now => violations.push(format!(
                "the ref was answered at {head} (version {version}), and is {now:?}"
            )),
        }
    }
    let mut record = lock(&shared);
    record.violations.extend(violations);
    record.checked = true;
    Ok(())
}
