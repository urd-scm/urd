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
//! `URD_LOCAL_DIR_SYNC` says what a sync of a directory makes durable on the simulated
//! disk: `journal` (the default) or `own` (see [`DirSync`]).

#![allow(dead_code, reason = "each test crate uses a part of the harness")]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use tokio::task::JoinSet;
use urd_env::sim::{CrashMode, DirSync, DiskFaults, Sim, SimBuilder, SimEnv, SimRng, Trace};
use urd_local::{Bug, CallError, Local, OpenError, Options};
use urd_meta::MetaError;
use urd_store::{MemObjects, ObjectBackend, SetOnce, StoreError, Stored};
use urd_types::Hash;
use urd_types::object::ObjectType;

/// The host that runs the repository.
pub(crate) const HOST: &str = "repo";
/// The simulated time the nemesis acts, before the final check.
pub(crate) const DURATION: Duration = Duration::from_secs(1);
/// The clients: tasks of the host, each one call at a time.
const CLIENTS: usize = 6;
/// The keys of the records: few, so that clients set the same ones.
const KEYS: u64 = 12;
/// Small segments, so that the store of objects starts new ones often.
const SEGMENT_SIZE: u64 = 16 << 10;
/// How many of the newest objects count as recent.
const RECENT: u64 = 24;

fn dir() -> PathBuf {
    PathBuf::from("/repo")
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
    pub(crate) records: usize,
    pub(crate) conflicts: usize,
    pub(crate) reads: usize,
    pub(crate) failed_calls: usize,
    pub(crate) checks: usize,
    pub(crate) failed_opens: usize,
    /// Openings for reading, each checked.
    pub(crate) reading_opens: usize,
    pub(crate) power_cuts: usize,
    pub(crate) restarts: usize,
    pub(crate) disk_faults: usize,
}

impl std::ops::AddAssign<&Stats> for Stats {
    fn add_assign(&mut self, other: &Stats) {
        self.objects += other.objects;
        self.records += other.records;
        self.conflicts += other.conflicts;
        self.reads += other.reads;
        self.failed_calls += other.failed_calls;
        self.checks += other.checks;
        self.failed_opens += other.failed_opens;
        self.reading_opens += other.reading_opens;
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
    violations: Vec<String>,
    stats: Stats,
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

    /// The number of a recent object, from `draw`.
    fn recent(&self, draw: u64) -> u64 {
        let recent = RECENT.min(self.next_object).max(1);
        self.next_object.saturating_sub(1 + draw % recent)
    }

    /// Notes that object `n` is acknowledged.
    fn acknowledge_object(&mut self, n: u64) {
        let (ty, id, bytes) = object(n);
        if self.objects.insert(id, n).is_none()
            && let Err(error) = now(self.model.put(ty, id, bytes))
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
}

/// Whether a call failed because the disk did, or because its store stopped after the disk
/// did: what the nemesis causes, and the end of a client.
fn by_the_disk(error: &StoreError) -> bool {
    let StoreError::Failed(cause) = error else {
        return false;
    };
    match cause.downcast_ref::<CallError>() {
        Some(CallError::Objects(error)) => matches!(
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
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_hours(1))
        .dir_sync(dir_sync())
        .build();
    let record = Shared::default();
    let rng = Arc::new(Mutex::new(sim.rng("clients")));
    let mut options = Options::default().with_segment_size(SEGMENT_SIZE);
    if let Some(bug) = bug {
        options = options.with_bug(bug);
    }
    let (host_record, host_rng) = (record.clone(), rng.clone());
    sim.host(HOST, move |env| {
        run_host(env, options.clone(), host_record.clone(), host_rng.clone())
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
fn nemesis(sim: &mut Sim<'_>, stats: &mut Stats) {
    let mut rng = sim.rng("nemesis");
    let mut faults = healthy();
    sim.set_disk_faults(HOST, faults.clone()).unwrap();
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
            9 => {
                faults.capacity = Some(used(sim) + rng.below(64 << 10));
                sim.set_disk_faults(HOST, faults.clone()).unwrap();
                stats.disk_faults += 1;
            }
            10..=14 => {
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
/// waits for the repository to open again and be checked.
fn finish(sim: &mut Sim<'_>, record: &Shared) {
    lock(record).phase = Phase::Finishing;
    sim.set_disk_faults(HOST, healthy()).unwrap();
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

/// The software of the host, at each boot: opens the repository (makes it the first
/// time), checks it, runs the clients until one fails, closes it, and again.
async fn run_host(
    env: SimEnv,
    options: Options,
    record: Shared,
    rng: Arc<Mutex<SimRng>>,
) -> std::io::Result<()> {
    // What a command that only reads finds first at the last boot, which follows a power
    // cut: everything acknowledged, the repository repaired first. At the last boot only,
    // so that the clients keep their share of the trial's time. Its check stands for the
    // first opening for writing after it, of the same disk: nothing was written between.
    // Tried even if no making was answered: the answer may be what the power cut took.
    let mut checked = false;
    let reading = lock(&record).phase == Phase::Finishing;
    if reading && let Some(local) = open_reading(&env, &options, &record).await {
        checked = check(&local, &record).await;
        let _ = local.close().await;
    }
    loop {
        let Some(local) = open_or_make(&env, &options, &record).await else {
            checked = false;
            tokio::time::sleep(Duration::from_millis(5)).await;
            continue;
        };
        let checked = std::mem::take(&mut checked) || check(&local, &record).await;
        if checked && lock(&record).phase == Phase::Chaos {
            let mut clients = JoinSet::new();
            for _ in 0..CLIENTS {
                clients.spawn(run_client(local.clone(), record.clone(), rng.clone()));
            }
            // A client returns once a call failed.
            let _ = clients.join_next().await;
            clients.shutdown().await;
        }
        let _ = local.close().await;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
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
        let got = if i < read {
            match local.get(id).await {
                Ok(Some(found)) if found.ty == ty && found.bytes == bytes => Ok(true),
                Ok(Some(found)) => Err(format!("a {:?} of {} bytes", found.ty, found.bytes.len())),
                Ok(None) => Ok(false),
                Err(error) if by_the_disk(&error) => return false,
                Err(error) => Err(error.to_string()),
            }
        } else {
            Ok(true)
        };
        match (got, local.has(id).await) {
            (Ok(true), Ok(true)) => {}
            (_, Err(error)) if by_the_disk(&error) => return false,
            (got, has) => lock(record).violation(format!(
                "after opening: acknowledged object {n}: got {got:?}, has {has:?}"
            )),
        }
    }
    for key in keys {
        let acknowledged = lock(record).acknowledged_record(&key);
        match local.record(&key).await {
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
    match local.put(ty, id, bytes).await {
        Ok(_) => {
            let mut record = lock(record);
            record.stats.objects += 1;
            record.acknowledge_object(n);
            true
        }
        Err(error) => failed(record, &format!("put of object {n}"), &error),
    }
}

async fn get(local: &Local<SimEnv>, record: &Shared, n: u64) -> bool {
    let (ty, id, bytes) = object(n);
    let must = lock(record).objects.contains_key(&id);
    match local.get(id).await {
        Ok(Some(found)) if found == (Stored { ty, bytes }) => {
            lock(record).acknowledge_object(n);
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
            record.acknowledge_record(&key, &value, how);
            true
        }
        Err(StoreError::RecordConflict { key: at, existing }) => {
            let mut record = lock(record);
            record.stats.conflicts += 1;
            if at != key || existing == value {
                let what = format!("a set of {key:?} answered a conflict on {at:?}, {existing:?}");
                record.violation(what);
            }
            record.acknowledge_record(&key, &existing, "a set answered a conflict");
            true
        }
        Err(error) => failed(record, "set of a record", &error),
    }
}

async fn read(local: &Local<SimEnv>, record: &Shared, k: u64) -> bool {
    let key = key(k);
    let acknowledged = lock(record).acknowledged_record(&key);
    match local.record(&key).await {
        Ok(found) => {
            let mut record = lock(record);
            record.stats.reads += 1;
            match found {
                Some(value) => record.acknowledge_record(&key, &value, "a read"),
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
    (0..seeds).find_map(|seed| {
        let outcome = trial_of(seed, bug);
        outcome.violations.into_iter().next().map(|why| (seed, why))
    })
}
