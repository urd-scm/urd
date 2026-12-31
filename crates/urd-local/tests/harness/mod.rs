//! The trial: a host runs a repository under clients that put objects and set records at
//! once, while a seeded nemesis cuts its power (in both crash modes), restarts it, makes its
//! disk fail and fills it.
//!
//! What the clients were answered, and what they read, is kept outside the simulated disk.
//! An answer, or a read, that shows an object or a record **acknowledges** it: the
//! repository promised it durable. The acknowledged calls are replayed on the store in
//! memory of `urd-store`, the model of every store. After every opening of the repository,
//! and once more at the end on a healed disk, it is checked:
//!
//! - every acknowledged object is there, as in the model, with its bytes and its type: read
//!   back for the newest after each opening, and for every one at the end;
//! - every acknowledged record is there with its value, as in the model: so no record ever
//!   changed its value, since the model refuses a second value;
//! - a record that was never acknowledged, whose answer was lost, is absent or holds a value
//!   that was sent for it; once seen, it is acknowledged.
//!
//! And while the clients run, every answer and every read is checked the same way. The
//! first opening makes the repository; an opening that finds none after it was made, or
//! that fails other than by the disk, breaks the promises too.
//!
//! Readers, several at once, open the repository for reading and check it the same way at
//! a quarter of the boots and at the last, before the clients, and after every close of
//! the repository that answered. After a power cut they find it to repair, and one of them
//! repairs it while the others wait. After a close known to be clean, as the disk could not
//! fail since the repository was opened, they must write nothing in the repository: the
//! trace is marked around them, and checked once the trial ends. A writer's session ends
//! when a call fails, or after a drawn time, so that some closes are clean.
//!
//! `URD_LOCAL_DIR_SYNC` says what a sync of a directory makes durable on the simulated
//! disk: `journal` (the default) or `own` (see [`DirSync`]).
//!
//! Some objects live in the namespace of a region, or of a bubble (see [`space`]): their
//! puts make and write the stores of the regions and of the bubbles, and they are checked in
//! their namespace, and absent from the public one, as the others are in theirs.
//!
//! **The setup that defers durability** ([`Setup::Deferred`]) opens the repository to defer
//! it, and runs beside the clients a task that makes a barrier at moments the seed chooses.
//! What a session's answers and reads show is acknowledged only once a barrier, or the
//! close, that was called after them answers; until then a get or a read in the session
//! must still find it, and a crash may lose it. Clients also put an object and then set a
//! record that names it, a link: after any crash, every link the repository holds names an
//! object that is there, whole, whether a barrier covered it or not.

#![allow(dead_code, reason = "each test crate uses a part of the harness")]
#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use tokio::task::JoinSet;
use urd_env::sim::{
    CrashMode, DirSync, DiskFaults, EventKind, Sim, SimBuilder, SimEnv, SimRng, Trace,
};
use urd_env::{Env, Fs};
use urd_local::{Bug, CallError, Local, OpenError, Options};
use urd_meta::MetaError;
use urd_store::{
    BubbleId, MemObjects, Namespace, ObjectBackend, RegionId, SetOnce, StoreError, Stored,
};
use urd_types::Hash;
use urd_types::object::ObjectType;

/// The host that runs the repository.
pub(crate) const HOST: &str = "repo";
/// The simulated time the nemesis acts, before the final check: long enough for the
/// clients to do enough, though readers take a part of it.
pub(crate) const DURATION: Duration = Duration::from_millis(1500);
/// The clients: tasks of the host, each one call at a time.
const CLIENTS: usize = 6;
/// The keys of the records: few, so that clients set the same ones.
const KEYS: u64 = 12;
/// Small segments, so that the store of objects starts new ones often.
const SEGMENT_SIZE: u64 = 16 << 10;
/// How many of the newest objects count as recent.
const RECENT: u64 = 24;
/// The readers that open the repository at once.
const READERS: usize = 3;
/// How long a reader waits for the lock: while one of them repairs what a power cut left,
/// the others wait for it.
const READ_WAIT: Duration = Duration::from_secs(1);
/// The least and the most time the clients run before the repository is closed, if no call
/// failed first.
const SESSION: (Duration, Duration) = (Duration::from_millis(20), Duration::from_millis(120));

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
const BARRIER_EVERY: Duration = Duration::from_millis(30);

/// What the keys of links start with: records whose value is the id of an object.
const LINK: &str = "n/";

/// The key of the link to object `n`.
fn link(n: u64) -> Vec<u8> {
    format!("{LINK}{n}").into_bytes()
}

/// Object number `n`: up to 1,500 bytes, of a type that depends on `n`.
fn object(n: u64) -> (ObjectType, Hash, Vec<u8>) {
    let types = [ObjectType::Content, ObjectType::Chunk, ObjectType::Tree];
    let ty = types[usize::try_from(n % 3).unwrap_or(0)];
    let len = usize::try_from(n.wrapping_mul(7919) % 1500).unwrap_or(0);
    let mut bytes = n.to_be_bytes().to_vec();
    bytes.resize(8 + len, 0x5a);
    (ty, ty.hash(&bytes), bytes)
}

/// The namespace of object `n`: contents and chunks of one number in four are in a region,
/// of two; one object in eight is in a bubble's public part, and contents and chunks of one
/// number in eight in the namespace of a region inside that bubble; the others public.
fn space(n: u64) -> Namespace {
    let (ty, _, _) = object(n);
    let bubble = BubbleId::from_bytes([0xb0; 16]);
    let region = match n % 8 {
        1 | 7 => "r",
        5 => "s.2",
        3 => return Namespace::PUBLIC.in_bubble(bubble),
        _ => return Namespace::Public,
    };
    if !matches!(ty, ObjectType::Content | ObjectType::Chunk) {
        return Namespace::Public;
    }
    let region = match RegionId::new(region) {
        Ok(region) => Namespace::Region(region),
        Err(error) => unreachable!("{region:?} is a region's id: {error}"),
    };
    if n % 8 == 7 {
        region.in_bubble(bubble)
    } else {
        region
    }
}

fn key(k: u64) -> Vec<u8> {
    format!("k/{k}").into_bytes()
}

/// The value most clients set for the key `k`; `other` draws another one. Long for a few
/// keys.
fn value(k: u64, other: Option<u64>) -> Vec<u8> {
    let mut value = match other {
        None => format!("the value of {k}").into_bytes(),
        Some(draw) => format!("value {draw} of {k}").into_bytes(),
    };
    if k.is_multiple_of(4) {
        value.resize(3000, b'.');
    }
    value
}

/// What a trial found.
#[derive(Debug)]
pub(crate) struct TrialOutcome {
    /// The broken promises, in order: none if the repository kept them all.
    pub(crate) violations: Vec<String>,
    pub(crate) trace: Trace,
    pub(crate) simulated: Duration,
    pub(crate) stats: Stats,
}

/// What happened in a trial, to tell that it did something.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stats {
    pub(crate) objects: usize,
    /// Of them, those put in a region.
    pub(crate) region_objects: usize,
    /// Of them, those put in a bubble.
    pub(crate) bubble_objects: usize,
    pub(crate) records: usize,
    pub(crate) conflicts: usize,
    pub(crate) reads: usize,
    pub(crate) failed_calls: usize,
    pub(crate) checks: usize,
    pub(crate) failed_opens: usize,
    /// Openings for reading, each checked.
    pub(crate) reading_opens: usize,
    /// Shared holds of the lock taken while another was held: readers at the same time.
    pub(crate) readers_at_once: usize,
    /// Readers after a clean close, whose writes were checked: none.
    pub(crate) quiet_sessions: usize,
    pub(crate) power_cuts: usize,
    pub(crate) restarts: usize,
    pub(crate) disk_faults: usize,
    /// In the deferred setup: the barriers that answered, and the links found after an
    /// opening, each naming an object that is there.
    pub(crate) barriers: usize,
    pub(crate) links: usize,
}

impl std::ops::AddAssign<&Stats> for Stats {
    fn add_assign(&mut self, other: &Stats) {
        self.barriers += other.barriers;
        self.links += other.links;
        self.objects += other.objects;
        self.region_objects += other.region_objects;
        self.bubble_objects += other.bubble_objects;
        self.records += other.records;
        self.conflicts += other.conflicts;
        self.reads += other.reads;
        self.failed_calls += other.failed_calls;
        self.checks += other.checks;
        self.failed_opens += other.failed_opens;
        self.reading_opens += other.reading_opens;
        self.readers_at_once += other.readers_at_once;
        self.quiet_sessions += other.quiet_sessions;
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

/// Everything the trial keeps outside the simulated disk.
#[derive(Default)]
struct Record {
    phase: Phase,
    /// Whether `init` returned once: from then on, the repository exists.
    made: bool,
    next_object: u64,
    /// The acknowledged objects, by id, with their numbers.
    objects: BTreeMap<Hash, u64>,
    /// The values sent for each record key.
    sent: BTreeMap<Vec<u8>, BTreeSet<Vec<u8>>>,
    /// The acknowledged calls, applied: objects and records.
    model: MemObjects,
    /// The sessions of readers after a clean close, so far: each is marked in the trace.
    sessions: u64,
    /// How many times the nemesis set faults that make the disk fail, and whether it can
    /// fail now.
    disk: (u64, bool),
    violations: Vec<String>,
    stats: Stats,
    setup: Setup,
    /// In the deferred setup, what the session showed that no barrier made durable yet, in
    /// order; and the objects and the values of records among it.
    held: Vec<Held>,
    held_objects: BTreeSet<Hash>,
    held_records: BTreeMap<Vec<u8>, Vec<u8>>,
}

/// What a session showed, held back until a barrier makes it durable.
#[derive(Clone, Debug)]
enum Held {
    /// Object `n`.
    Object(u64),
    /// A record, with its value.
    Record(Vec<u8>, Vec<u8>),
}

type Shared = Arc<Mutex<Record>>;

fn lock(record: &Shared) -> MutexGuard<'_, Record> {
    record.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Polls a future that is ready at once: those of the store in memory.
fn now<F: Future>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        Poll::Pending => unreachable!("the store in memory answers at once"),
    }
}

impl Record {
    fn violation(&mut self, what: String) {
        self.violations.push(what);
    }

    /// Notes that the nemesis set the faults of the disk to `faults`.
    fn set_disk(&mut self, faults: &DiskFaults) {
        let can_fail = faults.read_error > 0.0
            || faults.write_error > 0.0
            || faults.sync_error > 0.0
            || faults.capacity.is_some();
        let times = self.disk.0 + u64::from(can_fail);
        self.disk = (times, can_fail);
    }

    /// The number of a recent object, from `draw`.
    fn recent(&self, draw: u64) -> u64 {
        let recent = RECENT.min(self.next_object).max(1);
        self.next_object.saturating_sub(1 + draw % recent)
    }

    /// Notes that object `n` is acknowledged.
    fn acknowledge_object(&mut self, n: u64) {
        let (ty, id, bytes) = object(n);
        if self.objects.insert(id, n).is_none()
            && let Err(error) = now(self.model.put_in(&space(n), ty, id, bytes))
        {
            self.violation(format!("the model refused object {n}: {error}"));
        }
    }

    /// Notes that the record `key` holds `value`, as an answer or a read showed: it must be
    /// a value that was sent, and the one the model has, if any.
    fn acknowledge_record(&mut self, key: &[u8], value: &[u8], how: &str) {
        let sent = self.sent.get(key).is_some_and(|sent| sent.contains(value));
        if !sent {
            let what = format!(
                "{how}: record {:?} holds a value that was never sent, {:?}",
                key.escape_ascii().to_string(),
                value.escape_ascii().to_string()
            );
            self.violation(what);
            return;
        }
        match now(self.model.set_record(key.to_vec(), value.to_vec())) {
            Ok(_) => {}
            Err(StoreError::RecordConflict { existing, .. }) => {
                let what = format!(
                    "{how}: record {:?} changed its value from {:?} to {:?}",
                    key.escape_ascii().to_string(),
                    existing.escape_ascii().to_string(),
                    value.escape_ascii().to_string()
                );
                self.violation(what);
            }
            Err(error) => self.violation(format!("the model refused a record: {error}")),
        }
    }

    /// The value the model holds for `key`, if any: acknowledged.
    fn acknowledged_record(&self, key: &[u8]) -> Option<Vec<u8>> {
        now(self.model.record(key)).ok().flatten()
    }

    /// Notes that a call of the session showed object `n`: acknowledged in the durable
    /// setup, held back in the deferred one.
    fn note_object(&mut self, n: u64) {
        if self.setup == Setup::Durable {
            self.acknowledge_object(n);
            return;
        }
        self.held_objects.insert(object(n).1);
        self.held.push(Held::Object(n));
    }

    /// Notes that a call of the session showed the record `key` holding `value`: as
    /// [`Record::acknowledge_record`] in the durable setup; held back in the deferred one,
    /// once checked against what is acknowledged and what the session showed.
    fn note_record(&mut self, key: &[u8], value: &[u8], how: &str) {
        if self.setup == Setup::Durable {
            self.acknowledge_record(key, value, how);
            return;
        }
        let sent = self.sent.get(key).is_some_and(|sent| sent.contains(value));
        let before = self
            .held_records
            .get(key)
            .cloned()
            .or_else(|| self.acknowledged_record(key));
        if !sent || before.as_deref().is_some_and(|before| before != value) {
            let what = format!(
                "{how}: record {:?} holds {:?}, sent: {sent}, before: {before:?}",
                key.escape_ascii().to_string(),
                value.escape_ascii().to_string()
            );
            self.violation(what);
            return;
        }
        self.held_records.insert(key.to_vec(), value.to_vec());
        self.held.push(Held::Record(key.to_vec(), value.to_vec()));
    }

    /// The value of `key` acknowledged, or shown by the session.
    fn shown_record(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.held_records
            .get(key)
            .cloned()
            .or_else(|| self.acknowledged_record(key))
    }

    /// Notes that a barrier, or a close, called once the session had shown `count` things,
    /// answered: they are acknowledged.
    fn made_durable(&mut self, count: usize) {
        let count = count.min(self.held.len());
        for held in self.held.drain(..count).collect::<Vec<_>>() {
            match held {
                Held::Object(n) => self.acknowledge_object(n),
                Held::Record(key, value) => self.acknowledge_record(&key, &value, "a barrier"),
            }
        }
    }

    /// Before an opening: what no barrier made durable may be lost.
    fn rewind(&mut self) {
        self.held.clear();
        self.held_objects.clear();
        self.held_records.clear();
    }
}

/// Whether a call failed because the disk did, or because its store stopped after the disk
/// did: what the nemesis causes, and the end of a client.
fn by_the_disk(error: &StoreError) -> bool {
    let StoreError::Failed(cause) = error else {
        return false;
    };
    match cause.downcast_ref::<CallError>() {
        Some(
            CallError::Objects(error)
            | CallError::Region { error, .. }
            | CallError::Bubble { error, .. },
        ) => matches!(
            error,
            urd_segstore::StoreError::Io(_) | urd_segstore::StoreError::Poisoned(_)
        ),
        Some(CallError::Meta(error)) => meta_by_the_disk(error),
        _ => false,
    }
}

fn meta_by_the_disk(error: &MetaError) -> bool {
    matches!(error, MetaError::Io(_) | MetaError::Poisoned)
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

/// Runs the trial of `seed`.
pub(crate) fn trial(seed: u64) -> TrialOutcome {
    trial_of(seed, None)
}

/// What a sync of a directory makes durable on the simulated disk, as `URD_LOCAL_DIR_SYNC`
/// says: `journal` (the default) for one ordered journal, `own` for each directory on its
/// own, as `Fs::sync_dir` promises (see [`DirSync`]).
pub(crate) fn dir_sync() -> DirSync {
    let mode = std::env::var("URD_LOCAL_DIR_SYNC").unwrap_or_default();
    assert!(
        matches!(mode.as_str(), "" | "journal" | "own"),
        "URD_LOCAL_DIR_SYNC={mode}: `journal` (the default) or `own`"
    );
    if mode == "own" {
        DirSync::Own
    } else {
        DirSync::Journal
    }
}

/// Runs the trial of `seed`, with the deliberate bug `bug` if any.
pub(crate) fn trial_of(seed: u64, bug: Option<Bug>) -> TrialOutcome {
    trial_in(Setup::Durable, seed, bug)
}

/// Runs the trial of `seed` in `setup`, with the deliberate bug `bug` if any.
pub(crate) fn trial_in(setup: Setup, seed: u64, bug: Option<Bug>) -> TrialOutcome {
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_hours(1))
        .dir_sync(dir_sync())
        .build();
    let record = Shared::default();
    lock(&record).setup = setup;
    let rng = Arc::new(Mutex::new(sim.rng("clients")));
    let barrier_rng = Arc::new(Mutex::new(sim.rng("barriers")));
    let mut options = Options::default()
        .with_segment_size(SEGMENT_SIZE)
        .with_defer(setup == Setup::Deferred);
    if let Some(bug) = bug {
        options = options.with_bug(bug);
    }
    let (host_record, host_rng) = (record.clone(), rng.clone());
    sim.host(HOST, move |env| {
        let rngs = (host_rng.clone(), barrier_rng.clone());
        run_host(env, options.clone(), host_record.clone(), rngs)
    })
    .unwrap();
    let mut stats = Stats::default();
    nemesis(&mut sim, &mut stats, &record);
    finish(&mut sim, &record);
    let simulated = sim.elapsed();
    let trace = sim.trace();
    let mut record = lock(&record);
    stats += &record.stats;
    stats.readers_at_once = readers_at_once(&trace);
    let sessions = record.sessions;
    stats.quiet_sessions = check_quiet(&trace, sessions, &mut record.violations);
    TrialOutcome {
        violations: std::mem::take(&mut record.violations),
        trace,
        simulated,
        stats,
    }
}

/// The disk events of `trace`, faults included: an operation that the disk refused was
/// asked all the same.
fn disk_events(trace: &Trace) -> impl Iterator<Item = &str> {
    trace
        .events()
        .iter()
        .filter(|event| matches!(event.kind, EventKind::Disk | EventKind::Fault))
        .map(|event| event.detail.as_str())
}

/// How many times the lock of the repository was taken shared while another holder had it
/// shared.
fn readers_at_once(trace: &Trace) -> usize {
    let path = dir().join(urd_local::LOCK_FILE).display().to_string();
    let (taken, freed) = (
        format!("lock {path} shared -> taken "),
        format!("unlock {path} shared "),
    );
    // A lock's number, without what may follow it: `: the process ended` at a power cut.
    let number = |rest: &str| rest.split([':', ' ']).next().unwrap_or_default().to_owned();
    let mut held = BTreeSet::new();
    let mut at_once = 0;
    for event in disk_events(trace) {
        if let Some(rest) = event.strip_prefix(&taken) {
            if !held.is_empty() {
                at_once += 1;
            }
            held.insert(number(rest));
        } else if let Some(rest) = event.strip_prefix(&freed) {
            held.remove(&number(rest));
        }
    }
    at_once
}

/// The mark of the trace at the end `end` (`from` or `to`) of the session of readers `n`.
fn session_mark(n: u64, end: &str) -> PathBuf {
    PathBuf::from(format!("/marks/{n}-{end}"))
}

/// Checks that the readers of each of the first `sessions` sessions after a clean close
/// wrote nothing in the repository, and returns how many sessions were checked: those whose
/// two marks the disk made, in one life of the host.
fn check_quiet(trace: &Trace, sessions: u64, violations: &mut Vec<String>) -> usize {
    let events: Vec<&str> = disk_events(trace).collect();
    let made = |n: u64, end: &str| {
        let mark = format!("create_dir_all {} -> ok", session_mark(n, end).display());
        events.iter().position(|event| *event == mark)
    };
    let inside = dir().display().to_string();
    let changes = [
        "write ",
        "set_len ",
        "sync ",
        "sync_dir ",
        "rename ",
        "remove_",
        "create_dir_all ",
    ];
    let mut checked = 0;
    for n in 1..=sessions {
        let (Some(from), Some(to)) = (made(n, "from"), made(n, "to")) else {
            continue;
        };
        checked += 1;
        let written: Vec<&str> = events[from + 1..to]
            .iter()
            .filter(|event| {
                changes.iter().any(|change| event.starts_with(change)) && event.contains(&inside)
            })
            .copied()
            .collect();
        if !written.is_empty() {
            violations.push(format!(
                "readers after a clean close wrote, in session {n}: {written:?}"
            ));
        }
    }
    checked
}

/// The bytes of the files of the repository on the disk of the host, roughly: its
/// metadata store and its first segments.
fn used(sim: &Sim<'_>) -> u64 {
    let meta = dir().join("meta").join(urd_meta::LOCAL_FILE);
    let mut paths = vec![meta];
    paths.extend((1..64).map(|n| {
        dir()
            .join("objects")
            .join(urd_segstore::segment::file_name(n))
    }));
    paths
        .iter()
        .filter_map(|path| sim.read_file(HOST, path).unwrap())
        .map(|bytes| bytes.len() as u64)
        .sum()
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

/// Cuts the power, restarts, and makes the disk fail and fill, at moments of the seed, for
/// [`DURATION`].
fn nemesis(sim: &mut Sim<'_>, stats: &mut Stats, record: &Shared) {
    let mut rng = sim.rng("nemesis");
    let mut faults = healthy();
    set_faults(sim, record, &faults);
    while sim.elapsed() < DURATION {
        let pause = rng.duration(Duration::from_millis(1), Duration::from_millis(40));
        sim.run_for(pause).unwrap();
        match rng.below(20) {
            0..=5 => {
                faults.crash_mode = if rng.chance(0.5) {
                    CrashMode::Prefix
                } else {
                    CrashMode::AnySubset
                };
                set_faults(sim, record, &faults);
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
                set_faults(sim, record, &faults);
                stats.disk_faults += 1;
            }
            9 => {
                faults.capacity = Some(used(sim) + rng.below(64 << 10));
                set_faults(sim, record, &faults);
                stats.disk_faults += 1;
            }
            10..=14 => {
                faults = DiskFaults {
                    crash_mode: faults.crash_mode,
                    ..healthy()
                };
                set_faults(sim, record, &faults);
            }
            _ => {}
        }
    }
}

/// Sets the faults of the disk, and notes them in `record`.
fn set_faults(sim: &mut Sim<'_>, record: &Shared, faults: &DiskFaults) {
    sim.set_disk_faults(HOST, faults.clone()).unwrap();
    lock(record).set_disk(faults);
}

/// Heals the disk, cuts the power one last time so that nothing more is answered, and
/// waits for the repository to open again and be checked.
fn finish(sim: &mut Sim<'_>, record: &Shared) {
    lock(record).phase = Phase::Finishing;
    set_faults(sim, record, &healthy());
    sim.crash(HOST).unwrap();
    sim.restart(HOST).unwrap();
    let deadline = sim.elapsed() + Duration::from_secs(10);
    while lock(record).phase != Phase::Checked {
        if sim.elapsed() > deadline || !sim.is_running(HOST).unwrap() {
            let what = "the repository was never checked on a healed disk".to_owned();
            lock(record).violation(what);
            return;
        }
        sim.step().unwrap();
    }
}

/// The software of the host, at each boot: readers may check the repository first; then it
/// opens it (makes it the first time), checks it unless the readers did, runs the clients
/// until one fails or their time is up, closes it, and again, with readers after each close.
async fn run_host(
    env: SimEnv,
    options: Options,
    record: Shared,
    (rng, barrier_rng): (Arc<Mutex<SimRng>>, Arc<Mutex<SimRng>>),
) -> std::io::Result<()> {
    // What commands that only read find first at a boot, which follows a power cut or a
    // restart: everything acknowledged, the repository repaired first by one of them. At the
    // last boot, theirs is the check that counts. Their check stands for the first opening
    // for writing after it, of the same disk: nothing was written between. Tried even if no
    // making was answered: the answer may be what the power cut took. At a quarter of the
    // boots only, and always at the last: the readers that wait for the one that repairs
    // wait whole retries of the lock, time that the clients lose.
    let last = lock(&record).phase == Phase::Finishing;
    let mut read = last || lock_rng(&rng).chance(0.25);
    let mut clean = false;
    loop {
        // What the last session held back may be lost.
        lock(&record).rewind();
        let checked = read && read_together(&env, &options, &record, clean).await;
        // The disk as the session starts: a close is known clean only if it could not fail
        // meanwhile, as a store that the disk stopped closes as a crash would, without an
        // error.
        let disk = lock(&record).disk;
        let Some(local) = open_or_make(&env, &options, &record).await else {
            (read, clean) = (false, false);
            tokio::time::sleep(Duration::from_millis(5)).await;
            continue;
        };
        let checked = checked || check(&local, &record).await;
        if checked && lock(&record).phase == Phase::Chaos {
            let mut clients = JoinSet::new();
            for _ in 0..CLIENTS {
                clients.spawn(run_client(local.clone(), record.clone(), rng.clone()));
            }
            if lock(&record).setup == Setup::Deferred {
                let barriers = make_barriers(local.clone(), record.clone(), barrier_rng.clone());
                clients.spawn(barriers);
            }
            // A client returns once a call failed. The time is up sooner or later, so that
            // some closes are clean, and readers follow them.
            let session = lock_rng(&rng).duration(SESSION.0, SESSION.1);
            tokio::select! {
                biased;
                _ = clients.join_next() => {}
                () = tokio::time::sleep(session) => {}
            }
            clients.shutdown().await;
        }
        // A close is a barrier first.
        let held = lock(&record).held.len();
        let closed = local.close().await.is_ok();
        if closed {
            lock(&record).made_durable(held);
        }
        clean = closed && !disk.1 && lock(&record).disk == disk;
        read = closed;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Makes a barrier of `local` at moments of `rng`, until one fails; each that answers
/// acknowledges what the session showed before it was called.
async fn make_barriers(local: Local<SimEnv>, record: Shared, rng: Arc<Mutex<SimRng>>) {
    loop {
        let pause = lock_rng(&rng).duration(Duration::from_millis(1), BARRIER_EVERY);
        tokio::time::sleep(pause).await;
        let held = lock(&record).held.len();
        if local.barrier().await.is_err() {
            return;
        }
        let mut record = lock(&record);
        record.made_durable(held);
        record.stats.barriers += 1;
    }
}

/// [`READERS`] readers at once, each of which opens the repository for reading, checks it,
/// and closes it: whether one of them checked it. After a clean close (`clean`), the trace
/// is marked around them, so that the end of the trial checks that they wrote nothing.
async fn read_together(env: &SimEnv, options: &Options, record: &Shared, clean: bool) -> bool {
    let session = clean.then(|| {
        let mut record = lock(record);
        record.sessions += 1;
        record.sessions
    });
    if let Some(n) = session {
        mark(env, session_mark(n, "from")).await;
    }
    let options = options.clone().with_lock_wait(READ_WAIT);
    let mut readers = JoinSet::new();
    for _ in 0..READERS {
        readers.spawn(read_once(env.clone(), options.clone(), record.clone()));
    }
    let mut checked = false;
    while let Some(done) = readers.join_next().await {
        checked |= done.unwrap_or(false);
    }
    if let Some(n) = session {
        mark(env, session_mark(n, "to")).await;
    }
    checked
}

/// A reader: opens the repository for reading, checks it, and closes it. Whether it
/// checked it.
async fn read_once(env: SimEnv, options: Options, record: Shared) -> bool {
    let Some(local) = open_reading(&env, &options, &record).await else {
        return false;
    };
    let checked = check(&local, &record).await;
    let _ = local.close().await;
    checked
}

/// Marks the trace with a directory made at `path`. A mark that the disk refuses is no
/// mark: what it would have marked is not checked.
async fn mark(env: &SimEnv, path: PathBuf) {
    let fs = env.fs().clone();
    let _ = env.blocking(move || fs.create_dir_all(&path)).await;
}

/// Opens the repository, or makes it if there is none and none was made: `None` if the
/// disk failed.
async fn open_or_make(env: &SimEnv, options: &Options, record: &Shared) -> Option<Local<SimEnv>> {
    let opened = match Local::open(env.clone(), &dir(), options.clone()).await {
        Err(OpenError::NotARepository { .. }) if !lock(record).made => {
            let made = Local::init(env.clone(), &dir(), options.clone()).await;
            if made.is_ok() {
                lock(record).made = true;
            }
            made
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

/// Opens the repository for reading: `None` if the disk failed, or if there is none and
/// none was made.
async fn open_reading(env: &SimEnv, options: &Options, record: &Shared) -> Option<Local<SimEnv>> {
    match Local::open_reading(env.clone(), &dir(), options.clone()).await {
        Ok(local) => {
            lock(record).stats.reading_opens += 1;
            Some(local)
        }
        Err(OpenError::NotARepository { .. }) if !lock(record).made => None,
        Err(error) => {
            let mut record = lock(record);
            record.stats.failed_opens += 1;
            if !open_by_the_disk(&error) {
                record.violation(format!(
                    "an opening for reading failed other than by the disk: {error}"
                ));
            }
            None
        }
    }
}

/// Checks that the repository holds what was acknowledged, and that the records whose
/// answer was lost hold a value that was sent. Returns `false` if the disk failed.
///
/// Every acknowledged object must be known to the store (`has`, from its index in memory);
/// the bytes are read back for the newest of them, and for all of them in the last check,
/// so that reading does not take the time of the trial.
async fn check(local: &Local<SimEnv>, record: &Shared) -> bool {
    let (mut objects, keys, last): (Vec<(u64, Hash)>, Vec<Vec<u8>>, bool) = {
        let record = lock(record);
        (
            record.objects.iter().map(|(&id, &n)| (n, id)).collect(),
            record.sent.keys().cloned().collect(),
            record.phase == Phase::Finishing,
        )
    };
    // The newest first.
    objects.sort_unstable_by(|a, b| b.cmp(a));
    let read = if last { objects.len() } else { 2 * CLIENTS };
    for (i, (n, id)) in objects.into_iter().enumerate() {
        let (ty, _, bytes) = object(n);
        let ns = space(n);
        let got = if i < read {
            match local.get_in(&ns, id).await {
                Ok(Some(found)) if found.ty == ty && found.bytes == bytes => Ok(true),
                Ok(Some(found)) => Err(format!("a {:?} of {} bytes", found.ty, found.bytes.len())),
                Ok(None) => Ok(false),
                Err(error) if by_the_disk(&error) => return false,
                Err(error) => Err(error.to_string()),
            }
        } else {
            Ok(true)
        };
        match (got, local.has_in(&ns, id).await) {
            (Ok(true), Ok(true)) => {}
            (_, Err(error)) if by_the_disk(&error) => return false,
            (got, has) => lock(record).violation(format!(
                "after opening: acknowledged object {n} in {ns}: got {got:?}, has {has:?}"
            )),
        }
        // An object of a region is in its region alone.
        if !ns.is_public() {
            match local.has(id).await {
                Ok(false) => {}
                Err(error) if by_the_disk(&error) => return false,
                other => lock(record).violation(format!(
                    "after opening: object {n} of {ns} is public too: {other:?}"
                )),
            }
        }
    }
    for key in keys {
        let acknowledged = lock(record).acknowledged_record(&key);
        match local.record(&key).await {
            Ok(Some(value)) if key.starts_with(LINK.as_bytes()) => {
                // A link names an object that must be there, whole.
                if !check_link(local, record, &key, &value).await {
                    return false;
                }
                lock(record).acknowledge_record(&key, &value, "after opening");
            }
            Ok(Some(value)) => lock(record).acknowledge_record(&key, &value, "after opening"),
            Ok(None) if acknowledged.is_some() => lock(record).violation(format!(
                "after opening: acknowledged record {:?} is lost",
                key.escape_ascii().to_string()
            )),
            Ok(None) => {}
            Err(error) if by_the_disk(&error) => return false,
            Err(error) => lock(record).violation(format!("after opening: a read failed: {error}")),
        }
    }
    let mut record = lock(record);
    record.stats.checks += 1;
    if record.phase == Phase::Finishing {
        record.phase = Phase::Checked;
    }
    true
}

/// Checks that the link `key`, which holds `value`, names an object that is there whole.
/// Returns `false` if the disk failed.
async fn check_link(local: &Local<SimEnv>, record: &Shared, key: &[u8], value: &[u8]) -> bool {
    let n = std::str::from_utf8(&key[LINK.len()..])
        .ok()
        .and_then(|n| n.parse::<u64>().ok());
    let Some(n) = n else {
        lock(record).violation(format!("a link of a key that is no number: {key:?}"));
        return true;
    };
    let (ty, id, bytes) = object(n);
    if value != id.as_bytes() {
        lock(record).violation(format!("the link to object {n} holds {value:?}"));
        return true;
    }
    match local.get_in(&space(n), id).await {
        Ok(Some(found)) if found == (Stored { ty, bytes }) => {
            lock(record).stats.links += 1;
            true
        }
        Err(error) if by_the_disk(&error) => false,
        other => {
            lock(record).violation(format!(
                "after opening: the link to object {n} is there, its object is not: {other:?}"
            ));
            true
        }
    }
}

/// A client: puts, gets, sets and reads, one at a time, until a call fails.
async fn run_client(local: Local<SimEnv>, record: Shared, rng: Arc<Mutex<SimRng>>) {
    loop {
        let (roll, draw) = {
            let mut rng = lock_rng(&rng);
            (rng.below(100), rng.next_u64())
        };
        let go = match roll {
            0..=34 => {
                let n = {
                    let mut record = lock(&record);
                    record.next_object += 1;
                    record.next_object - 1
                };
                put(&local, &record, n).await
            }
            35..=44 => {
                let n = lock(&record).recent(draw);
                put(&local, &record, n).await
            }
            45..=54 => {
                let n = lock(&record).recent(draw);
                get(&local, &record, n).await
            }
            55..=64 if lock(&record).setup == Setup::Deferred => {
                let n = {
                    let mut record = lock(&record);
                    record.next_object += 1;
                    record.next_object - 1
                };
                put_and_link(&local, &record, n).await
            }
            55..=84 => set(&local, &record, draw).await,
            _ => read(&local, &record, draw % KEYS).await,
        };
        if !go {
            return;
        }
    }
}

fn lock_rng(rng: &Mutex<SimRng>) -> MutexGuard<'_, SimRng> {
    rng.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Notes a failed call: one of the disk ends the client, any other breaks a promise.
fn failed(record: &Shared, what: &str, error: &StoreError) -> bool {
    let mut record = lock(record);
    record.stats.failed_calls += 1;
    if !by_the_disk(error) {
        record.violation(format!("{what}: {error}"));
    }
    false
}

async fn put(local: &Local<SimEnv>, record: &Shared, n: u64) -> bool {
    let (ty, id, bytes) = object(n);
    let ns = space(n);
    match local.put_in(&ns, ty, id, bytes).await {
        Ok(_) => {
            let mut record = lock(record);
            record.stats.objects += 1;
            record.stats.region_objects += usize::from(ns.region().is_some());
            record.stats.bubble_objects += usize::from(ns.bubble().is_some());
            record.note_object(n);
            true
        }
        Err(error) => failed(record, &format!("put of object {n}"), &error),
    }
}

/// Puts object `n`, then sets the link that names it.
async fn put_and_link(local: &Local<SimEnv>, record: &Shared, n: u64) -> bool {
    if !put(local, record, n).await {
        return false;
    }
    let (key, value) = (link(n), object(n).1.as_bytes().to_vec());
    lock(record)
        .sent
        .entry(key.clone())
        .or_default()
        .insert(value.clone());
    match local.set_record(key.clone(), value.clone()).await {
        Ok(_) => {
            let mut record = lock(record);
            record.stats.records += 1;
            record.note_record(&key, &value, "a link answered");
            true
        }
        Err(error) => failed(record, "set of a link", &error),
    }
}

async fn get(local: &Local<SimEnv>, record: &Shared, n: u64) -> bool {
    let (ty, id, bytes) = object(n);
    let must = {
        let record = lock(record);
        record.objects.contains_key(&id) || record.held_objects.contains(&id)
    };
    match local.get_in(&space(n), id).await {
        Ok(Some(found)) if found == (Stored { ty, bytes }) => {
            lock(record).note_object(n);
            true
        }
        Ok(None) if !must => true,
        Ok(other) => {
            let what = format!("get of object {n}, acknowledged: {must}: {other:?}");
            lock(record).violation(what);
            false
        }
        Err(error) => failed(record, &format!("get of object {n}"), &error),
    }
}

/// Sets a record, to the usual value of its key most of the time.
async fn set(local: &Local<SimEnv>, record: &Shared, draw: u64) -> bool {
    let k = draw % KEYS;
    let other = (draw >> 8).is_multiple_of(6).then_some((draw >> 16) & 3);
    let (key, value) = (key(k), value(k, other));
    lock(record)
        .sent
        .entry(key.clone())
        .or_default()
        .insert(value.clone());
    match local.set_record(key.clone(), value.clone()).await {
        Ok(answer) => {
            let mut record = lock(record);
            record.stats.records += 1;
            let how = match answer {
                SetOnce::Stored => "a set answered stored",
                SetOnce::Same => "a set answered the same",
            };
            record.note_record(&key, &value, how);
            true
        }
        Err(StoreError::RecordConflict { key: at, existing }) => {
            let mut record = lock(record);
            record.stats.conflicts += 1;
            if at != key || existing == value {
                let what = format!("a set of {key:?} answered a conflict on {at:?}, {existing:?}");
                record.violation(what);
            }
            record.note_record(&key, &existing, "a set answered a conflict");
            true
        }
        Err(error) => failed(record, "set of a record", &error),
    }
}

async fn read(local: &Local<SimEnv>, record: &Shared, k: u64) -> bool {
    let key = key(k);
    let acknowledged = lock(record).shown_record(&key);
    match local.record(&key).await {
        Ok(found) => {
            let mut record = lock(record);
            record.stats.reads += 1;
            match found {
                Some(value) => record.note_record(&key, &value, "a read"),
                None if acknowledged.is_some() => {
                    record.violation(format!("a read of {key:?} found nothing, acknowledged"));
                }
                None => {}
            }
            true
        }
        Err(error) => failed(record, "read of a record", &error),
    }
}

/// The first of `seeds` whose trial, with the deliberate bug `bug` if any, finds a broken
/// promise, and the promise.
pub(crate) fn first_violation(seeds: u64, bug: Option<Bug>) -> Option<(u64, String)> {
    first_violation_in(Setup::Durable, seeds, bug)
}

/// The first of `seeds` whose trial in `setup`, with the deliberate bug `bug` if any, finds
/// a broken promise, and the promise.
pub(crate) fn first_violation_in(
    setup: Setup,
    seeds: u64,
    bug: Option<Bug>,
) -> Option<(u64, String)> {
    (0..seeds).find_map(|seed| {
        let outcome = trial_in(setup, seed, bug);
        outcome.violations.into_iter().next().map(|why| (seed, why))
    })
}
