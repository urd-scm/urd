//! No answer shows what a power cut could take. The whole server runs on the simulated
//! environment, where its repositories hold their writes back for barriers that the writes
//! share:
//!
//! - every method of every service, called with an empty request while a barrier is under
//!   way that slow syncs make slower, answers only once the barrier is done, but the reads
//!   of the service of objects by their ids, which answer at once;
//! - writes, lands and reads at once, with power cuts and stops at moments of the seed: at
//!   each boot, before it serves, the server's software opens the repository and checks
//!   that everything an answer showed is there (each content and changeset acknowledged,
//!   each workspace and ref at least at the version an answer showed, a write's or a
//!   read's), and that what is there is whole (the changeset and the tree of each head); a
//!   watcher of the default workspace, opened again after each cut from the last version
//!   it was given, gets each version after it once and in order, and is never told to
//!   forget one, as it would be if a cut took a move it was given;
//! - a failed sync: the answers waiting for the barrier fail, every later answer fails until
//!   the server opens the repository again, and what it finds then is whole.
//!
//! `URDD_SEEDS` sets how many seeds the trial with power cuts tries (by default
//! [`DEFAULT_SEEDS`]).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;
use crate::groups::{Written, logging_to};

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use common::{changeset, default_workspace, encoded};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;
use urd_auth::{Op, Repos, Token};
use urd_engine::{
    Engine, Error, LandRequest, MAX_ITEMS, MAX_PAGE, Ref, RefName, RefRules, RepoApi, Workspace,
    WorkspaceName,
};
use urd_env::sim::{CrashMode, DiskFaults, Sim, SimBuilder, SimEnv};
use urd_env::{Env, File as _, Fs, Net, OpenOptions};
use urd_local::{Local, Options as LocalOptions};
use urd_meta::MetaBackend;
use urd_rpc::{RemoteClient, WorkspaceEvent};
use urd_store::ObjectBackend;
use urd_types::id::{ChangesetId, ContentId};
use urdd::{
    CommandError, Config, CreateError, FolderError, Limits, Options, Server, admin, folder, tokens,
};

/// The seeds the trial with power cuts tries by default.
const DEFAULT_SEEDS: u64 = 6;

/// The simulated time the nemesis runs for, each seed: long enough that every seed lands,
/// though each boot opens the repository's group twice (the check, then the first call),
/// each opening electing its one voter, durably, before it answers; each workspace made
/// makes its bubble's store, durably; and each land promotes what it lands out of its
/// bubble, in two more durable steps before its transaction.
const TRIAL: Duration = Duration::from_secs(7);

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

/// The store of the repository in the data folder, as its record places it.
async fn store(env: &SimEnv) -> io::Result<PathBuf> {
    let name = urdd::RepoName::new(REPO).unwrap();
    match folder::find(env, &data(), &name).await {
        Ok(Some(at)) => Ok(at.join(folder::STORE_DIR)),
        Ok(None) => Err(io::Error::new(io::ErrorKind::NotFound, "no repository")),
        Err(error) => Err(io::Error::other(error)),
    }
}

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// The value `mutex` guards, whatever a panic left.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What answers showed: everything a power cut must leave there.
#[derive(Clone, Debug, Default)]
struct Facts {
    contents: BTreeSet<ContentId>,
    /// Each changeset made, and the workspace it was made in: it reads there, in that
    /// workspace's bubble; none for one landed, which reads with no workspace's context.
    changesets: BTreeMap<ChangesetId, Option<String>>,
    /// The highest version each workspace was shown at, and its head then.
    workspaces: BTreeMap<String, (u64, Option<ChangesetId>)>,
    /// The highest version each ref was shown at, and its head then.
    refs: BTreeMap<String, (u64, ChangesetId)>,
}

impl Facts {
    fn workspace(&mut self, name: &str, head: Option<ChangesetId>, version: u64) {
        let shown = self.workspaces.entry(name.to_owned()).or_insert((0, None));
        if version > shown.0 {
            *shown = (version, head);
        }
    }

    fn reference(&mut self, name: &str, reference: &Ref) {
        let shown = self
            .refs
            .entry(name.to_owned())
            .or_insert((0, reference.head));
        if reference.version > shown.0 {
            *shown = (reference.version, reference.head);
        }
    }

    fn len(&self) -> usize {
        self.contents.len() + self.changesets.len() + self.workspaces.len() + self.refs.len()
    }
}

/// What a trial counts.
#[derive(Clone, Copy, Debug, Default)]
struct Stats {
    commits: usize,
    lands: usize,
    reads: usize,
    watched: usize,
    /// The moves of the default workspace its watcher was given.
    workspace_moves: usize,
    failed_calls: usize,
    power_cuts: usize,
    stops: usize,
    boots: usize,
    checks: usize,
}

/// What the clients, the server's software and the nemesis share.
#[derive(Default)]
struct Shared {
    /// The token the clients send: minted by the server once its folder is made.
    token: Mutex<Option<Token>>,
    /// The nemesis asks the server to stop.
    stop: AtomicBool,
    /// Whether the repository was made: a boot after makes it no more.
    made: AtomicBool,
    /// The clients end.
    finishing: AtomicBool,
    /// Whether the server checks the repository at each boot after the first.
    check_at_boot: bool,
    facts: Mutex<Facts>,
    /// What broke the rule, each once, though each boot's check finds it again.
    violations: Mutex<BTreeSet<String>>,
    stats: Mutex<Stats>,
}

impl Shared {
    fn checking() -> Arc<Self> {
        Arc::new(Self {
            check_at_boot: true,
            ..Self::default()
        })
    }

    fn finishing(&self) -> bool {
        self.finishing.load(Ordering::SeqCst)
    }

    fn facts(&self) -> MutexGuard<'_, Facts> {
        lock(&self.facts)
    }

    fn stats(&self) -> MutexGuard<'_, Stats> {
        lock(&self.stats)
    }

    fn violation(&self, why: String) {
        lock(&self.violations).insert(why);
    }

    /// Counts a call that failed, and waits a little before the next.
    async fn failed(&self) {
        self.stats().failed_calls += 1;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The configuration of the server: a short time for the calls in flight at a stop.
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
/// during barriers.
fn healthy() -> DiskFaults {
    DiskFaults {
        min_latency: Duration::from_micros(10),
        max_latency: Duration::from_micros(100),
        min_sync_latency: Duration::from_millis(1),
        max_sync_latency: Duration::from_millis(4),
        ..DiskFaults::default()
    }
}

/// The server's software, at each boot: makes the data folder and its repository the first
/// time (or finishes them after a cut), checks the repository after the first boot if
/// asked, then serves until asked to stop.
async fn server(env: SimEnv, shared: Arc<Shared>) -> io::Result<()> {
    let boot = {
        let mut stats = shared.stats();
        stats.boots += 1;
        stats.boots
    };
    let dir = data();
    loop {
        match folder::init(&env, &dir, &config()).await {
            Ok(()) | Err(FolderError::Exists { .. }) => break,
            Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    }
    while !shared.made.load(Ordering::SeqCst) {
        match admin::create(&env, &dir, REPO).await {
            Ok(_) | Err(CommandError::Create(CreateError::Exists { .. })) => {
                shared.made.store(true, Ordering::SeqCst);
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    }
    if lock(&shared.token).is_none() {
        let token = tokens::mint(
            &env,
            &dir,
            "trial",
            &Repos::All,
            Op::Admin,
            Duration::from_hours(24),
        )
        .await
        .map_err(io::Error::other)?;
        *lock(&shared.token) = Some(token);
    }
    if boot > 1 && shared.check_at_boot {
        check(&env, &shared).await;
    }
    let server = Server::open(env.clone(), &dir, Options::default())
        .await
        .map_err(io::Error::other)?;
    let listener = env.net().bind(PORT).await?;
    let admin = env.net().bind(ADMIN_PORT).await?;
    let asked = Arc::clone(&shared);
    let stop = async move {
        while !asked.stop.swap(false, Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    server
        .run(listener, admin, stop)
        .await
        .map_err(io::Error::other)
}

/// Opens the repository, as the server is not serving yet, and checks that everything the
/// answers showed is there and whole.
async fn check(env: &SimEnv, shared: &Shared) {
    let opened = match store(env).await {
        Ok(store) => Local::open(env.clone(), &store, LocalOptions::default())
            .await
            .map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    let local = match opened {
        Ok(local) => local,
        Err(error) => {
            shared.violation(format!("the repository does not open: {error}"));
            return;
        }
    };
    let meta = local.meta().clone();
    match Engine::open(env.clone(), local.clone(), meta).await {
        Ok(engine) => {
            let facts = shared.facts().clone();
            for why in verify(&engine, &facts).await {
                shared.violation(why);
            }
        }
        Err(error) => shared.violation(format!("the engine does not open: {error}")),
    }
    drop(local.close().await);
    shared.stats().checks += 1;
}

/// What of `facts` is not in `repo`, and what in it is not whole.
async fn verify<O: ObjectBackend, M: MetaBackend>(
    repo: &Engine<SimEnv, O, M>,
    facts: &Facts,
) -> Vec<String> {
    let mut violations = Vec::new();
    if let Err(error) = shown(repo, facts, &mut violations).await {
        violations.push(format!("a read failed: {error}"));
    }
    if let Err(error) = whole(repo, &mut violations).await {
        violations.push(format!("a read failed: {error}"));
    }
    violations
}

/// Pushes to `violations` what of `facts` is not in `repo`: each changeset read with no
/// workspace's context, then, if it is not there, in the workspace it was made in.
///
/// A workspace reads the permanent store past its bubble, so a changeset found there reads
/// in its workspace too; and a check that opened the store of every workspace's bubble, at
/// every boot, would take the time of the trial from the server.
async fn shown<O: ObjectBackend, M: MetaBackend>(
    repo: &Engine<SimEnv, O, M>,
    facts: &Facts,
    violations: &mut Vec<String>,
) -> Result<(), Error> {
    let contents: Vec<ContentId> = facts.contents.iter().copied().collect();
    for chunk in contents.chunks(MAX_ITEMS) {
        for (id, held) in chunk.iter().zip(repo.has_contents(chunk).await?) {
            if !held {
                violations.push(format!("content {id} acknowledged, then lost"));
            }
        }
    }
    let made: Vec<ChangesetId> = facts.changesets.keys().copied().collect();
    let mut missing: BTreeMap<Option<&str>, Vec<ChangesetId>> = BTreeMap::new();
    for chunk in made.chunks(MAX_ITEMS) {
        for (id, found) in chunk.iter().zip(repo.changesets(chunk).await?) {
            if found.is_none() {
                let workspace = facts.changesets[id].as_deref();
                missing.entry(workspace).or_default().push(*id);
            }
        }
    }
    for (workspace, changesets) in missing {
        let Some(name) = workspace else {
            for id in changesets {
                violations.push(format!("changeset {id} shown landed, then lost"));
            }
            continue;
        };
        let there = repo.in_workspace(&WorkspaceName::new(name).unwrap());
        for chunk in changesets.chunks(MAX_ITEMS) {
            for (id, found) in chunk.iter().zip(there.changesets(chunk).await?) {
                if found.is_none() {
                    violations.push(format!("changeset {id} shown in {name}, then lost"));
                }
            }
        }
    }
    for (name, (version, head)) in &facts.workspaces {
        let now = repo
            .workspace(&WorkspaceName::new(name.as_str()).unwrap())
            .await?;
        let kept = now.is_some_and(|now| {
            now.version > *version || (now.version == *version && now.head == *head)
        });
        if !kept {
            violations.push(format!(
                "the workspace {name} was shown at version {version} ({head:?}), and is now \
                 {now:?}"
            ));
        }
    }
    for (name, (version, head)) in &facts.refs {
        let now = repo
            .reference(&RefName::new(name.as_str()).unwrap())
            .await?;
        let kept = now.as_ref().is_some_and(|now| {
            now.version > *version || (now.version == *version && now.head == *head)
        });
        if !kept {
            violations.push(format!(
                "the ref {name} was shown at version {version} ({head}), and is now {now:?}"
            ));
        }
    }
    Ok(())
}

/// Pushes to `violations` each head of a ref or a workspace of `repo` whose changeset or
/// tree does not read: a ref's with no workspace's context; a workspace's the same way, or
/// in it if it is not in the permanent store, as [`shown`] reads.
async fn whole<O: ObjectBackend, M: MetaBackend>(
    repo: &Engine<SimEnv, O, M>,
    violations: &mut Vec<String>,
) -> Result<(), Error> {
    let mut heads = Vec::new();
    let refs = repo.refs(None, MAX_PAGE).await?;
    heads.extend(
        refs.refs
            .iter()
            .map(|(name, now)| (format!("ref {name}"), None, now.head)),
    );
    let mut after: Option<WorkspaceName> = None;
    loop {
        let page = repo.workspaces(None, after.as_ref(), MAX_PAGE).await?;
        for (name, info) in &page.workspaces {
            if let Some(head) = info.head {
                heads.push((format!("workspace {name}"), Some(name.clone()), head));
            }
        }
        if !page.more {
            break;
        }
        after = page.workspaces.last().map(|(name, _)| name.clone());
    }
    for (what, workspace, head) in heads {
        let mut there = repo.clone();
        let mut read = there.changesets(&[head]).await;
        if let (Ok(found), Some(name)) = (&read, workspace)
            && found.first().is_some_and(Option::is_none)
        {
            there = repo.in_workspace(&name);
            read = there.changesets(&[head]).await;
        }
        match read {
            Ok(found) if found.first().is_some_and(Option::is_some) => {}
            found => {
                violations.push(format!(
                    "the head {head} of {what} does not read: {found:?}"
                ));
                continue;
            }
        }
        if let Err(error) = there.list_dir(head, None, None, 10).await {
            violations.push(format!(
                "the tree of {head}, head of {what}, does not read: {error}"
            ));
        }
    }
    Ok(())
}

/// A client of the repository, which gives up on a call after two seconds, with the token
/// of the server once it has minted one.
async fn client(env: &SimEnv, shared: &Shared) -> RemoteClient {
    patient_client(env, shared, Duration::from_secs(2)).await
}

/// A client of the repository, which gives up on a call after `timeout`.
async fn patient_client(env: &SimEnv, shared: &Shared, timeout: Duration) -> RemoteClient {
    RemoteClient::new(env, &format!("http://{SERVER}:{PORT}/{REPO}"))
        .unwrap()
        .with_timeout(timeout)
        .with_token(&token(shared).await)
}

/// The token of the server, once it has minted one.
async fn token(shared: &Shared) -> Token {
    loop {
        if let Some(token) = lock(&shared.token).clone() {
            return token;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

// ---------------------------------------------------------------------------------------
// Every method waits.

/// The reads of objects by their ids, which answer at once: a client learns an id only from
/// an answer that waited, or from bytes it holds.
const AT_ONCE: &[(&str, &str)] = &[
    (urd_proto::OBJECTS_SERVICE, "Get"),
    (urd_proto::OBJECTS_SERVICE, "Expand"),
    (urd_proto::OBJECTS_SERVICE, "Has"),
];

/// The package of the daemon of a machine, which no server of repositories serves.
const NODE_PACKAGE: &str = "urd.node.";

/// The packages of the services of the server itself, signing in, its users and the list
/// of its repositories, whose calls read and write no repository.
const SERVER_PACKAGES: [&str; 3] = ["urd.auth.", "urd.users.", "urd.repos."];

/// Every method of every service of a repository that the definitions in `urd-proto`
/// declare, as `(package.Service, Method)`, and whether it answers with a stream.
fn declared_methods() -> BTreeMap<(String, String), bool> {
    let env = urd_env::RealEnv::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../urd-proto/proto");
    let mut methods = BTreeMap::new();
    let mut dirs = vec![root];
    while let Some(dir) = dirs.pop() {
        for entry in env.fs().read_dir(&dir).unwrap() {
            let path = dir.join(&entry.name);
            if entry.kind == urd_env::EntryKind::Dir {
                dirs.push(path);
                continue;
            }
            if path
                .extension()
                .is_none_or(|extension| extension != "proto")
            {
                continue;
            }
            let file = env.fs().open(&path, &OpenOptions::read_only()).unwrap();
            let mut bytes = vec![0; usize::try_from(file.len().unwrap()).unwrap()];
            file.read_exact_at(&mut bytes, 0).unwrap();
            let text = String::from_utf8(bytes).unwrap();
            let (mut package, mut service) = (String::new(), String::new());
            for line in text.lines().map(str::trim) {
                if let Some(rest) = line.strip_prefix("package ") {
                    rest.trim_end_matches(';').trim().clone_into(&mut package);
                } else if let Some(rest) = line.strip_prefix("service ") {
                    rest.trim_end_matches('{').trim().clone_into(&mut service);
                } else if let Some(rest) = line.strip_prefix("rpc ")
                    && !package.starts_with(NODE_PACKAGE)
                    && !SERVER_PACKAGES
                        .iter()
                        .any(|server| package.starts_with(server))
                {
                    let method = rest.split('(').next().unwrap().trim().to_owned();
                    let streams = rest.contains("returns (stream ");
                    methods.insert((format!("{package}.{service}"), method), streams);
                }
            }
        }
    }
    methods
}

/// The time the server takes to answer a call of `method` of `service` with an empty
/// message in JSON, with `token`: until its whole answer for a call of one answer, until the
/// first bytes of its stream for one that streams; and the status line.
async fn timed_call(
    env: &SimEnv,
    token: &Token,
    (service, method): (&str, &str),
    streams: bool,
) -> (Duration, String) {
    let begun = Instant::now();
    let mut stream = env.net().connect(SERVER, PORT).await.unwrap();
    let (kind, body): (&str, Vec<u8>) = if streams {
        // One message in its envelope: no flags, its length, its bytes.
        let mut body = vec![0, 0, 0, 0, 2];
        body.extend_from_slice(b"{}");
        ("application/connect+json", body)
    } else {
        ("application/json", b"{}".to_vec())
    };
    let head = format!(
        "POST /{REPO}/{service}/{method} HTTP/1.1\r\nHost: {SERVER}\r\nContent-Type: {kind}\r\n\
         Content-Length: {}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
        body.len(),
        token.as_str()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(&body).await.unwrap();
    let mut answer = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let read = tokio::time::timeout(Duration::from_secs(30), stream.read(&mut buffer))
            .await
            .unwrap_or_else(|_| panic!("{service}/{method} never answered"))
            .unwrap();
        if read == 0 {
            break;
        }
        answer.extend_from_slice(&buffer[..read]);
        if streams
            && let Some(end) = answer.windows(4).position(|w| w == b"\r\n\r\n")
            && answer.len() > end + 4
        {
            break;
        }
    }
    let took = begun.elapsed();
    let status = String::from_utf8_lossy(&answer)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
    (took, status)
}

/// How long the server takes to answer each method while a barrier is under way: what the
/// client of the simulation found.
type Timings = Vec<((String, String), Duration, String, Duration)>;

#[test]
fn every_method_answers_once_what_it_could_have_seen_is_durable_but_reads_of_objects() {
    let mut sim = SimBuilder::new(11)
        .duration(Duration::from_secs(3600))
        .tick(Duration::from_millis(1))
        .build();
    let shared = Arc::new(Shared::default());
    let host = Arc::clone(&shared);
    sim.host(SERVER, move |env| server(env, Arc::clone(&host)))
        .unwrap();
    // A sync takes 100 ms: a barrier, several.
    let slow = DiskFaults {
        min_sync_latency: Duration::from_millis(100),
        max_sync_latency: Duration::from_millis(100),
        ..healthy()
    };
    sim.set_disk_faults(SERVER, slow).unwrap();
    let timings: Arc<Mutex<Timings>> = Arc::default();
    let (found, client_shared) = (Arc::clone(&timings), Arc::clone(&shared));
    sim.client("client", move |env| async move {
        let repo = patient_client(&env, &client_shared, Duration::from_secs(600)).await;
        let token = token(&client_shared).await;
        // The repository opens with a first call; a ref, for the watch of refs to show.
        while repo.has_contents(&[]).await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (head, _) = common::commit(&repo, None, 1, "f", b"x\n", 1).await;
        repo.make_ref(&main_ref(), head, RefRules::default())
            .await
            .unwrap();
        for (n, ((service, method), streams)) in declared_methods().into_iter().enumerate() {
            // A write whose barrier is under way when the call comes.
            let bytes = format!("pending {n}\n").into_bytes();
            let written = async {
                let begun = Instant::now();
                repo.put_contents(vec![bytes]).await.unwrap();
                begun.elapsed()
            };
            let called = async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                timed_call(&env, &token, (&service, &method), streams).await
            };
            let (wrote, (took, status)) = tokio::join!(written, called);
            lock(&found).push(((service, method), took, status, wrote));
        }
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    let timings = lock(&timings).clone();
    let declared = declared_methods();
    assert_eq!(timings.len(), declared.len());
    for (service, method) in AT_ONCE {
        assert!(
            declared.contains_key(&((*service).to_owned(), (*method).to_owned())),
            "{service}/{method} is no method"
        );
        assert_eq!(urd_rpc::class(service, method), Some(Op::Read));
    }
    let mut early = Vec::new();
    for ((service, method), took, status, wrote) in &timings {
        // The write itself waited for its barrier.
        assert!(
            *wrote >= Duration::from_millis(100),
            "a write took {wrote:?}"
        );
        assert!(
            status.starts_with("HTTP/1.1"),
            "{service}/{method}: {status}"
        );
        let at_once = AT_ONCE.contains(&(service.as_str(), method.as_str()));
        if at_once {
            assert!(
                *took < Duration::from_millis(50),
                "{service}/{method}, a read of objects by id, waited {took:?}: {status}"
            );
        } else if *took < Duration::from_millis(100) {
            early.push(format!("{service}/{method} answered in {took:?}: {status}"));
        }
    }
    assert!(
        early.is_empty(),
        "answered before the barrier under way ended: {early:#?}"
    );
}

// ---------------------------------------------------------------------------------------
// Writes, lands and reads, with power cuts.

#[test]
fn no_answer_shows_what_a_power_cut_takes() {
    let seeds = seeds();
    let mut total = Stats::default();
    for seed in 0..seeds {
        let (violations, stats, facts) = trial(seed);
        assert!(violations.is_empty(), "seed {seed}: {violations:#?}");
        eprintln!("seed {seed}: {facts} facts, {stats:?}");
        assert!(
            stats.commits >= 1 && stats.lands >= 1 && stats.reads >= 1 && stats.checks >= 1,
            "seed {seed}: the trial did too little: {stats:?}"
        );
        total.commits += stats.commits;
        total.lands += stats.lands;
        total.reads += stats.reads;
        total.watched += stats.watched;
        total.workspace_moves += stats.workspace_moves;
        total.failed_calls += stats.failed_calls;
        total.power_cuts += stats.power_cuts;
        total.stops += stats.stops;
        total.boots += stats.boots;
        total.checks += stats.checks;
    }
    println!("{seeds} seeds: {total:?}");
    let floor = usize::try_from(seeds).unwrap();
    assert!(
        total.power_cuts >= floor
            && total.stops >= 1
            && total.watched >= floor
            && total.workspace_moves >= floor,
        "{seeds} seeds did too little: {total:?}"
    );
}

/// Runs the trial of `seed`: its violations, what it did, and how many facts it checked.
fn trial(seed: u64) -> (BTreeSet<String>, Stats, usize) {
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_secs(600))
        .tick(Duration::from_millis(1))
        .build();
    let shared = Shared::checking();
    let host = Arc::clone(&shared);
    sim.host(SERVER, move |env| server(env, Arc::clone(&host)))
        .unwrap();
    sim.set_disk_faults(SERVER, healthy()).unwrap();
    let clients = Arc::clone(&shared);
    sim.client("clients", move |env| writers(env, clients))
        .unwrap();
    nemesis(&mut sim, &shared);
    shared.finishing.store(true, Ordering::SeqCst);
    if !sim.is_running(SERVER).unwrap() {
        sim.restart(SERVER).unwrap();
    }
    sim.run().unwrap();
    // What was shown survives even a power cut right after.
    let checks = shared.stats().checks;
    let mut faults = healthy();
    faults.crash_mode = CrashMode::AnySubset;
    sim.set_disk_faults(SERVER, faults).unwrap();
    sim.crash(SERVER).unwrap();
    sim.restart(SERVER).unwrap();
    let waiter = Arc::clone(&shared);
    sim.client("checked", move |_env| async move {
        while waiter.stats().checks == checks {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    let facts = shared.facts().len();
    let violations = std::mem::take(&mut *lock(&shared.violations));
    let stats = *shared.stats();
    (violations, stats, facts)
}

/// Cuts the server's power, or stops it, at moments of the seed, for [`TRIAL`].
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
            0..=5 => {
                let mut faults = healthy();
                faults.crash_mode = if rng.chance(0.5) {
                    CrashMode::Prefix
                } else {
                    CrashMode::AnySubset
                };
                sim.set_disk_faults(SERVER, faults).unwrap();
                sim.crash(SERVER).unwrap();
                sim.restart(SERVER).unwrap();
                shared.stats().power_cuts += 1;
            }
            6..=7 => {
                shared.stop.store(true, Ordering::SeqCst);
                shared.stats().stops += 1;
                let deadline = sim.elapsed() + Duration::from_secs(30);
                while sim.is_running(SERVER).unwrap() {
                    if sim.elapsed() > deadline {
                        shared.violation("a stop did not end within 30 s".to_owned());
                        break;
                    }
                    sim.step().unwrap();
                }
                sim.restart(SERVER).unwrap();
            }
            _ => {}
        }
    }
}

/// The clients, at once until the trial finishes: one commits on the default workspace and
/// makes the ref `main`; three land stacks onto it, each in a workspace of its own; one
/// reads the refs and the workspaces; one watches the refs, and one the default workspace.
async fn writers(env: SimEnv, shared: Arc<Shared>) -> io::Result<()> {
    let repo = client(&env, &shared).await;
    tokio::join!(
        committer(&repo, &shared),
        lander(&repo, &shared, 0),
        lander(&repo, &shared, 1),
        lander(&repo, &shared, 2),
        reader(&repo, &shared),
        watcher(&repo, &shared),
        // On the heap: the clients' futures together are too big for a thread's stack.
        Box::pin(workspace_watcher(&repo, &shared)),
    );
    Ok(())
}

/// Creates changesets on the default workspace, each over the last, and makes the ref
/// `main` at the first; after a failure, reads the workspace again.
async fn committer(repo: &RemoteClient, shared: &Shared) {
    let workspace = default_workspace();
    let mut known: Option<(Option<ChangesetId>, u64)> = None;
    let mut main_made = false;
    let mut n = 0_i64;
    while !shared.finishing() {
        let Some((head, version)) = known else {
            match repo.workspace(&workspace).await {
                Ok(Some(now)) => {
                    shared
                        .facts()
                        .workspace(workspace.as_str(), now.head, now.version);
                    known = Some((now.head, now.version));
                }
                Ok(None) => panic!("no default workspace"),
                Err(_) => shared.failed().await,
            }
            continue;
        };
        n += 1;
        let bytes = format!("commit {n}\n").into_bytes();
        let Ok(ids) = repo.put_contents(vec![bytes.clone()]).await else {
            shared.failed().await;
            continue;
        };
        shared.facts().contents.insert(ids[0]);
        let parents: Vec<ChangesetId> = head.into_iter().collect();
        let (encoded, id) = encoded(&changeset(&parents, "log.txt", &bytes, n));
        match repo
            .create_changesets(&workspace, vec![encoded], version)
            .await
        {
            Ok(created) => {
                known = Some((Some(created.head), created.version));
                let mut facts = shared.facts();
                facts
                    .changesets
                    .insert(id, Some(workspace.as_str().to_owned()));
                facts.workspace(workspace.as_str(), Some(created.head), created.version);
                drop(facts);
                shared.stats().commits += 1;
            }
            Err(Error::Moved { now: Some(now) }) => {
                shared
                    .facts()
                    .workspace(workspace.as_str(), now.head, now.version);
                known = Some((now.head, now.version));
            }
            Err(_) => {
                known = None;
                shared.failed().await;
            }
        }
        if !main_made && let Some((Some(head), _)) = known {
            match repo.make_ref(&main_ref(), head, RefRules::default()).await {
                Ok(made) => {
                    shared.facts().reference("main", &made);
                    main_made = true;
                }
                Err(Error::Refused(_)) => main_made = true,
                Err(_) => shared.failed().await,
            }
        }
    }
}

/// Lands stacks of one changeset onto `main`, each writing a file of its own, from a
/// workspace made at the ref's head.
async fn lander(repo: &RemoteClient, shared: &Shared, which: usize) {
    let main = main_ref();
    let mut n = 0_i64;
    while !shared.finishing() {
        n += 1;
        let now = match repo.reference(&main).await {
            Ok(Some(now)) => {
                shared.facts().reference("main", &now);
                now
            }
            Ok(None) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
            Err(_) => {
                shared.failed().await;
                continue;
            }
        };
        let name = format!("l{which}-{n}");
        let workspace = WorkspaceName::new(name.as_str()).unwrap();
        let Ok(info) = repo.make_workspace(&workspace, Some(now.head), None).await else {
            shared.failed().await;
            continue;
        };
        shared.facts().workspace(&name, info.head, info.version);
        let bytes = format!("land {which} {n}\n").into_bytes();
        let Ok(ids) = repo.put_contents(vec![bytes.clone()]).await else {
            shared.failed().await;
            continue;
        };
        shared.facts().contents.insert(ids[0]);
        let file = format!("l{which}/{n}");
        let (encoded, id) = encoded(&changeset(&[now.head], &file, &bytes, n));
        let Ok(created) = repo
            .create_changesets(&workspace, vec![encoded], info.version)
            .await
        else {
            shared.failed().await;
            continue;
        };
        {
            let mut facts = shared.facts();
            facts.changesets.insert(id, Some(name.clone()));
            facts.workspace(&name, Some(created.head), created.version);
        }
        let request = LandRequest {
            workspace,
            expected: created.version,
            onto: main.clone(),
            squash: false,
            message: None,
            agent: None,
        };
        match repo.land(request).await {
            Ok(landed) => {
                let mut facts = shared.facts();
                facts.reference("main", &landed.after);
                let Workspace { head, version } = landed.workspace;
                facts.workspace(&name, head, version);
                facts
                    .changesets
                    .extend(landed.landed.iter().map(|(_, now)| (*now, None)));
                drop(facts);
                shared.stats().lands += 1;
            }
            Err(_) => shared.failed().await,
        }
    }
}

/// Reads the ref `main`, the refs, the default workspace and the workspaces, again and
/// again.
async fn reader(repo: &RemoteClient, shared: &Shared) {
    let (main, workspace) = (main_ref(), default_workspace());
    while !shared.finishing() {
        let mut read = 0;
        if let Ok(Some(now)) = repo.reference(&main).await {
            shared.facts().reference("main", &now);
            read += 1;
        }
        if let Ok(page) = repo.refs(None, MAX_PAGE).await {
            let mut facts = shared.facts();
            for (name, now) in &page.refs {
                facts.reference(name.as_str(), now);
            }
            read += 1;
        }
        if let Ok(Some(now)) = repo.workspace(&workspace).await {
            shared
                .facts()
                .workspace(workspace.as_str(), now.head, now.version);
            read += 1;
        }
        if let Ok(page) = repo.workspaces(None, None, MAX_PAGE).await {
            let mut facts = shared.facts();
            for (name, info) in &page.workspaces {
                facts.workspace(name.as_str(), info.head, info.version);
            }
            read += 1;
        }
        if read == 0 {
            shared.failed().await;
        } else {
            shared.stats().reads += read;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

/// Watches every ref: each part of a watch shows refs.
async fn watcher(repo: &RemoteClient, shared: &Shared) {
    while !shared.finishing() {
        let Ok(mut watch) = repo.watch_refs(&[]).await else {
            shared.failed().await;
            continue;
        };
        while !shared.finishing() {
            match tokio::time::timeout(Duration::from_millis(100), watch.next()).await {
                Ok(Ok(Some(part))) => {
                    let mut facts = shared.facts();
                    for (name, now) in &part.refs {
                        if let Some(now) = now {
                            facts.reference(name.as_str(), now);
                        }
                    }
                    drop(facts);
                    shared.stats().watched += 1;
                }
                Ok(Ok(None) | Err(_)) => break,
                Err(_) => {}
            }
        }
    }
}

/// Watches the default workspace, again from the last version given after each cut: each
/// move given must follow the last, and no start may forget it.
async fn workspace_watcher(repo: &RemoteClient, shared: &Shared) {
    let workspace = default_workspace();
    let mut held: Option<u64> = None;
    while !shared.finishing() {
        let Ok(mut watch) = repo.watch_workspaces(&[(workspace.clone(), held)]).await else {
            shared.failed().await;
            continue;
        };
        while !shared.finishing() {
            let part = match tokio::time::timeout(Duration::from_millis(100), watch.next()).await {
                Ok(Ok(Some(part))) => part,
                Ok(Ok(None) | Err(_)) => break,
                Err(_) => continue,
            };
            let (mut violations, mut moves) = (Vec::new(), 0);
            let mut facts = shared.facts();
            for event in &part.events {
                match event {
                    WorkspaceEvent::Now {
                        version,
                        head,
                        exists,
                        reset,
                        ..
                    } => {
                        if *reset || !*exists {
                            violations.push(format!(
                                "the watch from {held:?} of the default workspace forgot it: \
                                 {event:?}"
                            ));
                        }
                        facts.workspace(workspace.as_str(), *head, *version);
                        held = Some(*version);
                    }
                    WorkspaceEvent::Moved { entry, .. } => {
                        if held.is_some() && entry.moved.previous != held {
                            violations.push(format!(
                                "the watch of the default workspace, at {held:?}, was given \
                                 {} after {:?}",
                                entry.version, entry.moved.previous
                            ));
                        }
                        facts.workspace(workspace.as_str(), entry.moved.after, entry.version);
                        held = Some(entry.version);
                        moves += 1;
                    }
                }
            }
            drop(facts);
            shared.stats().workspace_moves += moves;
            for violation in violations {
                shared.violation(violation);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// A failed sync.

/// The phase of the trial of a failed sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The disk is well.
    Before,
    /// Every sync fails.
    Failing,
    /// The disk is well again, and the server booted again.
    After,
}

/// What a call of the client of the trial of a failed sync gave, in which phase.
type Outcomes = Arc<Mutex<Vec<(Phase, Result<(), Error>)>>>;

/// The client of the test of a failed sync: one call after the other, a read of the
/// default workspace, a put, a commit; each outcome recorded with the phase it ended in.
fn writer(sim: &mut Sim<'_>, shared: &Arc<Shared>, phase: &Arc<Mutex<Phase>>, outcomes: &Outcomes) {
    let (client_shared, client_phase, client_outcomes) =
        (Arc::clone(shared), Arc::clone(phase), Arc::clone(outcomes));
    sim.client("writer", move |env| async move {
        let repo = client(&env, &client_shared).await;
        let workspace = default_workspace();
        let mut n = 0_i64;
        while !client_shared.finishing() {
            n += 1;
            let made = async {
                let now = repo.workspace(&workspace).await?.unwrap();
                let bytes = format!("commit {n}\n").into_bytes();
                let ids = repo.put_contents(vec![bytes.clone()]).await?;
                let parents: Vec<ChangesetId> = now.head.into_iter().collect();
                let (encoded, id) = encoded(&changeset(&parents, "log.txt", &bytes, n));
                let created = repo
                    .create_changesets(&workspace, vec![encoded], now.version)
                    .await?;
                Ok::<_, Error>((ids[0], id, created))
            }
            .await;
            let phase = *lock(&client_phase);
            match made {
                Ok((content, id, created)) => {
                    let mut facts = client_shared.facts();
                    facts.contents.insert(content);
                    facts
                        .changesets
                        .insert(id, Some(workspace.as_str().to_owned()));
                    facts.workspace(workspace.as_str(), Some(created.head), created.version);
                    drop(facts);
                    client_shared.stats().commits += 1;
                    lock(&client_outcomes).push((phase, Ok(())));
                }
                Err(error) => {
                    lock(&client_outcomes).push((phase, Err(error)));
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        }
        Ok(())
    })
    .unwrap();
}

/// A client of the trial of a failed sync: it starts in the simulation, and records each
/// outcome with the phase it ended in.
type Client = fn(&mut Sim<'_>, &Arc<Shared>, &Arc<Mutex<Phase>>, &Outcomes);

/// The trial of a failed sync, on the seed `seed`, with the client that `start` starts: it
/// runs until `before` calls ended on a well disk, then `failing` while every sync fails;
/// then the disk is well again, the power is cut, and the server boots again, checking the
/// repository, and serves until `after` calls succeeded. Returns the outcomes, once checked
/// that the boot checked and found everything the answers showed.
fn failed_sync(
    seed: u64,
    start: Client,
    [before, failing, after]: [usize; 3],
) -> Vec<(Phase, Result<(), Error>)> {
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_secs(600))
        .tick(Duration::from_millis(1))
        .build();
    let shared = Shared::checking();
    let host = Arc::clone(&shared);
    sim.host(SERVER, move |env| server(env, Arc::clone(&host)))
        .unwrap();
    sim.set_disk_faults(SERVER, healthy()).unwrap();
    let phase = Arc::new(Mutex::new(Phase::Before));
    let outcomes: Outcomes = Arc::default();
    start(&mut sim, &shared, &phase, &outcomes);
    let count = |phase: Phase| {
        lock(&outcomes)
            .iter()
            .filter(|(at, _)| *at == phase)
            .count()
    };
    let succeeded = |phase: Phase| {
        lock(&outcomes)
            .iter()
            .filter(|(at, outcome)| *at == phase && outcome.is_ok())
            .count()
    };
    while count(Phase::Before) < before {
        // A step answers whether the clients are done: the client is not, yet.
        assert!(!sim.step().unwrap(), "{:?}", lock(&outcomes));
    }
    *lock(&phase) = Phase::Failing;
    let faults = DiskFaults {
        sync_error: 1.0,
        ..healthy()
    };
    sim.set_disk_faults(SERVER, faults).unwrap();
    while count(Phase::Failing) < failing {
        assert!(!sim.step().unwrap(), "{:?}", lock(&outcomes));
    }
    // The disk is well again; the power is cut, and the server boots, checking.
    sim.set_disk_faults(SERVER, healthy()).unwrap();
    let checks = shared.stats().checks;
    sim.crash(SERVER).unwrap();
    *lock(&phase) = Phase::After;
    sim.restart(SERVER).unwrap();
    while succeeded(Phase::After) < after {
        assert!(!sim.step().unwrap(), "{:?}", lock(&outcomes));
    }
    shared.finishing.store(true, Ordering::SeqCst);
    sim.run().unwrap();
    assert!(shared.stats().checks > checks, "never checked");
    let violations = std::mem::take(&mut *lock(&shared.violations));
    assert!(violations.is_empty(), "{violations:#?}");
    std::mem::take(&mut *lock(&outcomes))
}

/// The outcomes of `phase` among `outcomes`, in order.
fn in_phase(outcomes: &[(Phase, Result<(), Error>)], phase: Phase) -> Vec<&Result<(), Error>> {
    outcomes
        .iter()
        .filter(|(at, _)| *at == phase)
        .map(|(_, outcome)| outcome)
        .collect()
}

#[test]
fn a_failed_sync_fails_the_answers_waiting_and_every_later_one_until_the_repository_opens_again() {
    // The trial ends once 10 commits succeeded after the repository opened again.
    let outcomes = failed_sync(3, writer, [10, 20, 10]);
    let failing = in_phase(&outcomes, Phase::Failing);
    let first = failing
        .iter()
        .position(|outcome| outcome.is_err())
        .expect("no call failed while every sync failed");
    // The calls answered before the failed barrier are durable; from it, every call fails
    // as the repository's failure, at once, none for lack of an answer.
    for outcome in &failing[first..] {
        match outcome {
            Err(Error::Failed(_)) => {}
            other => panic!("a call after the failed sync answered {other:?}"),
        }
    }
}

/// The client of the trial of a failed sync of the log alone: one call after the other,
/// each making a new workspace, which writes metadata and no object.
fn maker(sim: &mut Sim<'_>, shared: &Arc<Shared>, phase: &Arc<Mutex<Phase>>, outcomes: &Outcomes) {
    let (client_shared, client_phase, client_outcomes) =
        (Arc::clone(shared), Arc::clone(phase), Arc::clone(outcomes));
    sim.client("maker", move |env| async move {
        let repo = client(&env, &client_shared).await;
        let mut n = 0_u64;
        while !client_shared.finishing() {
            n += 1;
            let name = WorkspaceName::new(format!("made-{n}")).unwrap();
            let made = repo.make_workspace(&name, None, None).await.map(drop);
            let phase = *lock(&client_phase);
            let failed = made.is_err();
            lock(&client_outcomes).push((phase, made));
            if failed {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        Ok(())
    })
    .unwrap();
}

/// Writes of metadata alone while every sync fails: the objects have nothing to sync, so
/// the only sync that fails is that of the log of the repository's group. The repository
/// stops as it does after any failed barrier: from the call that failed, every call fails
/// as the repository's failure, refused before it reaches the store; the failure is
/// logged; and the server opens the repository again at its next start, where the trial
/// ends once 10 workspaces were made.
#[test]
fn a_failed_sync_of_the_log_alone_stops_the_repository_as_a_failed_barrier_does() {
    let log = Written::default();
    let _logging = logging_to(&log);
    let outcomes = failed_sync(5, maker, [10, 20, 10]);
    let failing = in_phase(&outcomes, Phase::Failing);
    let first = failing
        .iter()
        .position(|outcome| outcome.is_err())
        .expect("no call failed while every sync failed");
    let refused = &failing[first + 1..];
    assert!(!refused.is_empty(), "{failing:?}");
    for outcome in refused {
        match outcome {
            Err(Error::Failed(why))
                if why
                    .to_string()
                    .contains("takes nothing more until the server opens it") => {}
            other => panic!("a call after the failed sync answered {other:?}"),
        }
    }
    assert!(
        !log.lines_with("a barrier failed").is_empty(),
        "the failed barrier was not logged"
    );
}
