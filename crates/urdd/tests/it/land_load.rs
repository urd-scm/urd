//! A thousand clients landing at once onto one ref of the server, run as the program it is in
//! production, over the loopback; then the rules of landing checked from outside it. Run on
//! GitHub Actions by `.github/workflows/land.yml`, built for release:
//!
//! ```text
//! cargo test --release -p urdd --test it land_load:: -- --ignored --nocapture
//! ```
//!
//! Each client first makes its workspaces, each a stack of one changeset on the ref's first
//! head writing a file of the client's own; then all land at once, each client its stacks one
//! after the other, sending again a land answered `busy` or left unknown. A second run has one
//! stack in ten also change its client's own line of a manifest of two thousand lines, which
//! the server merges with what landed since. Once the server stopped, its store is read:
//!
//! 1. every land answered as landed is in the ref's log as it was answered, and once;
//! 2. the ref's log follows on from its making with no gap, each entry from the version and
//!    the head the one before left, the ref is at its end, and the first parents from the
//!    head walk down exactly the changesets the log landed, each once;
//! 3. the head's tree is the first head's files, plus the file of every stack the log
//!    landed, plus each client's line of the manifest: no update lost.
//!
//! A land whose every send was answered `busy` or unknown, and which the log shows landed
//! all the same, is counted apart: its client could not tell it landed. A land still
//! answered `busy` after its last send is counted too, and does not fail the test: a server
//! that sends lands back keeps the rules, and how many it sends back is what the merging run
//! measures.
//!
//! It prints, and adds to the job's summary when `GITHUB_STEP_SUMMARY` names one: the lands a
//! second (budget 300 for the lands of one file each, 500 for the merging run), each land's
//! time at the 50th and 99th percentiles, the sizes of the batches, every answer that was not
//! a land, the lands of the manifest that took more than [`BUDGET_SENDS`] sends (budget
//! none), the calls of the setup sent again (budget none), the limit of open files, and what
//! the server warned of in its log. Each run is measured [`RUNS`] times, and the budget
//! holds for the median of their rates, so that one slow run on a shared runner does not
//! fail the job. It fails if a rule is broken in any run, a land is lost for another reason
//! than `busy`, or the median of a run lands fewer a second than its budget, once every run
//! is printed. `URD_LOAD_CLIENTS` and `URD_LOAD_LANDS` set the clients and the lands of
//! each, `URD_LOAD_RUNS` how many times each is measured; a run of other sizes than the
//! full one is held to no budget.

#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "rates and times, for a person to read"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "this test runs the program, and signals it by the id of the process it started"
)]

use crate::common;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::future::Future;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::{folder_with, raw, read_file, run};
use tokio::time::Instant;
use urd_auth::{Op, Repos, Token};
use urd_engine::state::{RefLogEntry, ref_log_prefix};
use urd_engine::{
    Engine, Error, LandRefusal, LandRequest, Landed, RefName, RefRules, Refusal, RepoApi,
    WorkspaceName,
};
use urd_env::RealEnv;
use urd_local::{Local, Options as LocalOptions};
use urd_meta::{KeyRange, MetaBackend as _};
use urd_rpc::RemoteClient;
use urd_store::ObjectBackendExt as _;
use urd_types::changeset::Changeset;
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::object::ObjectType;
use urd_types::path::RepoPath;
use urd_types::tree::Entry;
use urdd::{Config, tokens};

/// The clients, and the lands each sends, unless `URD_LOAD_CLIENTS` and `URD_LOAD_LANDS`
/// say otherwise.
const CLIENTS: usize = 1_000;
const LANDS_EACH: usize = 10;

/// The manifest, whose line `1 + 2c` client `c` owns: two lines apart, so that no two
/// clients' lines touch, and each land that changes one merges.
const MANIFEST: &str = "Cargo.toml";

/// The share of the stacks of the merging run that change the manifest: one in this many.
const MERGING_EVERY: usize = 10;

/// The times a land answered `busy` or left unknown is sent, at most, before it counts as
/// lost, or as given up if the last answer was `busy`. Each `busy` costs the server three
/// merges: past this, a land that the ref's moves keep sending back only slows the others.
const SENDS: usize = 20;

/// The budget of the merging run, in lands a second.
const BUDGET_MERGING: f64 = 500.0;

/// The sends a land of the manifest may take, at most, in the budget of the merging run.
const BUDGET_SENDS: usize = 3;

/// The lines of the server's log shown, at most, of those that warn.
const WARNINGS_SHOWN: usize = 10;

/// The budget of the lands of one file each, a second.
const BUDGET: f64 = 300.0;

/// How many times each run is measured: the budget holds for the median of their rates.
const RUNS: usize = 3;

/// The size set by the variable `name`, or `default`.
fn sized(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// The duration at `quantile` of sorted `durations`.
fn at(durations: &[Duration], quantile: f64) -> Duration {
    if durations.is_empty() {
        return Duration::ZERO;
    }
    let index = ((durations.len() - 1) as f64 * quantile).round() as usize;
    durations[index]
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// The program serving a data folder, and the port of its repositories.
struct Program {
    child: Child,
    port: u16,
}

/// The file of the data folder the server's log goes to.
const LOG: &str = "urdd.log";

/// The lines of the log of the server of `dir` that warn or tell of an error, the first
/// [`WARNINGS_SHOWN`] of them, and how many there are.
fn warnings(dir: &Path) -> (Vec<String>, usize) {
    let text = String::from_utf8_lossy(&read_file(&dir.join(LOG)).unwrap_or_default()).into_owned();
    let warned: Vec<String> = text
        .lines()
        .filter(|line| line.contains("WARN") || line.contains("ERROR"))
        .map(str::to_owned)
        .collect();
    let count = warned.len();
    (warned.into_iter().take(WARNINGS_SHOWN).collect(), count)
}

/// The limit of open files of this process, which the server it starts inherits.
fn open_files() -> String {
    let shown = |limit: Option<u64>| limit.map_or_else(|| "none".to_owned(), |n| n.to_string());
    let (soft, hard) = common::open_files();
    format!("{} (hard limit {})", shown(soft), shown(hard))
}

/// Starts the program serving `dir`, its log to [`LOG`], once it answers `/healthz`.
#[allow(
    clippy::disallowed_types,
    reason = "the file of the program's log, handed to it as its standard error"
)]
fn start(dir: &Path) -> Program {
    let begun = std::time::Instant::now();
    let log = std::fs::File::create(dir.join(LOG)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_urdd"))
        .args(["serve", dir.to_str().unwrap()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .unwrap();
    loop {
        assert!(child.try_wait().unwrap().is_none(), "the server ended");
        if let Some(port) = written_port(dir)
            && healthy(port)
        {
            return Program { child, port };
        }
        assert!(begun.elapsed() < Duration::from_secs(60), "never answered");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The port of the repositories that the server of `dir` wrote, once it wrote it.
fn written_port(dir: &Path) -> Option<u16> {
    let text = String::from_utf8(read_file(&dir.join("serving")).ok()?).ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("listen = "))
        .and_then(|value| value.trim_matches('"').rsplit(':').next())
        .and_then(|port| port.parse().ok())
}

/// Whether the server on `port` answers `/healthz` with 200.
fn healthy(port: u16) -> bool {
    run(raw(
        port,
        b"GET /healthz HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n",
        Duration::from_secs(5),
    ))
    .starts_with("HTTP/1.1 200")
}

/// Stops `program` with SIGTERM, and waits for its end.
fn stop(program: Program) {
    let pid = program.child.id().to_string();
    Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    let ended = program.child.wait_with_output().unwrap();
    assert!(ended.status.success(), "{ended:?}");
}

/// What a run's stacks change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mix {
    /// A file of the client's own, each.
    Disjoint,
    /// That, and one stack in [`MERGING_EVERY`] the client's own line of the manifest.
    Merging,
}

/// The manifest of the first head, for `clients` clients.
fn manifest(clients: usize) -> Vec<u8> {
    let mut text = String::from("[dependencies]\n");
    for n in 0..clients * 2 {
        writeln!(text, "dep{n:04} = \"0\"").unwrap();
    }
    text.into_bytes()
}

/// The line of client `client` in the manifest, as its stack `stack` writes it.
fn client_line(client: usize, stack: usize) -> String {
    format!("dep{:04} = \"{client}.{stack}\"", client * 2)
}

/// `manifest` with the line of each client of `lines` as it says.
fn with_lines(manifest: &[u8], lines: &BTreeMap<usize, String>) -> Vec<u8> {
    let text = String::from_utf8_lossy(manifest);
    let mut all: Vec<String> = text.lines().map(str::to_owned).collect();
    for (client, line) in lines {
        all[1 + client * 2].clone_from(line);
    }
    let mut out = all.join("\n");
    out.push('\n');
    out.into_bytes()
}

/// A stack a client made: its land, its file, and its line of the manifest, if it has one.
struct Made {
    request: LandRequest,
    file: (RepoPath, Vec<u8>),
    line: Option<String>,
}

/// The repository: its first head and files, and each client's stacks, in order.
struct Prepared {
    base: ChangesetId,
    files: BTreeMap<RepoPath, Vec<u8>>,
    stacks: Vec<Vec<Made>>,
    took: Duration,
    /// The calls of the setup sent again, cut on their way.
    again: usize,
}

/// The times a call of the setup cut on its way is sent again, the last time failing the
/// test; and the pause before each, times the tries so far.
const SETUP_TRIES: u32 = 8;
const SETUP_PAUSE: Duration = Duration::from_millis(50);

/// Runs `call` again while it is cut on its way, up to [`SETUP_TRIES`] times, adding each
/// time sent again to `again`.
async fn on_its_way<T, F, Fut>(again: &AtomicUsize, mut call: F) -> Result<T, Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, Error>>,
{
    let mut tries = 1;
    loop {
        match call().await {
            Err(Error::Transport(_)) if tries < SETUP_TRIES => {
                again.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(SETUP_PAUSE * tries).await;
                tries += 1;
            }
            other => return other,
        }
    }
}

fn client(port: u16, token: &Token) -> RemoteClient {
    RemoteClient::new(&RealEnv::new(), &format!("http://127.0.0.1:{port}/mono"))
        .unwrap()
        .with_token(token)
}

/// Makes the first head and the ref at it, then each client's workspaces and stacks, the
/// clients at once.
async fn prepare(port: u16, token: &Token, clients: usize, lands: usize, mix: Mix) -> Prepared {
    let begun = Instant::now();
    let repo = client(port, token);
    let files = BTreeMap::from([
        (RepoPath::new(MANIFEST).unwrap(), manifest(clients)),
        (RepoPath::new("README").unwrap(), b"the load\n".to_vec()),
    ]);
    repo.put_contents(files.values().cloned().collect())
        .await
        .unwrap();
    let pairs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
        .collect();
    let bytes = common::changeset_of(&[], &pairs, 0);
    let base = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
    let default = WorkspaceName::default_workspace();
    let version = repo.workspace(&default).await.unwrap().unwrap().version;
    repo.create_changesets(&default, vec![bytes], version)
        .await
        .unwrap();
    repo.make_ref(&main_ref(), base, RefRules::default())
        .await
        .unwrap();
    let base_manifest = files[&RepoPath::new(MANIFEST).unwrap()].clone();
    // A thousand clients connecting at once: a call cut on its way is sent again, and one
    // that may have gone through is read back.
    let again = Arc::new(AtomicUsize::new(0));
    let mut tasks = tokio::task::JoinSet::new();
    for one in 0..clients {
        let repo = client(port, token);
        let base_manifest = base_manifest.clone();
        let again = Arc::clone(&again);
        tasks.spawn(async move {
            let made = make_stacks(&repo, &again, one, lands, base, &base_manifest, mix).await;
            (one, made)
        });
    }
    let mut stacks: Vec<(usize, Vec<Made>)> = Vec::new();
    while let Some(made) = tasks.join_next().await {
        stacks.push(made.unwrap());
    }
    stacks.sort_by_key(|(one, _)| *one);
    Prepared {
        base,
        files,
        stacks: stacks.into_iter().map(|(_, stacks)| stacks).collect(),
        took: begun.elapsed(),
        again: again.load(Ordering::Relaxed),
    }
}

/// Makes the `lands` workspaces of client `one`, each with its stack of one changeset on
/// `base`, as `mix` says, and returns them.
async fn make_stacks(
    repo: &RemoteClient,
    again: &AtomicUsize,
    one: usize,
    lands: usize,
    base: ChangesetId,
    base_manifest: &[u8],
    mix: Mix,
) -> Vec<Made> {
    let mut stacks = Vec::new();
    for stack in 0..lands {
        let workspace = WorkspaceName::new(format!("w{one}-{stack}")).unwrap();
        let made = on_its_way(again, || repo.make_workspace(&workspace, Some(base), None)).await;
        let version = if let Ok(info) = made {
            info.version
        } else {
            read_back(repo, again, &workspace, base).await
        };
        let path = format!("c{one:04}/{stack}");
        let bytes = format!("{one} {stack}\n").into_bytes();
        let line =
            (mix == Mix::Merging && stack == one % MERGING_EVERY).then(|| client_line(one, stack));
        let mut written = vec![(path.clone(), bytes.clone())];
        if let Some(line) = &line {
            let lines = BTreeMap::from([(one, line.clone())]);
            written.push((MANIFEST.to_owned(), with_lines(base_manifest, &lines)));
        }
        let contents: Vec<Vec<u8>> = written.iter().map(|(_, bytes)| bytes.clone()).collect();
        on_its_way(again, || repo.put_contents(contents.clone()))
            .await
            .unwrap();
        let pairs: Vec<(&str, &[u8])> = written
            .iter()
            .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
            .collect();
        let encoded = common::changeset_of(&[base], &pairs, 1);
        let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&encoded));
        let created = on_its_way(again, || {
            repo.create_changesets(&workspace, vec![encoded.clone()], version)
        })
        .await;
        let expected = if let Ok(created) = created {
            created.version
        } else {
            read_back(repo, again, &workspace, id).await
        };
        stacks.push(Made {
            request: LandRequest {
                workspace,
                expected,
                onto: main_ref(),
                squash: false,
                message: None,
                agent: None,
            },
            file: (RepoPath::new(&path).unwrap(), bytes),
            line,
        });
    }
    stacks
}

/// The version of `workspace`, which a send cut on its way back left at `head`: the call
/// went through.
async fn read_back(
    repo: &RemoteClient,
    again: &AtomicUsize,
    workspace: &WorkspaceName,
    head: ChangesetId,
) -> u64 {
    let info = on_its_way(again, || repo.workspace(workspace)).await;
    let info = info.unwrap().expect("the workspace was made");
    assert_eq!(
        info.head,
        Some(head),
        "{workspace} is not as the call left it"
    );
    info.version
}

/// A land answered as landed: its request, and the answer.
struct Answered {
    request: LandRequest,
    landed: Landed,
    /// The times it was sent.
    sends: usize,
}

/// What the lands got.
#[derive(Default)]
struct Landing {
    elapsed: Duration,
    /// The time of each land answered as landed, from its first send.
    times: Vec<Duration>,
    answered: Vec<Answered>,
    /// The answers that were not lands, by kind; the lands never answered as landed, by
    /// workspace, with their last answer; and of those, the ones still answered `busy` at
    /// their last send.
    others: BTreeMap<String, usize>,
    lost: Vec<(String, String)>,
    gave_up: BTreeSet<String>,
}

/// Whether `error` is the answer `busy`.
fn is_busy(error: &Error) -> bool {
    matches!(error, Error::Refused(Refusal::Land(why)) if matches!(**why, LandRefusal::Busy))
}

/// Why `error` leaves a land to be sent again, if it does.
fn again(error: &Error) -> Option<&'static str> {
    match error {
        error if is_busy(error) => Some("busy, sent again"),
        Error::Refused(Refusal::ChangedDuringCall) => Some("unknown, sent again"),
        Error::Failed(_) => Some("failed, sent again"),
        Error::Transport(_) => Some("cut on its way, sent again"),
        _ => None,
    }
}

/// Sends each client's lands, the clients at once, each its lands one after the other.
async fn land_all(port: u16, token: &Token, prepared: &Prepared) -> Landing {
    let barrier = Arc::new(tokio::sync::Barrier::new(prepared.stacks.len() + 1));
    let mut tasks = tokio::task::JoinSet::new();
    for stacks in &prepared.stacks {
        let repo = client(port, token);
        let barrier = Arc::clone(&barrier);
        let requests: Vec<LandRequest> = stacks.iter().map(|made| made.request.clone()).collect();
        tasks.spawn(async move {
            // Each client opens its connection, then all land at once.
            let opened = AtomicUsize::new(0);
            on_its_way(&opened, || repo.has_contents(&[]))
                .await
                .unwrap();
            barrier.wait().await;
            let mut landing = Landing::default();
            for request in requests {
                let begun = Instant::now();
                let mut sends = 0;
                loop {
                    sends += 1;
                    match repo.land(request.clone()).await {
                        Ok(landed) => {
                            landing.times.push(begun.elapsed());
                            landing.answered.push(Answered {
                                request,
                                landed,
                                sends,
                            });
                            break;
                        }
                        Err(error) => {
                            let kind = again(&error);
                            *landing
                                .others
                                .entry(kind.map_or_else(|| error.to_string(), str::to_owned))
                                .or_default() += 1;
                            if kind.is_none() || sends == SENDS {
                                if sends == SENDS && is_busy(&error) {
                                    landing.gave_up.insert(request.workspace.to_string());
                                }
                                landing.lost.push((
                                    request.workspace.to_string(),
                                    format!(
                                        "{} at version {}: {error}",
                                        request.workspace, request.expected
                                    ),
                                ));
                                break;
                            }
                        }
                    }
                }
            }
            landing
        });
    }
    barrier.wait().await;
    let begun = Instant::now();
    let mut all = Landing::default();
    while let Some(done) = tasks.join_next().await {
        let done = done.unwrap();
        all.times.extend(done.times);
        all.answered.extend(done.answered);
        for (kind, count) in done.others {
            *all.others.entry(kind).or_default() += count;
        }
        all.lost.extend(done.lost);
        all.gave_up.extend(done.gave_up);
    }
    all.elapsed = begun.elapsed();
    all.times.sort();
    all
}

/// What the store of the stopped server holds: the ref's log, the ref, the first parents
/// from its head down to `base`, and the head's files.
struct Stored {
    log: Vec<(u64, RefLogEntry)>,
    head: ChangesetId,
    version: u64,
    chain: Vec<ChangesetId>,
    files: BTreeMap<RepoPath, ContentId>,
}

/// Reads the store of the repository of the stopped server of `dir`.
async fn read_store(dir: &Path, base: ChangesetId) -> Stored {
    let env = RealEnv::new();
    let store = common::store_of(dir, "mono").await;
    let local = Local::open(env.clone(), &store, LocalOptions::default())
        .await
        .unwrap();
    let prefix = ref_log_prefix(&main_ref());
    let read = local
        .meta()
        .scan(KeyRange::prefix(&prefix), usize::MAX)
        .await
        .unwrap();
    let log = read
        .value
        .into_iter()
        .map(|(key, entry)| {
            let revision = u64::from_be_bytes(key[key.len() - 8..].try_into().unwrap());
            (revision, RefLogEntry::decode(&key, &entry.value).unwrap())
        })
        .collect();
    let (engine, _) = Engine::init(env, local.clone(), local.meta().clone())
        .await
        .unwrap();
    let now = engine.reference(&main_ref()).await.unwrap().unwrap();
    let mut chain = Vec::new();
    let mut at = now.head;
    while at != base {
        chain.push(at);
        let changeset = local.get_object::<Changeset>(at).await.unwrap().unwrap();
        at = changeset.parents[0];
    }
    let mut files = BTreeMap::new();
    let root = engine.root_tree(now.head).await.unwrap();
    walk(&engine, root, "", &mut files).await;
    drop(engine);
    local.close().await.unwrap();
    Stored {
        log,
        head: now.head,
        version: now.version,
        chain,
        files,
    }
}

/// Adds the files of the tree `tree`, at `prefix`, to `files`.
async fn walk<A: RepoApi>(
    repo: &A,
    tree: TreeId,
    prefix: &str,
    files: &mut BTreeMap<RepoPath, ContentId>,
) {
    let mut dirs = vec![(tree, prefix.to_owned())];
    while let Some((tree, prefix)) = dirs.pop() {
        let mut after = None;
        loop {
            let listing = repo.list_tree(tree, after.as_ref(), 1000).await.unwrap();
            for (name, entry) in &listing.entries {
                let path = format!("{prefix}{}", name.as_str());
                match entry {
                    Entry::Dir { tree, .. } => dirs.push((*tree, format!("{path}/"))),
                    Entry::File { content, .. } => {
                        files.insert(RepoPath::new(&path).unwrap(), *content);
                    }
                    Entry::Conflict { .. } => panic!("a conflict at {path}"),
                }
            }
            match (listing.more, listing.entries.last()) {
                (true, Some((name, _))) => after = Some(name.clone()),
                _ => break,
            }
        }
    }
}

/// A land as the ref's log holds it, or as its answer says.
#[derive(Debug, PartialEq, Eq)]
struct Fact {
    revision: u64,
    previous: u64,
    before: ChangesetId,
    after: ChangesetId,
    pairs: Vec<(ChangesetId, ChangesetId)>,
}

/// The rules of landing, checked on what the store holds: every broken one; and the lands
/// never answered as landed that the log shows landed.
fn check(prepared: &Prepared, landing: &Landing, stored: &Stored) -> (Vec<String>, usize) {
    let mut problems = Vec::new();
    let lands = check_log(prepared, stored, &mut problems);
    // Every land answered is in the log as answered.
    for one in &landing.answered {
        let key = (
            one.request.workspace.as_str().to_owned(),
            one.request.expected,
        );
        let answered = Fact {
            revision: one.landed.after.version,
            previous: one.landed.before.version,
            before: one.landed.before.head,
            after: one.landed.after.head,
            pairs: one.landed.landed.clone(),
        };
        if lands.get(&key) != Some(&answered) {
            problems.push(format!(
                "{} at version {} was answered {answered:?}, and the log holds {:?}",
                key.0,
                key.1,
                lands.get(&key)
            ));
        }
    }
    check_tree(prepared, &lands, stored, &mut problems);
    let unanswered = lands.len().saturating_sub(landing.answered.len());
    (problems, unanswered)
}

/// The client and the stack of the workspace named `name`, as [`prepare`] names them.
fn whose(name: &str) -> Option<(usize, usize)> {
    let (client, stack) = name.strip_prefix('w')?.split_once('-')?;
    Some((client.parse().ok()?, stack.parse().ok()?))
}

/// Checks that the ref's log follows on from the ref's making with no gap, that the ref is
/// at its end, and that the first parents from the head walk down exactly what it landed,
/// each once: each land of the log, by its workspace and version.
fn check_log(
    prepared: &Prepared,
    stored: &Stored,
    problems: &mut Vec<String>,
) -> BTreeMap<(String, u64), Fact> {
    let mut lands = BTreeMap::new();
    let mut made = Vec::new();
    let mut last: Option<(u64, ChangesetId)> = None;
    for (revision, entry) in &stored.log {
        match (entry, last) {
            (RefLogEntry::Move(first), None) if first.before.is_none() => {
                if first.after != prepared.base {
                    problems.push(format!("the ref was made at {}", first.after));
                }
                last = Some((*revision, first.after));
            }
            (RefLogEntry::Land(land), Some((version, head))) => {
                if land.previous != version || land.before != head {
                    problems.push(format!(
                        "the entry of revision {revision} follows version {} and head {}, and \
                         the one before left {version} and {head}",
                        land.previous, land.before
                    ));
                }
                for one in &land.lands {
                    let key = (one.workspace.as_str().to_owned(), one.version);
                    let fact = Fact {
                        revision: *revision,
                        previous: land.previous,
                        before: land.before,
                        after: land.after,
                        pairs: one.pairs.clone(),
                    };
                    if lands.insert(key, fact).is_some() {
                        problems.push(format!(
                            "{} at version {} landed twice",
                            one.workspace, one.version
                        ));
                    }
                    made.extend(one.pairs.iter().map(|(_, landed)| *landed));
                }
                last = Some((*revision, land.after));
            }
            (other, _) => problems.push(format!("the entry of revision {revision} is {other:?}")),
        }
    }
    if last != Some((stored.version, stored.head)) {
        problems.push(format!(
            "the ref is at {} of version {}, and its log ends at {last:?}",
            stored.head, stored.version
        ));
    }
    let mut chain = stored.chain.clone();
    chain.reverse();
    if chain != made {
        problems.push(format!(
            "the first parents from the head walk down {} changesets, and the log landed {}",
            chain.len(),
            made.len()
        ));
    }
    let unique: BTreeSet<&ChangesetId> = made.iter().collect();
    if unique.len() != made.len() {
        problems.push("a changeset is on the ref twice".to_owned());
    }
    lands
}

/// Checks that the head's tree is the first head's files, plus the file and the line of each
/// land of the log, `lands`.
fn check_tree(
    prepared: &Prepared,
    lands: &BTreeMap<(String, u64), Fact>,
    stored: &Stored,
    problems: &mut Vec<String>,
) {
    let mut expected: BTreeMap<RepoPath, ContentId> = prepared
        .files
        .iter()
        .map(|(path, bytes)| (path.clone(), ContentId::of(bytes)))
        .collect();
    let mut lines = BTreeMap::new();
    for (workspace, _) in lands.keys() {
        let Some((client, made)) = whose(workspace)
            .and_then(|(client, stack)| Some((client, prepared.stacks.get(client)?.get(stack)?)))
        else {
            problems.push(format!("the log landed {workspace}, which no client made"));
            continue;
        };
        expected.insert(made.file.0.clone(), ContentId::of(&made.file.1));
        if let Some(line) = &made.line {
            lines.insert(client, line.clone());
        }
    }
    let manifest = RepoPath::new(MANIFEST).unwrap();
    expected.insert(
        manifest.clone(),
        ContentId::of(&with_lines(&prepared.files[&manifest], &lines)),
    );
    if stored.files != expected {
        let differ: Vec<&RepoPath> = expected
            .keys()
            .chain(stored.files.keys())
            .filter(|path| expected.get(*path) != stored.files.get(*path))
            .take(5)
            .collect();
        problems.push(format!(
            "the head's tree holds {} files, and the lands make {}: they differ at {differ:?}",
            stored.files.len(),
            expected.len()
        ));
    }
}

/// A run, measured and checked.
struct Measured {
    mix: Mix,
    clients: usize,
    prepared: Duration,
    setup_again: usize,
    landing: Landing,
    batches: BTreeMap<usize, usize>,
    merged: usize,
    /// Lands never answered as landed that the log shows landed; lands still sent back
    /// `busy` at their last send; and lands lost otherwise.
    unanswered: usize,
    gave_up: usize,
    lost: usize,
    problems: Vec<String>,
    /// The lands of the manifest, and those that took more than [`BUDGET_SENDS`] sends or
    /// never landed.
    manifest: usize,
    past_sends: usize,
    /// The lines of the server's log that warn, the first of them, and how many.
    warnings: (Vec<String>, usize),
}

impl Measured {
    fn rate(&self) -> f64 {
        self.landing.answered.len() as f64 / self.landing.elapsed.as_secs_f64()
    }

    /// The lands a second its run must reach.
    fn budget(&self) -> f64 {
        match self.mix {
            Mix::Disjoint => BUDGET,
            Mix::Merging => BUDGET_MERGING,
        }
    }

    /// Whether it lands fewer a second than its budget.
    fn over(&self) -> bool {
        self.rate() < self.budget()
    }

    fn mean_batch(&self) -> f64 {
        let (lands, entries) = self
            .batches
            .iter()
            .fold((0, 0), |(lands, entries), (size, count)| {
                (lands + size * count, entries + count)
            });
        lands as f64 / entries.max(1) as f64
    }

    /// One line, for a person.
    fn line(&self) -> String {
        let times = &self.landing.times;
        let budget = format!(
            " (budget {:.0}: {})",
            self.budget(),
            if self.over() { "OVER" } else { "within" }
        );
        format!(
            "{:?}: {} lands of {} clients at once in {:.1?}, {:.0} lands/s{budget}; each land p50 \
             {:.1} ms, p99 {:.1} ms, max {:.1} ms; {} merged a file; batches of {:.1} lands on \
             average, by size {:?}; answers not landed {:?}; landed unanswered {}; still busy \
             after {SENDS} sends {}; lost {}; problems {}; stacks made in {:.1?}, {} calls of \
             it sent again; lands of the manifest {}, of which past {BUDGET_SENDS} sends {}; \
             open files {}; the server's log warned {} times: {:#?}",
            self.mix,
            self.landing.answered.len(),
            self.clients,
            self.landing.elapsed,
            self.rate(),
            millis(at(times, 0.5)),
            millis(at(times, 0.99)),
            millis(times.last().copied().unwrap_or_default()),
            self.merged,
            self.mean_batch(),
            self.batches,
            self.landing.others,
            self.unanswered,
            self.gave_up,
            self.lost,
            self.problems.len(),
            self.prepared,
            self.setup_again,
            self.manifest,
            self.past_sends,
            open_files(),
            self.warnings.1,
            self.warnings.0,
        )
    }
}

/// A run of `mix`: the server started on a new folder, the stacks made, the lands sent, the
/// server stopped, its store read and checked.
fn measure(mix: Mix) -> Measured {
    let (clients, lands) = (
        sized("URD_LOAD_CLIENTS", CLIENTS),
        sized("URD_LOAD_LANDS", LANDS_EACH),
    );
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        admin: "127.0.0.1:0".parse().unwrap(),
        ..Config::default()
    };
    let (scratch, dir) = run(folder_with(&config, &["mono"]));
    let token = run(tokens::mint(
        &RealEnv::new(),
        &dir,
        "load",
        &Repos::All,
        Op::Admin,
        Duration::from_hours(24),
    ))
    .unwrap();
    let program = start(&dir);
    let prepared = run(prepare(program.port, &token, clients, lands, mix));
    let landing = run(land_all(program.port, &token, &prepared));
    stop(program);
    let stored = run(read_store(&dir, prepared.base));
    let warnings = warnings(&dir);
    drop(scratch);
    let (manifest, past_sends) = past_sends(&prepared, &landing);
    let (mut problems, unanswered) = check(&prepared, &landing, &stored);
    // A land never answered as landed, and not in the log, is lost, unless the server still
    // sent it back at its last send.
    let landed: BTreeSet<String> = stored
        .log
        .iter()
        .filter_map(|(_, entry)| match entry {
            RefLogEntry::Land(land) => Some(land.lands.iter().map(|one| one.workspace.to_string())),
            _ => None,
        })
        .flatten()
        .collect();
    let lost: Vec<String> = landing
        .lost
        .iter()
        .filter(|(workspace, _)| {
            !landed.contains(workspace) && !landing.gave_up.contains(workspace)
        })
        .map(|(_, lost)| format!("lost: {lost}"))
        .collect();
    let lost_count = lost.len();
    problems.extend(lost);
    let gave_up = landing
        .gave_up
        .iter()
        .filter(|workspace| !landed.contains(*workspace))
        .count();
    let mut batches = BTreeMap::new();
    let mut merged = 0;
    for (_, entry) in &stored.log {
        if let RefLogEntry::Land(land) = entry {
            *batches.entry(land.lands.len()).or_default() += 1;
            merged += land
                .lands
                .iter()
                .filter(|one| !one.merged.is_empty())
                .count();
        }
    }
    Measured {
        mix,
        clients,
        prepared: prepared.took,
        setup_again: prepared.again,
        landing,
        batches,
        merged,
        unanswered,
        gave_up,
        lost: lost_count,
        problems,
        manifest,
        past_sends,
        warnings,
    }
}

/// The lands of `prepared` that change the manifest, and of those, how many took more than
/// [`BUDGET_SENDS`] sends to be answered as landed, or never were.
fn past_sends(prepared: &Prepared, landing: &Landing) -> (usize, usize) {
    let sends: BTreeMap<&str, usize> = landing
        .answered
        .iter()
        .map(|one| (one.request.workspace.as_str(), one.sends))
        .collect();
    let manifest: Vec<&str> = prepared
        .stacks
        .iter()
        .flatten()
        .filter(|made| made.line.is_some())
        .map(|made| made.request.workspace.as_str())
        .collect();
    let past = manifest
        .iter()
        .filter(|workspace| {
            sends
                .get(*workspace)
                .is_none_or(|&sends| sends > BUDGET_SENDS)
        })
        .count();
    (manifest.len(), past)
}

/// The runs as a table of the job's summary.
fn summary(runs: &[Measured]) -> String {
    let mut text = String::from(
        "## Lands of many clients at once onto one ref of urdd\n\n\
         | run | clients | lands | lands/s | p50 | p99 | max | merged | mean batch | answers not \
         landed | landed unanswered | still busy at the last send | lost | rules broken | \
         manifest lands past 3 sends | setup sent again |\n\
         |---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n",
    );
    for run in runs {
        let times = &run.landing.times;
        writeln!(
            text,
            "| {:?} | {} | {} | {:.0} | {:.1} ms | {:.1} ms | {:.1} ms | {} | {:.1} | {} | {} | {} \
             | {} | {} | {} of {} | {} |",
            run.mix,
            run.clients,
            run.landing.answered.len(),
            run.rate(),
            millis(at(times, 0.5)),
            millis(at(times, 0.99)),
            millis(times.last().copied().unwrap_or_default()),
            run.merged,
            run.mean_batch(),
            run.landing.others.values().sum::<usize>(),
            run.unanswered,
            run.gave_up,
            run.lost,
            run.problems.len() - run.lost,
            run.past_sends,
            run.manifest,
            run.setup_again,
        )
        .unwrap();
    }
    text.push('\n');
    writeln!(text, "- open files: {}", open_files()).unwrap();
    for run in runs {
        writeln!(
            text,
            "- {:?}: batches by size {:?}; answers not landed {:?}; the server's log warned {} \
             times: {:?}",
            run.mix, run.batches, run.landing.others, run.warnings.1, run.warnings.0
        )
        .unwrap();
    }
    text
}

#[test]
#[ignore = "a load of a thousand clients, run on GitHub Actions in release"]
#[allow(
    clippy::disallowed_types,
    reason = "the job's summary, a file of the runner outside any environment of the server"
)]
fn a_thousand_clients_land_at_once_onto_one_ref_and_every_land_keeps_the_rules() {
    let times = sized("URD_LOAD_RUNS", RUNS).max(1);
    let runs: Vec<Measured> = [Mix::Disjoint, Mix::Merging]
        .into_iter()
        .flat_map(|mix| (0..times).map(move |_| mix))
        .map(|mix| {
            let run = measure(mix);
            println!("{}", run.line());
            run
        })
        .collect();
    let medians = medians(&runs);
    for median in &medians {
        println!("{}", median.line());
    }
    if let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .unwrap();
        file.write_all(summary(&runs).as_bytes()).unwrap();
        let lines: Vec<String> = medians.iter().map(|median| median.line()).collect();
        file.write_all(format!("- {}\n", lines.join("\n- ")).as_bytes())
            .unwrap();
    }
    let problems: Vec<&String> = runs.iter().flat_map(|run| &run.problems).collect();
    assert!(
        problems.is_empty(),
        "the rules of landing broken: {problems:#?}"
    );
    // The budgets hold for the full size, which the job runs.
    let full = sized("URD_LOAD_CLIENTS", CLIENTS) == CLIENTS
        && sized("URD_LOAD_LANDS", LANDS_EACH) == LANDS_EACH;
    let over: Vec<String> = medians
        .iter()
        .filter(|median| median.over())
        .map(Median::line)
        .collect();
    assert!(!full || over.is_empty(), "over budget: {over:#?}");
}

/// The median of the rates of the runs of one mix, against its budget.
struct Median {
    mix: Mix,
    rates: Vec<f64>,
    budget: f64,
}

impl Median {
    fn rate(&self) -> f64 {
        self.rates[self.rates.len() / 2]
    }

    fn over(&self) -> bool {
        self.rate() < self.budget
    }

    fn line(&self) -> String {
        format!(
            "{:?}: median of {} runs {:.0} lands/s (budget {:.0}: {}), the runs {:.0?}",
            self.mix,
            self.rates.len(),
            self.rate(),
            self.budget,
            if self.over() { "OVER" } else { "within" },
            self.rates
        )
    }
}

/// The median of each mix of `runs`, in the order the mixes first come.
fn medians(runs: &[Measured]) -> Vec<Median> {
    let mut medians: Vec<Median> = Vec::new();
    for run in runs {
        match medians.iter_mut().find(|median| median.mix == run.mix) {
            Some(median) => median.rates.push(run.rate()),
            None => medians.push(Median {
                mix: run.mix,
                rates: vec![run.rate()],
                budget: run.budget(),
            }),
        }
    }
    for median in &mut medians {
        median.rates.sort_by(f64::total_cmp);
    }
    medians
}
