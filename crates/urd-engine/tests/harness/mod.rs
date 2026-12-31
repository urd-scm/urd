//! The trial: a host runs the engine over a repository of `urd-local`, under clients that
//! create changesets on a few workspaces at once, some of them shared, and read them back,
//! while a seeded nemesis cuts its power (in both crash modes), restarts it, and makes its
//! disk fail.
//!
//! Each client builds its changesets from what it read of a workspace, and the trial keeps,
//! outside the simulated disk, the files each changeset was made with, and what each
//! creation was answered. After every opening of the repository, and once more at the end on
//! a healed disk, it checks:
//!
//! - every value of the state decodes, and every log is a chain that ends at its
//!   workspace's head, its last entry written by the transaction that moved the head;
//! - every answered creation is in the log of its workspace, at the version it was answered
//!   with: so the last one answered, or a later one, is the head;
//! - every head, every changeset a log names, and each of their ancestors, is known (its
//!   object stored, its tree and its graph record derived) and indexed; and its tree, read
//!   whole, holds the files it was made with;
//! - every index entry names a known changeset; and at the end, every changeset of a batch
//!   that was answered, or that lost a race, is known and indexed;
//! - a creation whose answer was lost is whole (in the log, its changesets known) or absent
//!   (in no log);
//! - every info of a content names a stored content, of the size and git blob id its bytes
//!   give, and every alias of a git blob id names a content whose info holds that id;
//! - the history of each head, read in pages chained through their rests, is the history
//!   the trial built, in the order of a range; and the files that differ between each head
//!   and its first parent are those that differ between the files they were made with;
//! - every log of a ref is a chain from where it was made to its head, its last entry of the
//!   ref's version, and a ref that moves only forward moved only to descendants; every
//!   answered making or move of a ref is in its log, at the version answered; no name of a
//!   ref or a tag is the directory of another;
//! - every head of a ref, tag and entry of a map names a known changeset, with its index
//!   entry; every tag and entry is the one first sent for its name or id (none ever
//!   changes), and every one answered is there.
//!
//! Besides creations, clients race moves of three refs from the versions they read (two of
//! them only forward, with names that start each other), make tags and make some again, and
//! make batches known without a head and map them from a declared source; some of these
//! broken on purpose (a move backward, a tag made again otherwise, an entry given another
//! changeset or one no one made, the source declared with another configuration), each to
//! be refused as it should.
//!
//! And while the clients run, every answer and every read is checked against what the trial
//! keeps: a workspace never goes back to before an answered creation, a listing or an entry
//! of a head holds the files it was made with, a refusal names the changeset and the path
//! that the client broke on purpose, the infos of contents and the contents of git blob ids
//! are those of the contents put.
//!
//! `URD_ENGINE_DIR_SYNC` says what a sync of a directory makes durable on the simulated
//! disk: `journal` (the default) or `own` (see [`DirSync`]).
//!
//! **The setup that defers durability** ([`Setup::Deferred`]) opens the repository to defer
//! it, and runs beside the clients a task that makes a barrier at moments the seed chooses.
//! What the clients were answered counts only once a barrier, or a close, made it durable:
//! the answers since the last one may be lost to a crash, a creation among them as one whose
//! answer was lost. So after any crash the head of each workspace is the last barrier's, or
//! one the barrier in flight made durable, and every rule above holds of it: its log, and its
//! closure, whole.

#![allow(dead_code, reason = "each test crate uses a part of the harness")]
#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

mod refs;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::task::JoinSet;
use urd_derive::ContentInfo;
use urd_engine::{
    Bug, ChangesetRefusal, Engine, Error, Failure, HistoryRange, Initialised, MAX_PAGE, Refusal,
    RepoApi, Workspace, WorkspaceName,
};
use urd_env::sim::{CrashMode, DirSync, DiskFaults, Sim, SimBuilder, SimEnv, SimRng, Trace};
use urd_local::{CallError, Local, OpenError, Options};
use urd_meta::{MetaBackend, MetaError};
use urd_store::StoreError;
use urd_types::Hash;
use urd_types::changeset::{Changeset, FileChange, FileKind, Person, Timestamp};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::RepoPath;
use urd_types::tree::Entry;

use crate::common::files::{File, Files, apply, children, differ};
use crate::common::history::History;
use crate::common::rules::{
    Problem, State, check_contents, check_known, check_logs, check_named_permanent, check_refs,
    content_records_in, read_state,
};

/// The host that runs the repository.
pub(crate) const HOST: &str = "repo";
/// The simulated time the nemesis acts, before the final check.
pub(crate) const DURATION: Duration = Duration::from_secs(4);
/// The clients: tasks of the host, each one call at a time.
const CLIENTS: usize = 4;
/// The workspaces: clients share them.
const WORKSPACES: &[&str] = &["default", "w1", "w2"];
/// The paths the clients write: none is below another, so that every change applies.
const PATHS: &[&str] = &["a/x", "a/y", "b/z", "b/c/w", "b/c/v", "top", "d/e/f/g"];
/// Small segments, so that the store of objects starts new ones often.
const SEGMENT_SIZE: u64 = 16 << 10;

fn dir() -> PathBuf {
    PathBuf::from("/repo")
}

/// How the repository is run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Setup {
    /// Every call answered once durable, as a repository's default.
    #[default]
    Durable,
    /// The repository defers durability to barriers, made at moments the seed chooses.
    Deferred,
}

/// The longest the task of the deferred setup waits before its next barrier.
const BARRIER_EVERY: Duration = Duration::from_millis(60);

fn path(text: &str) -> RepoPath {
    RepoPath::new(text).unwrap()
}

/// Contents number `n`: a few bytes, up to a few hundred.
fn content(n: u64) -> Vec<u8> {
    let mut bytes = format!("contents {n}\n").into_bytes();
    bytes.resize(
        bytes.len() + usize::try_from(n.wrapping_mul(7919) % 300).unwrap_or(0),
        b'.',
    );
    bytes
}

/// A changeset that no one made.
fn stranger() -> ChangesetId {
    ChangesetId::from_hash(Hash::from_bytes([0xee; 32]))
}

/// What a trial found.
#[derive(Debug)]
pub(crate) struct TrialOutcome {
    /// The broken rules, in order: none if the engine kept them all.
    pub(crate) violations: Vec<String>,
    pub(crate) trace: Trace,
    pub(crate) simulated: Duration,
    pub(crate) stats: Stats,
}

/// What happened in a trial, to tell that it did something.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stats {
    /// Creations answered, and the changesets they held.
    pub(crate) created: usize,
    pub(crate) changesets: usize,
    pub(crate) lost_races: usize,
    pub(crate) refused: usize,
    pub(crate) reads: usize,
    /// Reads of the infos of contents and of the contents of git blob ids.
    pub(crate) infos: usize,
    pub(crate) failed_calls: usize,
    /// Creations whose answer was lost: found whole after an opening, or absent.
    pub(crate) lost_whole: usize,
    pub(crate) lost_absent: usize,
    pub(crate) checks: usize,
    /// Heads whose history and changed files were read after an opening, and the pages
    /// of history read.
    pub(crate) questions: usize,
    pub(crate) pages: usize,
    pub(crate) failed_opens: usize,
    pub(crate) power_cuts: usize,
    pub(crate) restarts: usize,
    pub(crate) disk_faults: usize,
    /// In the deferred setup, the barriers that answered.
    pub(crate) barriers: usize,
    /// Refs made or moved, moves refused as not forward, and races of refs lost.
    pub(crate) ref_moves: usize,
    pub(crate) ref_refusals: usize,
    pub(crate) ref_races: usize,
    /// Tags made, those of them annotated with no tagger, and makings refused as another
    /// value is there.
    pub(crate) tags: usize,
    pub(crate) untagged: usize,
    pub(crate) tag_refusals: usize,
    /// Changesets put without a head, entries of the map written, and writes of the map or
    /// declarations refused.
    pub(crate) puts: usize,
    pub(crate) entries: usize,
    pub(crate) entry_refusals: usize,
}

impl std::ops::AddAssign<&Stats> for Stats {
    fn add_assign(&mut self, other: &Stats) {
        self.ref_moves += other.ref_moves;
        self.ref_refusals += other.ref_refusals;
        self.ref_races += other.ref_races;
        self.tags += other.tags;
        self.untagged += other.untagged;
        self.tag_refusals += other.tag_refusals;
        self.puts += other.puts;
        self.entries += other.entries;
        self.entry_refusals += other.entry_refusals;
        self.barriers += other.barriers;
        self.created += other.created;
        self.changesets += other.changesets;
        self.lost_races += other.lost_races;
        self.refused += other.refused;
        self.reads += other.reads;
        self.infos += other.infos;
        self.failed_calls += other.failed_calls;
        self.lost_whole += other.lost_whole;
        self.lost_absent += other.lost_absent;
        self.checks += other.checks;
        self.questions += other.questions;
        self.pages += other.pages;
        self.failed_opens += other.failed_opens;
        self.power_cuts += other.power_cuts;
        self.restarts += other.restarts;
        self.disk_faults += other.disk_faults;
    }
}

/// Where the trial is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    /// The nemesis acts, and the clients run.
    #[default]
    Chaos,
    /// The last boot opens the repository and checks it, and nothing else.
    Finishing,
    /// The last boot checked it.
    Checked,
}

/// A creation whose answer was lost.
#[derive(Clone, Debug)]
struct Lost {
    workspace: String,
    expected: u64,
    last: ChangesetId,
}

/// Everything the trial keeps outside the simulated disk.
#[derive(Default)]
struct Record {
    phase: Phase,
    /// Whether the engine's state was made: from then on, it exists.
    made: bool,
    next_content: u64,
    /// The number of the next changeset built: its time, so that no two are alike.
    next_changeset: u64,
    /// The files each changeset was made with, and the changeset: every one a client
    /// built.
    files: BTreeMap<ChangesetId, Files>,
    changesets: BTreeMap<ChangesetId, Changeset>,
    /// The history of every changeset a client built on known parents.
    history: History,
    /// The changesets known for sure: in a batch answered, or that lost a race.
    known: Vec<ChangesetId>,
    /// The answered creations: the workspace, the version answered, the head.
    answered: Vec<(String, u64, ChangesetId)>,
    /// The last answered creation of each workspace: its version and head.
    last: BTreeMap<String, (u64, ChangesetId)>,
    lost: Vec<Lost>,
    /// The changesets whose rules passed: what is known stays known.
    verified: BTreeSet<ChangesetId>,
    /// The contents whose put was answered: stored, with their records.
    put: BTreeSet<ContentId>,
    /// The contents whose infos passed the rules: a content and its info never change.
    verified_contents: BTreeSet<ContentId>,
    violations: Vec<String>,
    stats: Stats,
    setup: Setup,
    /// In the deferred setup, what of the answers a barrier or a close made durable; the
    /// answers after it are held back.
    durable: Held,
    /// The answered makings and moves of refs: the ref, the version answered, the head.
    ref_answered: Vec<(String, u64, ChangesetId)>,
    /// The last answered making or move of each ref: its version and head.
    ref_last: BTreeMap<String, (u64, ChangesetId)>,
    /// The value first sent for each tag, and the tags whose making was answered.
    tags_sent: BTreeMap<String, urd_engine::Tag>,
    tags_answered: BTreeSet<String>,
    next_tag: u64,
    /// The changeset first sent for each id of the map, and the ids whose entry was
    /// answered.
    entries_sent: BTreeMap<Vec<u8>, ChangesetId>,
    entries_answered: BTreeSet<Vec<u8>>,
    next_id: u64,
}

/// How far the answers of a session went, at a moment: what a barrier called then makes
/// durable once it answers.
#[derive(Clone, Debug, Default)]
struct Held {
    answered: usize,
    known: usize,
    put: BTreeSet<ContentId>,
    last: BTreeMap<String, (u64, ChangesetId)>,
    ref_answered: usize,
    ref_last: BTreeMap<String, (u64, ChangesetId)>,
    tags_answered: BTreeSet<String>,
    entries_answered: BTreeSet<Vec<u8>>,
}

type Shared = Arc<Mutex<Record>>;

fn lock(record: &Shared) -> MutexGuard<'_, Record> {
    record.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lock_rng(rng: &Mutex<SimRng>) -> MutexGuard<'_, SimRng> {
    rng.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Record {
    fn violation(&mut self, what: String) {
        self.violations.push(what);
    }

    /// How far the answers went now.
    fn held(&self) -> Held {
        Held {
            answered: self.answered.len(),
            known: self.known.len(),
            put: self.put.clone(),
            last: self.last.clone(),
            ref_answered: self.ref_answered.len(),
            ref_last: self.ref_last.clone(),
            tags_answered: self.tags_answered.clone(),
            entries_answered: self.entries_answered.clone(),
        }
    }

    /// Notes that a barrier, or a close, called when the answers went as far as `held`,
    /// answered: they are durable.
    fn made_durable(&mut self, held: Held) {
        if held.answered >= self.durable.answered {
            self.durable = held;
        }
    }

    /// In the deferred setup, before an opening: the answers that no barrier made durable
    /// may be lost. A creation among them is one whose answer was lost: whole, or absent.
    fn rewind(&mut self) {
        if self.setup != Setup::Deferred {
            return;
        }
        let durable = self.durable.clone();
        for (workspace, version, last) in self.answered.split_off(durable.answered) {
            self.lost.push(Lost {
                workspace,
                expected: version.saturating_sub(1),
                last,
            });
        }
        self.known.truncate(durable.known);
        self.put = durable.put;
        self.last = durable.last;
        // A making or a move of a ref, a tag or an entry held back may be lost: none is
        // made again with another value, as names and ids are new each time.
        self.ref_answered.truncate(durable.ref_answered);
        self.ref_last = durable.ref_last;
        self.tags_answered = durable.tags_answered;
        self.entries_answered = durable.entries_answered;
    }

    /// Notes an answered creation on `workspace`.
    fn answer(&mut self, workspace: &str, version: u64, head: ChangesetId) {
        self.answered.push((workspace.to_owned(), version, head));
        let last = self
            .last
            .entry(workspace.to_owned())
            .or_insert((version, head));
        if version >= last.0 {
            *last = (version, head);
        }
    }

    /// The last answered creation on `name`, before a read: the read can't show the
    /// workspace before it.
    fn floor(&self, name: &str) -> Option<(u64, ChangesetId)> {
        self.last.get(name).copied()
    }

    /// Checks that `found`, a workspace read, is not before `floor`, its last answered
    /// creation when the read was sent.
    fn check_read(
        &mut self,
        name: &str,
        floor: Option<(u64, ChangesetId)>,
        found: Option<Workspace>,
        how: &str,
    ) {
        let Some((version, head)) = floor else {
            return;
        };
        match found {
            Some(w) if w.version > version => {}
            Some(w) if w.version == version && w.head == Some(head) => {}
            found => self.violation(format!(
                "{how}: workspace {name} is {found:?}, before its answered creation at version \
                 {version}, {head}"
            )),
        }
    }
}

/// Whether a store's failure comes from the disk, or from the repository closed after the
/// disk failed: what the nemesis causes.
fn meta_by_the_disk(error: &MetaError) -> bool {
    matches!(
        error,
        MetaError::Io(_) | MetaError::Poisoned | MetaError::Closed
    )
}

fn objects_by_the_disk(error: &StoreError) -> bool {
    let StoreError::Failed(cause) = error else {
        return false;
    };
    match cause.downcast_ref::<CallError>() {
        Some(CallError::Objects(error)) => matches!(
            error,
            urd_segstore::StoreError::Io(_) | urd_segstore::StoreError::Poisoned(_)
        ),
        Some(CallError::Meta(error)) => meta_by_the_disk(error),
        Some(CallError::Closed) => true,
        _ => false,
    }
}

fn by_the_disk(error: &Error) -> bool {
    match error {
        Error::Failed(Failure::Objects(error)) => objects_by_the_disk(error),
        Error::Failed(Failure::Meta(error)) => meta_by_the_disk(error),
        _ => false,
    }
}

fn problem_by_the_disk(problem: &Problem) -> bool {
    match problem {
        Problem::Broken(_) => false,
        Problem::Objects(error) => objects_by_the_disk(error),
        Problem::Meta(error) => meta_by_the_disk(error),
    }
}

/// Whether an opening failed because the disk did.
fn open_by_the_disk(error: &OpenError) -> bool {
    match error {
        OpenError::Io { .. } => true,
        OpenError::Objects { error, .. } => matches!(
            error,
            urd_segstore::StoreError::Io(_) | urd_segstore::StoreError::Poisoned(_)
        ),
        OpenError::Meta { error, .. } => meta_by_the_disk(error),
        _ => false,
    }
}

/// What a sync of a directory makes durable on the simulated disk, as `URD_ENGINE_DIR_SYNC`
/// says: `journal` (the default) or `own` (see [`DirSync`]).
pub(crate) fn dir_sync() -> DirSync {
    let mode = std::env::var("URD_ENGINE_DIR_SYNC").unwrap_or_default();
    assert!(
        matches!(mode.as_str(), "" | "journal" | "own"),
        "URD_ENGINE_DIR_SYNC={mode}: `journal` (the default) or `own`"
    );
    if mode == "own" {
        DirSync::Own
    } else {
        DirSync::Journal
    }
}

/// Runs the trial of `seed`.
pub(crate) fn trial(seed: u64) -> TrialOutcome {
    trial_of(seed, None)
}

/// Runs the trial of `seed`, with the deliberate bug `bug` of the engine if any.
pub(crate) fn trial_of(seed: u64, bug: Option<Bug>) -> TrialOutcome {
    trial_in(Setup::Durable, seed, bug)
}

/// Runs the trial of `seed` in `setup`, with the deliberate bug `bug` of the engine if any.
pub(crate) fn trial_in(setup: Setup, seed: u64, bug: Option<Bug>) -> TrialOutcome {
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_hours(1))
        .tick(Duration::from_millis(1))
        .dir_sync(dir_sync())
        .build();
    let record = Shared::default();
    lock(&record).setup = setup;
    let rng = Arc::new(Mutex::new(sim.rng("clients")));
    let barriers = Arc::new(Mutex::new(sim.rng("barriers")));
    let (host_record, host_rng) = (record.clone(), rng.clone());
    sim.host(HOST, move |env| {
        let rngs = (host_rng.clone(), barriers.clone());
        run_host(env, bug, host_record.clone(), rngs)
    })
    .unwrap();
    let mut stats = Stats::default();
    nemesis(&mut sim, &mut stats);
    finish(&mut sim, &record);
    let simulated = sim.elapsed();
    let trace = sim.trace();
    let mut record = lock(&record);
    stats += &record.stats;
    TrialOutcome {
        violations: std::mem::take(&mut record.violations),
        trace,
        simulated,
        stats,
    }
}

/// The disk when nothing is wrong: an operation takes 10 to 100 µs and a sync 1 to 4 ms, a
/// step of the simulation (1 ms) or more, so that power cuts land during syncs.
fn healthy() -> DiskFaults {
    DiskFaults {
        min_latency: Duration::from_micros(10),
        max_latency: Duration::from_micros(100),
        min_sync_latency: Duration::from_millis(1),
        max_sync_latency: Duration::from_millis(4),
        ..DiskFaults::default()
    }
}

/// Cuts the power, restarts, and makes the disk fail, at moments of the seed, for
/// [`DURATION`].
fn nemesis(sim: &mut Sim<'_>, stats: &mut Stats) {
    let mut rng = sim.rng("nemesis");
    let mut faults = healthy();
    sim.set_disk_faults(HOST, faults.clone()).unwrap();
    while sim.elapsed() < DURATION {
        let pause = rng.duration(Duration::from_millis(5), Duration::from_millis(150));
        sim.run_for(pause).unwrap();
        match rng.below(20) {
            0..=5 => {
                faults.crash_mode = if rng.chance(0.5) {
                    CrashMode::Prefix
                } else {
                    CrashMode::AnySubset
                };
                sim.set_disk_faults(HOST, faults.clone()).unwrap();
                sim.crash(HOST).unwrap();
                sim.restart(HOST).unwrap();
                stats.power_cuts += 1;
            }
            6 => {
                sim.restart(HOST).unwrap();
                stats.restarts += 1;
            }
            7 | 8 => {
                let p = [0.005, 0.02, 0.1][rng.index(3)];
                match rng.below(3) {
                    0 => faults.read_error = p,
                    1 => faults.write_error = p,
                    _ => faults.sync_error = p,
                }
                sim.set_disk_faults(HOST, faults.clone()).unwrap();
                stats.disk_faults += 1;
            }
            9..=13 => {
                faults = DiskFaults {
                    crash_mode: faults.crash_mode,
                    ..healthy()
                };
                sim.set_disk_faults(HOST, faults.clone()).unwrap();
            }
            _ => {}
        }
    }
}

/// Heals the disk, cuts the power one last time so that nothing more is answered, and
/// waits for the repository to open again and be checked whole.
fn finish(sim: &mut Sim<'_>, record: &Shared) {
    lock(record).phase = Phase::Finishing;
    sim.set_disk_faults(HOST, healthy()).unwrap();
    sim.crash(HOST).unwrap();
    sim.restart(HOST).unwrap();
    let deadline = sim.elapsed() + Duration::from_secs(30);
    while lock(record).phase != Phase::Checked {
        if sim.elapsed() > deadline || !sim.is_running(HOST).unwrap() {
            let what = "the repository was never checked on a healed disk".to_owned();
            lock(record).violation(what);
            return;
        }
        sim.step().unwrap();
    }
}

/// The software of the host, at each boot: opens the repository (makes it the first
/// time), and the engine over it; checks it; runs the clients until one fails; closes it;
/// and again.
async fn run_host(
    env: SimEnv,
    bug: Option<Bug>,
    record: Shared,
    rngs: (Arc<Mutex<SimRng>>, Arc<Mutex<SimRng>>),
) -> std::io::Result<()> {
    loop {
        // What the last session held back may be lost.
        lock(&record).rewind();
        let Some(local) = open_or_make(&env, &record).await else {
            tokio::time::sleep(Duration::from_millis(5)).await;
            continue;
        };
        let meta = local.meta().clone();
        boot(&env, &local, meta, bug, &record, &rngs).await;
        // A close is a barrier first.
        let held = lock(&record).held();
        if local.close().await.is_ok() {
            lock(&record).made_durable(held);
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Makes a barrier of `local` at moments of `rng`, until one fails; each that answers makes
/// durable the answers given before it was called.
async fn make_barriers(local: Local<SimEnv>, record: Shared, rng: Arc<Mutex<SimRng>>) {
    loop {
        let pause = lock_rng(&rng).duration(Duration::from_millis(1), BARRIER_EVERY);
        tokio::time::sleep(pause).await;
        let held = lock(&record).held();
        if local.barrier().await.is_err() {
            return;
        }
        let mut record = lock(&record);
        record.made_durable(held);
        record.stats.barriers += 1;
    }
}

/// One boot with the repository open: the engine, its check, its clients, and in the
/// deferred setup the task that makes barriers.
async fn boot<M: MetaBackend>(
    env: &SimEnv,
    local: &Local<SimEnv>,
    meta: M,
    bug: Option<Bug>,
    record: &Shared,
    (rng, barrier_rng): &(Arc<Mutex<SimRng>>, Arc<Mutex<SimRng>>),
) {
    let made = Engine::init(env.clone(), local.clone(), meta.clone()).await;
    let mut engine = match made {
        Ok((engine, made)) => {
            // In a repository that defers, the state made is held back: made once a
            // barrier makes it durable, as a making that answers leaves it.
            let deferred = lock(record).setup == Setup::Deferred;
            if made == Initialised::Made && deferred && local.barrier().await.is_err() {
                lock(record).stats.failed_opens += 1;
                return;
            }
            let mut record = lock(record);
            if made == Initialised::Made && record.made {
                record.violation("the engine's state was made a second time".into());
            }
            record.made = true;
            engine
        }
        Err(urd_engine::OpenError::Failed(error)) if meta_by_the_disk(&error) => {
            lock(record).stats.failed_opens += 1;
            return;
        }
        Err(error) => {
            lock(record).violation(format!("the engine did not open: {error}"));
            return;
        }
    };
    if let Some(bug) = bug {
        engine = engine.with_bug(bug);
    }
    if !check(&engine, local, &meta, record).await || lock(record).phase != Phase::Chaos {
        return;
    }
    let mut clients = JoinSet::new();
    for _ in 0..CLIENTS {
        clients.spawn(run_client(engine.clone(), record.clone(), rng.clone()));
    }
    if lock(record).setup == Setup::Deferred {
        let barriers = make_barriers(local.clone(), record.clone(), barrier_rng.clone());
        clients.spawn(barriers);
    }
    // A client returns once a call failed, and the task of barriers once a barrier did.
    let _ = clients.join_next().await;
    clients.shutdown().await;
}

/// Opens the repository of `urd-local`, or makes it if there is none: `None` if the disk
/// failed.
async fn open_or_make(env: &SimEnv, record: &Shared) -> Option<Local<SimEnv>> {
    let deferred = lock(record).setup == Setup::Deferred;
    let options = Options::default()
        .with_segment_size(SEGMENT_SIZE)
        .with_defer(deferred);
    let opened = match Local::open(env.clone(), &dir(), options.clone()).await {
        Err(OpenError::NotARepository { .. }) if !lock(record).made => {
            Local::init(env.clone(), &dir(), options).await
        }
        opened => opened,
    };
    match opened {
        Ok(local) => Some(local),
        Err(error) => {
            let mut record = lock(record);
            record.stats.failed_opens += 1;
            if !open_by_the_disk(&error) {
                record.violation(format!("an opening failed other than by the disk: {error}"));
            }
            None
        }
    }
}

/// Checks the rules of the state, what the trial keeps, and the answers of `engine` to
/// questions on each head: see the module. Returns `false` if the disk failed.
async fn check<M: MetaBackend>(
    engine: &Engine<SimEnv, Local<SimEnv>, M>,
    local: &Local<SimEnv>,
    meta: &M,
    record: &Shared,
) -> bool {
    let state = match read_state(meta).await {
        Ok(state) => state,
        Err(problem) if problem_by_the_disk(&problem) => return false,
        Err(problem) => {
            lock(record).violation(format!("after opening: {problem}"));
            return false;
        }
    };
    if let Err(why) = check_named_permanent(&state) {
        lock(record).violation(format!("after opening: {why}"));
        return false;
    }
    let mut named = match check_logs(&state) {
        Ok(named) => named,
        Err(why) => {
            lock(record).violation(format!("after opening: {why}"));
            return false;
        }
    };
    match check_refs(local, &state).await {
        Ok(more) => named.extend(more),
        Err(problem) if problem_by_the_disk(&problem) => return false,
        Err(problem) => {
            lock(record).violation(format!("after opening: {problem}"));
            return false;
        }
    }
    let (files, known, mut verified, mut verified_contents, last) = {
        let mut record = lock(record);
        check_answers(&mut record, &state);
        refs::check_named(&mut record, &state);
        let last = record.phase == Phase::Finishing;
        // The last check reads everything again.
        let (verified, verified_contents) = if last {
            (BTreeSet::new(), BTreeSet::new())
        } else {
            (record.verified.clone(), record.verified_contents.clone())
        };
        (
            record.files.clone(),
            record.known.clone(),
            verified,
            verified_contents,
            last,
        )
    };
    let reached = named
        .into_iter()
        .chain(if last { known } else { Vec::new() });
    match check_known(local, &state, reached, &files, &mut verified).await {
        Ok(()) => {}
        Err(problem) if problem_by_the_disk(&problem) => return false,
        Err(problem) => {
            lock(record).violation(format!("after opening: {problem}"));
            return false;
        }
    }
    let contents = match content_records_in(meta).await {
        Ok(records) => check_contents(local, &records, &mut verified_contents).await,
        Err(problem) => Err(problem),
    };
    match contents {
        Ok(()) => {}
        Err(problem) if problem_by_the_disk(&problem) => return false,
        Err(problem) => {
            lock(record).violation(format!("after opening, the records of contents: {problem}"));
            return false;
        }
    }
    if !check_questions(engine, &state, record).await {
        return false;
    }
    let mut record = lock(record);
    record.verified = verified;
    record.verified_contents = verified_contents;
    record.stats.checks += 1;
    if record.phase == Phase::Finishing {
        record.phase = Phase::Checked;
    }
    true
}

/// Asks `engine` the history of each head of `state`, in pages chained through their rests,
/// of a size the number of checks chooses, and the files that differ between the head and
/// its first parent; checks them against what the trial built. Returns `false` if the disk
/// failed or a rule broke.
async fn check_questions<M: MetaBackend>(
    engine: &Engine<SimEnv, Local<SimEnv>, M>,
    state: &State,
    record: &Shared,
) -> bool {
    let size = [1, 3, 10, MAX_PAGE][lock(record).stats.checks % 4];
    for (name, &(head, _)) in &state.workspaces {
        let Some(head) = head else {
            continue;
        };
        let (expected, first, files) = {
            let mut kept = lock(record);
            if !kept.history.contains(head) {
                kept.violation(format!("the head of {name} is {head}, which no one made"));
                return false;
            }
            let first = kept.history.parents(head).first().copied();
            let before = first.map_or_else(Files::default, |p| kept.files[&p].clone());
            let files = differ(&before, &kept.files[&head]);
            (kept.history.range(&[head], &[]), first, files)
        };
        let mut range = HistoryRange {
            include: vec![head],
            exclude: Vec::new(),
        };
        let mut found = Vec::new();
        let mut pages = 0;
        loop {
            let page = match engine.history(&range.include, &range.exclude, size).await {
                Ok(page) => page,
                Err(error) => return question_failed(record, "a page of history", &error),
            };
            pages += 1;
            found.extend(page.changesets.iter().map(|(id, _)| *id));
            // The history of a head is never empty, each page with a rest is full, and the
            // history is finite: this ends.
            if found.len() > expected.len()
                || page.changesets.is_empty()
                || (page.rest.is_some() && page.changesets.len() != size)
            {
                lock(record).violation(format!(
                    "the history of {head}, head of {name}, in pages of {size}: a page of \
                     {}, with a rest: {}, after {} of its {} changesets",
                    page.changesets.len(),
                    page.rest.is_some(),
                    found.len() - page.changesets.len(),
                    expected.len()
                ));
                return false;
            }
            match page.rest {
                Some(rest) => range = rest,
                None => break,
            }
        }
        if found != expected {
            lock(record).violation(format!(
                "the history of {head}, head of {name}, in pages of {size}: {found:?}, not \
                 {expected:?}"
            ));
            return false;
        }
        let page = match engine
            .changed_files(first, Some(head), None, MAX_PAGE)
            .await
        {
            Ok(page) => page,
            Err(error) => return question_failed(record, "a comparison of trees", &error),
        };
        if page.files != files || page.more {
            lock(record).violation(format!(
                "the files that differ from {first:?} to {head}: {page:?}, not {files:?}"
            ));
            return false;
        }
        let mut record = lock(record);
        record.stats.questions += 1;
        record.stats.pages += pages;
    }
    check_tag_changesets(engine, state, record, size).await
}

/// Checks that the tags as names and changesets, read in pages of `size`, are those of the
/// state read whole.
async fn check_tag_changesets<M: MetaBackend>(
    engine: &Engine<SimEnv, Local<SimEnv>, M>,
    state: &State,
    record: &Shared,
    size: usize,
) -> bool {
    let expected: Vec<(String, ChangesetId)> = state
        .tags
        .iter()
        .map(|(name, tag)| (name.clone(), tag.changeset))
        .collect();
    let mut found = Vec::new();
    let mut after: Option<urd_engine::RefName> = None;
    loop {
        let page = match engine.tag_changesets(after.as_ref(), size).await {
            Ok(page) => page,
            Err(error) => return question_failed(record, "a page of tags", &error),
        };
        found.extend(
            page.tags
                .iter()
                .map(|(name, changeset)| (name.to_string(), *changeset)),
        );
        match page.tags.last() {
            Some((last, _)) if page.more && found.len() <= expected.len() => {
                after = Some(last.clone());
            }
            _ => break,
        }
    }
    if found != expected {
        lock(record).violation(format!(
            "the tags as changesets, in pages of {size}: {found:?}, not {expected:?}"
        ));
        return false;
    }
    true
}

/// Notes a question that failed after an opening: one of the disk ends the check, any other
/// breaks a rule.
fn question_failed(record: &Shared, what: &str, error: &Error) -> bool {
    if !by_the_disk(error) {
        lock(record).violation(format!("after opening, {what}: {error}"));
    }
    false
}

/// Checks the answered creations, and the lost ones, against the logs of `state`.
fn check_answers(record: &mut Record, state: &State) {
    let mut broken = Vec::new();
    for (name, version, head) in &record.answered {
        let log = state.logs.get(name).map_or(&[][..], Vec::as_slice);
        let found = log
            .iter()
            .any(|(revision, moved)| *revision == *version && moved.after == Some(*head));
        if !found {
            broken.push(format!(
                "after opening: the answered creation of {head} on {name}, at version \
                 {version}, is not in its log"
            ));
        }
    }
    for (name, &(version, head)) in &record.last {
        let found = state
            .workspaces
            .get(name)
            .map(|&(head, version)| Workspace { head, version });
        match found {
            Some(w) if w.version > version || (w.version == version && w.head == Some(head)) => {}
            found => broken.push(format!(
                "after opening: workspace {name} is {found:?}, before its last answered \
                 creation, {head} at {version}"
            )),
        }
    }
    for lost in std::mem::take(&mut record.lost) {
        let log = state
            .logs
            .get(&lost.workspace)
            .map_or(&[][..], Vec::as_slice);
        let whole = log
            .iter()
            .any(|(revision, moved)| *revision > lost.expected && moved.after == Some(lost.last));
        if whole {
            record.stats.lost_whole += 1;
        } else {
            record.stats.lost_absent += 1;
        }
    }
    for what in broken {
        record.violation(what);
    }
}

/// A client: creates batches of changesets on the workspaces and reads them back, one call
/// at a time, until a call fails.
async fn run_client<M: MetaBackend>(
    engine: Engine<SimEnv, Local<SimEnv>, M>,
    record: Shared,
    rng: Arc<Mutex<SimRng>>,
) {
    loop {
        let (roll, draw) = {
            let mut rng = lock_rng(&rng);
            (rng.below(100), rng.next_u64())
        };
        let workspace = WORKSPACES[usize::try_from(draw % 3).unwrap_or(0)];
        let go = match roll {
            0..=47 => create(&engine, &record, &rng, workspace).await,
            48..=59 => read(&engine, &record, workspace, draw >> 8).await,
            60..=64 => changesets(&engine, &record, draw >> 8).await,
            65..=68 => contents(&engine, &record, draw >> 8).await,
            69..=79 => refs::move_ref(&engine, &record, &rng).await,
            80..=91 => refs::put_and_map(&engine, &record, &rng).await,
            92..=95 => refs::make_tag(&engine, &record, &rng).await,
            _ => refs::read_named(&engine, &record, draw >> 8).await,
        };
        if !go {
            return;
        }
    }
}

/// Notes a failed call: one of the disk ends the client, any other breaks a rule.
fn failed(record: &Shared, what: &str, error: &Error) -> bool {
    let mut record = lock(record);
    record.stats.failed_calls += 1;
    if !by_the_disk(error) {
        record.violation(format!("{what}: {error}"));
    }
    false
}

/// How a client breaks a batch on purpose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Broken {
    No,
    /// The contents of the last change of the last changeset are not put.
    MissingContent,
    /// The last changeset names a parent no one made.
    UnknownParent,
}

/// A batch built on the head `base`: its changesets, and the refusal it must get.
struct Batch {
    bytes: Vec<Vec<u8>>,
    ids: Vec<ChangesetId>,
    contents: Vec<Vec<u8>>,
    refusal: Option<Refusal>,
}

/// Builds a batch of one to three changesets on `base`: each changes one to three files,
/// sometimes merges a known changeset, sometimes amends `base`, and the batch is sometimes
/// broken on purpose.
fn build(record: &mut Record, rng: &mut SimRng, base: Option<ChangesetId>) -> Batch {
    let count = 1 + rng.below(3);
    let broken = match rng.below(40) {
        0 => Broken::MissingContent,
        1 => Broken::UnknownParent,
        _ => Broken::No,
    };
    let mut batch = Batch {
        bytes: Vec::new(),
        ids: Vec::new(),
        contents: Vec::new(),
        refusal: None,
    };
    let mut parent = base;
    for i in 0..count {
        let last = i + 1 == count;
        let mut parents: Vec<_> = parent.into_iter().collect();
        // Amend: the new head replaces the old one, on its parents.
        if i == 0
            && let Some(base) = base.and_then(|base| record.changesets.get(&base))
            && rng.chance(0.08)
        {
            parents.clone_from(&base.parents);
        }
        // Merge a changeset known for sure.
        if rng.chance(0.1) && !record.known.is_empty() {
            let other = record.known[rng.index(record.known.len())];
            if !parents.contains(&other) {
                parents.push(other);
            }
        }
        if last && broken == Broken::UnknownParent {
            parents.push(stranger());
        }
        let base_files = parents
            .first()
            .and_then(|p| record.files.get(p))
            .cloned()
            .unwrap_or_default();
        let changes = changes_on(
            record,
            rng,
            &base_files,
            parents.first().copied(),
            &mut batch,
        );
        let files = apply(&base_files, &changes).unwrap();
        let mut changeset = Changeset::new(
            Person {
                name: "client".into(),
                email: "client@example.com".into(),
            },
            Timestamp {
                millis: i64::try_from(record.next_changeset).unwrap_or(0),
                offset_minutes: 0,
            },
        );
        record.next_changeset += 1;
        changeset.parents = parents;
        let missing = (last && broken == Broken::MissingContent)
            .then(|| {
                changes.iter().rev().find_map(|(at, change)| match change {
                    FileChange::Change { content, .. } => Some((at.clone(), *content)),
                    FileChange::Delete | FileChange::Conflict { .. } => None,
                })
            })
            .flatten();
        changeset.file_changes = urd_types::changeset::FileChanges::Inline(changes);
        let bytes = changeset.to_bytes();
        let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
        let index = batch.ids.len();
        if last && broken == Broken::UnknownParent {
            batch.refusal = Some(refused(
                index,
                id,
                ChangesetRefusal::UnknownParent(stranger()),
            ));
        }
        if let Some((at, content)) = missing {
            // The first path that names these contents: they are new, so this one.
            batch.contents.retain(|c| ContentId::of(c) != content);
            batch.refusal = Some(refused(
                index,
                id,
                ChangesetRefusal::MissingContent { path: at, content },
            ));
        }
        record.files.insert(id, files);
        // A changeset on a parent no one made is in no history.
        let _ = record.history.add(id, &changeset.parents);
        record.changesets.insert(id, changeset);
        batch.bytes.push(bytes);
        batch.ids.push(id);
        parent = Some(id);
    }
    batch
}

/// One to three changes on `base_files`, the files of the first parent `first`: writes of
/// new contents, whose bytes go to `batch`, sometimes copied from a file of `first`, and
/// deletions of its files.
fn changes_on(
    record: &mut Record,
    rng: &mut SimRng,
    base_files: &Files,
    first: Option<ChangesetId>,
    batch: &mut Batch,
) -> BTreeMap<RepoPath, FileChange> {
    let mut changes = BTreeMap::new();
    for _ in 0..=rng.below(3) {
        let at = path(PATHS[rng.index(PATHS.len())]);
        if base_files.contains_key(&at) && rng.chance(0.2) {
            changes.insert(at, FileChange::Delete);
            continue;
        }
        let n = record.next_content;
        record.next_content += 1;
        let bytes = content(n);
        let copy_from = first
            .filter(|_| rng.chance(0.2))
            .and_then(|p| base_files.keys().next().map(|from| (from.clone(), p)));
        changes.insert(
            at,
            FileChange::Change {
                content: ContentId::of(&bytes),
                size: bytes.len() as u64,
                kind: FileKind::Regular,
                copy_from,
            },
        );
        batch.contents.push(bytes);
    }
    changes
}

fn refused(index: usize, id: ChangesetId, why: ChangesetRefusal) -> Refusal {
    Refusal::Changeset {
        index,
        id,
        why: Box::new(why),
    }
}

/// Reads `workspace`, builds a batch on its head, puts its contents and creates it.
async fn create<M: MetaBackend>(
    engine: &Engine<SimEnv, Local<SimEnv>, M>,
    record: &Shared,
    rng: &Mutex<SimRng>,
    workspace: &str,
) -> bool {
    let name = WorkspaceName::new(workspace).unwrap();
    let floor = lock(record).floor(workspace);
    let now = match engine.workspace(&name).await {
        Ok(now) => now,
        Err(error) => return failed(record, "a read of a workspace", &error),
    };
    lock(record).check_read(workspace, floor, now, "a read before a creation");
    let expected = now.map_or(0, |w| w.version);
    let batch = {
        let mut record = lock(record);
        let mut rng = lock_rng(rng);
        build(&mut record, &mut rng, now.and_then(|w| w.head))
    };
    if !batch.contents.is_empty() {
        match engine.put_contents(batch.contents.clone()).await {
            Ok(ids) => lock(record).put.extend(ids),
            Err(error) => return failed(record, "a put of contents", &error),
        }
    }
    let last = *batch.ids.last().unwrap();
    let floor = lock(record).floor(workspace);
    let answer = engine
        .create_changesets(&name, batch.bytes.clone(), expected)
        .await;
    let mut record = lock(record);
    match (answer, batch.refusal) {
        (Ok(created), None) => {
            if created.head != last || created.version <= expected {
                record.violation(format!(
                    "a creation of {last} on {workspace} at {expected} answered {created:?}"
                ));
            }
            record.stats.created += 1;
            record.stats.changesets += batch.ids.len();
            record.answer(workspace, created.version, last);
            record.known.extend(&batch.ids);
            true
        }
        (Err(Error::Moved { now: found }), None) => {
            record.stats.lost_races += 1;
            if found.is_some_and(|w| w.version == expected && expected != 0) {
                record.violation(format!(
                    "a lost race on {workspace} at {expected} found it there: {found:?}"
                ));
            }
            record.check_read(workspace, floor, found, "a lost race");
            record.known.extend(&batch.ids);
            true
        }
        (Err(Error::Refused(refusal)), Some(expected)) if refusal == expected => {
            record.stats.refused += 1;
            if let Refusal::Changeset { index, .. } = refusal {
                record.known.extend(&batch.ids[..index]);
            }
            true
        }
        (Err(error), _) if by_the_disk(&error) => {
            record.stats.failed_calls += 1;
            record.lost.push(Lost {
                workspace: workspace.to_owned(),
                expected,
                last,
            });
            false
        }
        (answer, refusal) => {
            record.violation(format!(
                "a creation of {last} on {workspace} at {expected}, to be refused as \
                 {refusal:?}, answered {answer:?}"
            ));
            false
        }
    }
}

/// Reads the head of `workspace`, lists its root and a directory, reads a file, and checks
/// them against the files the head was made with.
async fn read<M: MetaBackend>(
    engine: &Engine<SimEnv, Local<SimEnv>, M>,
    record: &Shared,
    workspace: &str,
    draw: u64,
) -> bool {
    let name = WorkspaceName::new(workspace).unwrap();
    let floor = lock(record).floor(workspace);
    let now = match engine.workspace(&name).await {
        Ok(now) => now,
        Err(error) => return failed(record, "a read of a workspace", &error),
    };
    lock(record).check_read(workspace, floor, now, "a read");
    let Some(head) = now.and_then(|w| w.head) else {
        return true;
    };
    let files = lock(record).files.get(&head).cloned();
    let Some(files) = files else {
        lock(record).violation(format!(
            "the head of {workspace} is {head}, which no one made"
        ));
        return false;
    };
    let dir = [None, Some("a"), Some("b/c")][usize::try_from(draw % 3).unwrap_or(0)].map(path);
    let listing = match engine.list_dir(head, dir.as_ref(), None, 100).await {
        Ok(listing) => listing,
        Err(error) => return failed(record, "a listing", &error),
    };
    let expected = children(&files, dir.as_ref());
    let found: BTreeMap<String, Option<Entry>> = listing
        .entries
        .into_iter()
        .map(|(name, entry)| {
            let file = matches!(entry, Entry::File { .. }).then_some(entry);
            (name.as_str().to_owned(), file)
        })
        .collect();
    let expected: BTreeMap<String, Option<Entry>> = expected
        .into_iter()
        .map(|(name, file)| (name, file.map(File::entry)))
        .collect();
    let at = path(PATHS[usize::try_from((draw >> 4) % PATHS.len() as u64).unwrap_or(0)]);
    let entry = match engine.entry(head, &at).await {
        Ok(entry) => entry,
        Err(error) => return failed(record, "a read of an entry", &error),
    };
    let mut record = lock(record);
    record.stats.reads += 1;
    if found != expected {
        record.violation(format!(
            "the listing of {dir:?} at {head}: {found:?}, not {expected:?}"
        ));
    }
    let file = files.get(&at).map(|f| f.entry());
    let entry_ok = match (&entry, &file) {
        (Some(Entry::Dir { .. }), None) => files.keys().any(|f| at.is_ancestor_of(f)),
        (entry, file) => entry == file,
    };
    if !entry_ok {
        record.violation(format!("the entry {at} at {head}: {entry:?}, not {file:?}"));
    }
    true
}

/// Reads a few changesets known for sure, and one no one made.
async fn changesets<M: MetaBackend>(
    engine: &Engine<SimEnv, Local<SimEnv>, M>,
    record: &Shared,
    draw: u64,
) -> bool {
    let ids: Vec<_> = {
        let record = lock(record);
        let known = &record.known;
        let mut ids = vec![stranger()];
        if !known.is_empty() {
            for k in 0..3 {
                let at = usize::try_from((draw >> (8 * k)) % known.len() as u64).unwrap_or(0);
                ids.push(known[at]);
            }
        }
        ids
    };
    let found = match engine.changesets(&ids).await {
        Ok(found) => found,
        Err(error) => return failed(record, "a read of changesets", &error),
    };
    let mut record = lock(record);
    record.stats.reads += 1;
    let expected: Vec<_> = ids
        .iter()
        .map(|id| {
            record
                .changesets
                .get(id)
                .cloned()
                .filter(|_| *id != stranger())
        })
        .collect();
    if found != expected {
        record.violation(format!("a read of changesets {ids:?} found {found:?}"));
    }
    true
}

/// Reads the infos of a few contents a client made, of one no one made, and the contents of
/// their git blob ids, and checks them: a content whose put was answered has its info and
/// its alias; any other has them right, or none.
async fn contents<M: MetaBackend>(
    engine: &Engine<SimEnv, Local<SimEnv>, M>,
    record: &Shared,
    draw: u64,
) -> bool {
    let made = lock(record).next_content;
    let mut numbers: Vec<u64> = (0..3)
        .filter(|_| made > 0)
        .map(|k| (draw >> (8 * k)) % made)
        .collect();
    // One no one made.
    numbers.push(made + 1_000_000);
    let bytes: Vec<Vec<u8>> = numbers.iter().map(|&n| content(n)).collect();
    let infos: Vec<(ContentId, ContentInfo)> = bytes.iter().map(|b| ContentInfo::of(b)).collect();
    let ids: Vec<ContentId> = infos.iter().map(|(id, _)| *id).collect();
    // Whether each put was answered before the reads: one answered while they run may
    // come after them.
    let put: Vec<bool> = {
        let record = lock(record);
        ids.iter().map(|id| record.put.contains(id)).collect()
    };
    let found = match engine.content_infos(&ids).await {
        Ok(found) => found,
        Err(error) => return failed(record, "a read of the infos of contents", &error),
    };
    let blobs: Vec<_> = infos.iter().filter_map(|(_, info)| info.git).collect();
    let named = match engine.contents_of_git_blobs(&blobs).await {
        Ok(named) => named,
        Err(error) => return failed(record, "a read of the contents of git blobs", &error),
    };
    let mut record = lock(record);
    record.stats.infos += 1;
    for ((((id, info), found), named), put) in infos.iter().zip(found).zip(named).zip(put) {
        let info_ok = found == Some(*info) || (!put && found.is_none());
        let named_ok = named == Some(*id) || (!put && named.is_none());
        if !info_ok || !named_ok {
            record.violation(format!(
                "contents {id}, put: {put}: its info is {found:?}, not {info:?}; its git blob \
                 id names {named:?}"
            ));
        }
    }
    true
}
