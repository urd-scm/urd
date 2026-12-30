//! The trial: a host runs the disk store under concurrent clients, while a seeded nemesis
//! cuts its power (in both crash modes), restarts it, makes its disk fail and fills it.
//!
//! Every transaction writes a marker key of its own, so that the state tells whether it was
//! applied, and at which revision: the marker's version. What the clients were answered and
//! what they read is kept outside the simulated disk. After every reopen of the store, and
//! at the end, the full state is checked against it:
//!
//! - every transaction answered `Committed` is applied, at the revision it was answered;
//! - no transaction answered `Conflict` is applied;
//! - the revisions of the applied transactions are 1, 2, 3... with no gap and no repeat;
//! - replaying the applied transactions in that order on the store in memory, every one
//!   commits (its conditions held) at its revision, and the result is the state, entry for
//!   entry: so a transaction without an answer is applied entirely or not at all;
//! - what one reopen found applied, every later one finds, at the same revision.
//!
//! And every read is checked: it is at least as recent as every commit answered before it
//! began, and every entry it saw was written by a transaction that the end finds applied at
//! the entry's version.
//!
//! **The setup that defers durability** ([`Setup::Deferred`]) opens the store to defer, and
//! runs beside the clients a task that makes a barrier at moments the seed chooses; a
//! session ends after a time the seed chooses too, with a close. A barrier or a close that
//! answers covers every transaction answered before it in its session. Its model is the
//! state at the last barrier, or at the one in flight:
//!
//! - every transaction answered `Committed` and covered is applied, at its revision;
//! - at the first reopen after a session, a transaction it answered `Committed` at a
//!   revision up to the state's is applied at that revision, and one at a later revision is
//!   not: the state is all of the session up to a point, never a part;
//! - a read is at least as recent as every commit answered before it began in its session,
//!   and what it saw at a revision that the next reopen holds was written by the transaction
//!   the reopen finds there.

#![allow(dead_code, reason = "each test crate uses a part of the harness")]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::collections::BTreeMap;
use std::future::Future;
use std::ops::Bound;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use tokio::task::JoinSet;
use urd_env::sim::{CrashMode, DirSync, DiskFaults, Sim, SimBuilder, SimEnv, SimRng, Trace};
use urd_meta::{
    Bug, Cond, Entry, Key, KeyRange, LOCAL_FILE, LocalMeta, LocalOptions, MemMeta, MetaBackend,
    MetaError, Outcome, Read, Txn, Write,
};

/// The host that runs the store.
pub(crate) const HOST: &str = "store";
/// The simulated time of one trial, before the final check.
pub(crate) const DURATION: Duration = Duration::from_secs(1);
/// The clients: tasks of the host, each one transaction or read at a time.
const CLIENTS: usize = 4;
/// The keys the transactions fight over.
const KEYS: [&[u8]; 4] = [b"k/a", b"k/b", b"k/c", b"k/d"];
/// The prefix of the log the transactions append to.
const LOG: &[u8] = b"l/";
/// The prefix of the markers.
const MARKS: &[u8] = b"m/";

fn dir() -> PathBuf {
    PathBuf::from("/data")
}

/// How the store is run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Setup {
    /// Every transaction answered once durable, as the store's default.
    Durable,
    /// The store defers durability to barriers, made at moments the seed chooses, and to
    /// closes after sessions of a drawn time.
    Deferred,
}

/// The longest a task of the deferred setup waits before its next barrier.
const BARRIER_EVERY: Duration = Duration::from_millis(40);
/// The least and the most time a session of the deferred setup lasts, before its close.
const SESSION: (Duration, Duration) = (Duration::from_millis(10), Duration::from_millis(200));

/// What a trial found.
#[derive(Debug)]
pub(crate) struct TrialOutcome {
    /// The first broken promise, if any.
    pub(crate) violation: Option<String>,
    pub(crate) trace: Trace,
    pub(crate) simulated: Duration,
    pub(crate) stats: Stats,
}

/// What happened in a trial, to tell that it did something.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stats {
    pub(crate) committed: usize,
    pub(crate) conflicts: usize,
    pub(crate) failed: usize,
    pub(crate) unanswered: usize,
    pub(crate) reads: usize,
    pub(crate) reopens: usize,
    pub(crate) power_cuts: usize,
    pub(crate) restarts: usize,
    pub(crate) disk_faults: usize,
    /// In the deferred setup: the barriers that answered, and the closes.
    pub(crate) barriers: usize,
    pub(crate) closes: usize,
}

/// The answer to one transaction.
#[derive(Clone, Debug)]
enum Answer {
    Committed(u64),
    Conflict,
    Failed(String),
}

/// What one read saw.
#[derive(Debug)]
struct Seen {
    /// The session it was made in: the number of the reopen before it.
    session: usize,
    /// The largest revision answered `Committed` before the read began.
    at_least: u64,
    revision: u64,
    /// Each entry: its key, its version, and the transaction that wrote its value.
    entries: Vec<(Key, u64, u64)>,
}

/// The full state, as a reopen of the store found it.
#[derive(Debug)]
struct Snapshot {
    /// How many answers were known when it was taken.
    answered: usize,
    state: Read<Vec<(Key, Entry)>>,
}

/// Everything the trial keeps outside the simulated disk, in the order it happened.
#[derive(Debug)]
struct Record {
    setup: Setup,
    next_id: u64,
    txns: BTreeMap<u64, Txn>,
    /// Each answer, with the session it was given in.
    answers: Vec<(u64, Answer, usize)>,
    /// In the deferred setup: by session, how many of the first answers a barrier or a
    /// close of that session made durable. Every answer in the durable setup.
    covered: BTreeMap<usize, usize>,
    largest_answered: u64,
    reads: Vec<Seen>,
    snapshots: Vec<Snapshot>,
    /// Opens that failed other than by the disk failing.
    broken_opens: Vec<String>,
    barriers: usize,
    closes: usize,
}

impl Record {
    fn new(setup: Setup) -> Self {
        Self {
            setup,
            next_id: 0,
            txns: BTreeMap::new(),
            answers: Vec::new(),
            covered: BTreeMap::new(),
            largest_answered: 0,
            reads: Vec::new(),
            snapshots: Vec::new(),
            broken_opens: Vec::new(),
            barriers: 0,
            closes: 0,
        }
    }

    /// The session under way: the number of the last reopen.
    fn session(&self) -> usize {
        self.snapshots.len().saturating_sub(1)
    }

    /// Whether the answer at `index` is durable: in the durable setup, every one; in the
    /// deferred setup, one that a barrier or a close of its session covered.
    fn covered(&self, index: usize) -> bool {
        let session = self.answers[index].2;
        self.setup == Setup::Durable || self.covered.get(&session).is_some_and(|&n| index < n)
    }

    /// Notes that a barrier or a close of the session `session`, called once `answered`
    /// answers were known, answered.
    fn cover(&mut self, session: usize, answered: usize) {
        let covered = self.covered.entry(session).or_default();
        *covered = (*covered).max(answered);
    }
}

type Shared = Arc<Mutex<Record>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs the trial of `seed`.
pub(crate) fn trial(seed: u64) -> TrialOutcome {
    trial_of(seed, None)
}

/// What a sync of a directory makes durable on the simulated disk, as `URD_META_DIR_SYNC`
/// says: `journal` (the default) for one ordered journal, `own` for each directory on its
/// own, as `Fs::sync_dir` promises (see [`DirSync`]).
pub(crate) fn dir_sync() -> DirSync {
    let mode = std::env::var("URD_META_DIR_SYNC").unwrap_or_default();
    assert!(
        matches!(mode.as_str(), "" | "journal" | "own"),
        "URD_META_DIR_SYNC={mode}: `journal` (the default) or `own`"
    );
    if mode == "own" {
        DirSync::Own
    } else {
        DirSync::Journal
    }
}

/// Runs the trial of `seed` on the store, or on the store with the deliberate bug `bug`.
pub(crate) fn trial_of(seed: u64, bug: Option<Bug>) -> TrialOutcome {
    trial_in(Setup::Durable, seed, bug)
}

/// Runs the trial of `seed` in `setup`, on the store, or on the store with the deliberate
/// bug `bug`.
pub(crate) fn trial_in(setup: Setup, seed: u64, bug: Option<Bug>) -> TrialOutcome {
    let mut sim = SimBuilder::new(seed).dir_sync(dir_sync()).build();
    let record = Arc::new(Mutex::new(Record::new(setup)));
    let rng = Arc::new(Mutex::new(sim.rng("clients")));
    let barriers = Arc::new(Mutex::new(sim.rng("barriers")));
    let (host_record, host_rng) = (record.clone(), rng.clone());
    sim.host(HOST, move |env| {
        let rngs = (host_rng.clone(), barriers.clone());
        run_host(env, setup, bug, host_record.clone(), rngs)
    })
    .unwrap();
    let mut stats = Stats::default();
    nemesis(&mut sim, &mut stats);
    let end = final_reopen(&mut sim, &record);
    let simulated = sim.elapsed();
    let trace = sim.trace();
    let record = lock(&record);
    let violation = end.err().or_else(|| check(&record, &mut stats).err());
    TrialOutcome {
        violation,
        trace,
        simulated,
        stats,
    }
}

/// Cuts the power, restarts, and makes the disk fail and fill, at moments of the seed, for
/// [`DURATION`].
fn nemesis(sim: &mut Sim<'_>, stats: &mut Stats) {
    let mut rng = sim.rng("nemesis");
    let mut faults = DiskFaults::default();
    let file = dir().join(LOCAL_FILE);
    while sim.elapsed() < DURATION {
        let pause = rng.duration(Duration::from_millis(1), Duration::from_millis(40));
        sim.run_for(pause).unwrap();
        match rng.below(20) {
            0..=3 => {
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
            4 | 5 => {
                sim.restart(HOST).unwrap();
                stats.restarts += 1;
            }
            6..=9 => {
                let p = [0.005, 0.02, 0.1][rng.index(3)];
                match rng.below(3) {
                    0 => faults.read_error = p,
                    1 => faults.write_error = p,
                    _ => faults.sync_error = p,
                }
                sim.set_disk_faults(HOST, faults.clone()).unwrap();
                stats.disk_faults += 1;
            }
            10 | 11 => {
                let used = sim.read_file(HOST, &file).unwrap().map_or(0, |f| f.len());
                let room = rng.below(64 << 10);
                faults.capacity = Some(u64::try_from(used).unwrap() + room);
                sim.set_disk_faults(HOST, faults.clone()).unwrap();
                stats.disk_faults += 1;
            }
            12..=15 => {
                faults = DiskFaults {
                    crash_mode: faults.crash_mode,
                    ..DiskFaults::default()
                };
                sim.set_disk_faults(HOST, faults.clone()).unwrap();
            }
            _ => {}
        }
    }
}

/// Heals the disk, cuts the power one last time so that nothing more is answered, and waits
/// for the store to open again: the snapshot it takes is the final state.
fn final_reopen(sim: &mut Sim<'_>, record: &Shared) -> Result<(), String> {
    sim.set_disk_faults(HOST, DiskFaults::default()).unwrap();
    sim.crash(HOST).unwrap();
    let before = lock(record).snapshots.len();
    sim.restart(HOST).unwrap();
    let deadline = sim.elapsed() + Duration::from_secs(10);
    while lock(record).snapshots.len() == before {
        if sim.elapsed() > deadline {
            let record = lock(record);
            return Err(format!(
                "the store never opened again on a healthy disk: {:?}",
                record.broken_opens.last()
            ));
        }
        sim.step().unwrap();
    }
    Ok(())
}

/// The generators of the host: the clients', and the deferred setup's barriers and sessions.
type Rngs = (Arc<Mutex<SimRng>>, Arc<Mutex<SimRng>>);

/// The software of the host, at each boot: opens the store, takes a snapshot, runs the
/// clients until the store fails, and opens it again. In the deferred setup, a task makes
/// barriers beside the clients, and the session ends with a close after a drawn time.
async fn run_host(
    env: SimEnv,
    setup: Setup,
    bug: Option<Bug>,
    record: Shared,
    (rng, barrier_rng): Rngs,
) -> std::io::Result<()> {
    loop {
        let options = LocalOptions {
            defer: setup == Setup::Deferred,
            ..LocalOptions::default()
        };
        let opened = match bug {
            None => LocalMeta::open(env.clone(), &dir(), options).await,
            Some(bug) => LocalMeta::open_with_bug(env.clone(), &dir(), options, bug).await,
        };
        let meta = match opened {
            Ok(meta) => meta,
            Err(error) => {
                if !matches!(error, MetaError::Io(_)) {
                    lock(&record).broken_opens.push(error.to_string());
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
                continue;
            }
        };
        let Ok(state) = meta.scan(KeyRange::all(), usize::MAX).await else {
            let _ = meta.close().await;
            continue;
        };
        {
            let mut record = lock(&record);
            let answered = record.answers.len();
            // A reopen shows what is durable: no read after it is older.
            record.largest_answered = state.revision;
            record.snapshots.push(Snapshot { answered, state });
        }
        let stop = Arc::new(AtomicBool::new(false));
        let mut clients = JoinSet::new();
        for _ in 0..CLIENTS {
            let client = run_client(meta.clone(), record.clone(), rng.clone(), stop.clone());
            clients.spawn(client);
        }
        if setup == Setup::Durable {
            while clients.join_next().await.is_some() {}
            // Every client stopped on an error: the store is poisoned, and closing it
            // touches no file.
            let _ = meta.close().await;
            tokio::time::sleep(Duration::from_millis(1)).await;
            continue;
        }
        clients.spawn(make_barriers(
            meta.clone(),
            record.clone(),
            barrier_rng.clone(),
            stop.clone(),
        ));
        let session = lock(&barrier_rng).duration(SESSION.0, SESSION.1);
        tokio::select! {
            biased;
            _ = clients.join_next() => {}
            () = tokio::time::sleep(session) => {}
        }
        stop.store(true, Ordering::SeqCst);
        while clients.join_next().await.is_some() {}
        let (session, answered) = {
            let record = lock(&record);
            (record.session(), record.answers.len())
        };
        if meta.close().await.is_ok() {
            let mut record = lock(&record);
            record.cover(session, answered);
            record.closes += 1;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Makes a barrier at moments of `rng`, until the store fails or `stop` is set; a barrier
/// that answers covers every answer known when it was called.
async fn make_barriers(
    meta: LocalMeta<SimEnv>,
    record: Shared,
    rng: Arc<Mutex<SimRng>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::SeqCst) {
        let pause = lock(&rng).duration(Duration::from_millis(1), BARRIER_EVERY);
        tokio::time::sleep(pause).await;
        let (session, answered) = {
            let record = lock(&record);
            (record.session(), record.answers.len())
        };
        if meta.barrier().await.is_err() {
            return;
        }
        let mut record = lock(&record);
        record.cover(session, answered);
        record.barriers += 1;
    }
}

/// A client: transactions and reads, one at a time, until the store fails or `stop` is set.
async fn run_client(
    meta: LocalMeta<SimEnv>,
    record: Shared,
    rng: Arc<Mutex<SimRng>>,
    stop: Arc<AtomicBool>,
) {
    let deferred = lock(&record).setup == Setup::Deferred;
    while !stop.load(Ordering::SeqCst) {
        if deferred {
            // Held back, a transaction takes no time of the disk: without a pause, the
            // clients would make hundreds of thousands in a trial.
            let pause = lock(&rng).duration(Duration::from_micros(200), Duration::from_millis(2));
            tokio::time::sleep(pause).await;
        }
        let roll = lock(&rng).below(100);
        let key = KEYS[lock(&rng).index(KEYS.len())];
        let result = match roll {
            0..=9 => read_all(&meta, &record).await,
            10..=44 => {
                // Compare and set: read the key, then write it if nobody did since.
                let Ok(seen) = read_key(&meta, &record, key).await else {
                    return;
                };
                let cond = match seen {
                    Some(version) => Cond::VersionEq(key.to_vec(), version),
                    None => Cond::Absent(key.to_vec()),
                };
                submit(&meta, &record, &rng, vec![cond], |value| {
                    vec![Write::Put(key.to_vec(), value)]
                })
                .await
            }
            45..=59 => {
                // Claim the key if it is free.
                submit(
                    &meta,
                    &record,
                    &rng,
                    vec![Cond::Absent(key.to_vec())],
                    |value| vec![Write::Put(key.to_vec(), value)],
                )
                .await
            }
            60..=69 => {
                // Remove the key as it was read.
                let Ok(seen) = read_key(&meta, &record, key).await else {
                    return;
                };
                let conds = seen
                    .into_iter()
                    .map(|version| Cond::VersionEq(key.to_vec(), version))
                    .collect();
                submit(&meta, &record, &rng, conds, |_| {
                    vec![Write::Delete(key.to_vec())]
                })
                .await
            }
            70..=84 => {
                // Blind writes, and an entry of the log.
                let other = KEYS[(KEYS.iter().position(|k| *k == key).unwrap() + 1) % KEYS.len()];
                submit(&meta, &record, &rng, Vec::new(), |value| {
                    vec![
                        Write::Put(key.to_vec(), value.clone()),
                        Write::Delete(other.to_vec()),
                        Write::Append {
                            prefix: LOG.to_vec(),
                            value,
                        },
                    ]
                })
                .await
            }
            _ => {
                // Trim the oldest entries of the log.
                let Ok(oldest) = meta.scan(KeyRange::prefix(LOG), 2).await else {
                    return;
                };
                note_read(&record, 0, &oldest);
                let conds = oldest
                    .value
                    .iter()
                    .map(|(key, entry)| Cond::VersionEq(key.clone(), entry.version))
                    .collect();
                let deletes = oldest
                    .value
                    .iter()
                    .map(|(key, _)| Write::Delete(key.clone()))
                    .collect::<Vec<_>>();
                submit(&meta, &record, &rng, conds, |_| deletes).await
            }
        };
        if result.is_err() {
            return;
        }
    }
}

/// Submits a transaction of `conds`, the writes `writes` makes of the value to write, and
/// the marker; records it and its answer. Fails if the store did.
async fn submit(
    meta: &LocalMeta<SimEnv>,
    record: &Shared,
    rng: &Mutex<SimRng>,
    conds: Vec<Cond>,
    writes: impl FnOnce(Vec<u8>) -> Vec<Write>,
) -> Result<(), MetaError> {
    let id = {
        let mut record = lock(record);
        record.next_id += 1;
        record.next_id
    };
    let value = value_of(id, &mut lock(rng));
    let mut all = writes(value.clone());
    all.push(Write::Put(marker(id), value));
    let txn = Txn::new(conds, all);
    lock(record).txns.insert(id, txn.clone());
    let result = meta.txn(txn).await;
    let mut record = lock(record);
    let session = record.session();
    let answer = match &result {
        Ok(Outcome::Committed { revision }) => {
            record.largest_answered = record.largest_answered.max(*revision);
            Answer::Committed(*revision)
        }
        Ok(Outcome::Conflict { .. }) => Answer::Conflict,
        Err(error) => Answer::Failed(error.to_string()),
    };
    record.answers.push((id, answer, session));
    result.map(drop)
}

/// The value transaction `id` writes: its id, then some bytes, rarely many.
fn value_of(id: u64, rng: &mut SimRng) -> Vec<u8> {
    let len = if rng.chance(0.05) {
        2000 + rng.below(3000)
    } else {
        rng.below(40)
    };
    let mut value = id.to_be_bytes().to_vec();
    value.resize(8 + usize::try_from(len).unwrap(), 0x5A);
    value
}

fn marker(id: u64) -> Key {
    let mut key = MARKS.to_vec();
    key.extend_from_slice(&id.to_be_bytes());
    key
}

/// The transaction that wrote `entry`, as its value says.
fn writer(entry: &Entry) -> Option<u64> {
    Some(u64::from_be_bytes(entry.value.get(..8)?.try_into().ok()?))
}

async fn read_key(
    meta: &LocalMeta<SimEnv>,
    record: &Shared,
    key: &[u8],
) -> Result<Option<u64>, MetaError> {
    let at_least = lock(record).largest_answered;
    let read = meta.get(key).await?;
    let seen = Read {
        revision: read.revision,
        value: read
            .value
            .iter()
            .map(|entry| (key.to_vec(), entry.clone()))
            .collect(),
    };
    note_read(record, at_least, &seen);
    Ok(read.value.map(|entry| entry.version))
}

/// Scans the keys and the log: everything but the markers, which only grow.
async fn read_all(meta: &LocalMeta<SimEnv>, record: &Shared) -> Result<(), MetaError> {
    let at_least = lock(record).largest_answered;
    let read = meta
        .scan(
            KeyRange::new(Bound::Unbounded, Bound::Excluded(MARKS.to_vec())),
            usize::MAX,
        )
        .await?;
    note_read(record, at_least, &read);
    Ok(())
}

fn note_read(record: &Shared, at_least: u64, read: &Read<Vec<(Key, Entry)>>) {
    let entries = read
        .value
        .iter()
        .map(|(key, entry)| (key.clone(), entry.version, writer(entry).unwrap_or(0)))
        .collect();
    let mut record = lock(record);
    let session = record.session();
    record.reads.push(Seen {
        session,
        at_least,
        revision: read.revision,
        entries,
    });
}

/// Polls a future that is ready at once: those of the store in memory.
fn now<F: Future>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("the store in memory answers at once"),
    }
}

/// Checks every snapshot and every read against what was answered. Counts the answers.
fn check(record: &Record, stats: &mut Stats) -> Result<(), String> {
    if let Some(why) = record.broken_opens.first() {
        return Err(format!("an open failed other than by the disk: {why}"));
    }
    let mut earlier: BTreeMap<u64, u64> = BTreeMap::new();
    let mut found = Vec::new();
    for (i, snapshot) in record.snapshots.iter().enumerate() {
        let applied = check_snapshot(record, i, snapshot)
            .map_err(|why| format!("reopen {i} at revision {}: {why}", snapshot.state.revision))?;
        for (revision, id) in &earlier {
            if applied.get(revision) != Some(id) {
                return Err(format!(
                    "reopen {i}: transaction {id}, applied at revision {revision} before, is \
                     not any more"
                ));
            }
        }
        earlier.clone_from(&applied);
        found.push(applied);
    }
    for seen in &record.reads {
        if seen.revision < seen.at_least {
            return Err(format!(
                "a read at revision {} began after revision {} was answered",
                seen.revision, seen.at_least
            ));
        }
        // What it saw is checked against the end; in the deferred setup, against the reopen
        // right after its session, up to the revision that reopen holds: what the session
        // held back past it was lost.
        let (against, upto) = match record.setup {
            Setup::Durable => (&earlier, u64::MAX),
            Setup::Deferred => match found.get(seen.session + 1) {
                Some(next) => (next, record.snapshots[seen.session + 1].state.revision),
                None => continue,
            },
        };
        for (key, version, writer) in &seen.entries {
            if *version <= upto && against.get(version) != Some(writer) {
                return Err(format!(
                    "a read at revision {} saw {key:?} written by transaction {writer} at \
                     version {version}, which a later reopen finds applied by {:?}",
                    seen.revision,
                    against.get(version)
                ));
            }
        }
    }
    stats.reads = record.reads.len();
    stats.reopens = record.snapshots.len();
    stats.barriers = record.barriers;
    stats.closes = record.closes;
    let answered: BTreeMap<u64, &Answer> =
        record.answers.iter().map(|(id, a, _)| (*id, a)).collect();
    for answer in answered.values() {
        match answer {
            Answer::Committed(_) => stats.committed += 1,
            Answer::Conflict => stats.conflicts += 1,
            Answer::Failed(_) => stats.failed += 1,
        }
    }
    stats.unanswered = record.txns.len() - answered.len();
    Ok(())
}

/// Checks snapshot `index`; returns the transactions it finds applied, by revision.
fn check_snapshot(
    record: &Record,
    index: usize,
    snapshot: &Snapshot,
) -> Result<BTreeMap<u64, u64>, String> {
    let state = &snapshot.state;
    let mut applied = BTreeMap::new();
    for (key, entry) in &state.value {
        let Some(id) = key.strip_prefix(MARKS) else {
            continue;
        };
        let id = u64::from_be_bytes(id.try_into().map_err(|_| format!("a marker {key:?}"))?);
        if let Some(other) = applied.insert(entry.version, id) {
            return Err(format!(
                "transactions {other} and {id} both applied at revision {}",
                entry.version
            ));
        }
    }
    if !applied.keys().copied().eq(1..=state.revision) {
        return Err(format!(
            "the applied revisions are not 1 to {}: {:?}",
            state.revision,
            applied.keys().collect::<Vec<_>>()
        ));
    }
    let by_id: BTreeMap<u64, u64> = applied.iter().map(|(rev, id)| (*id, *rev)).collect();
    for (i, (id, answer, session)) in record.answers[..snapshot.answered].iter().enumerate() {
        match answer {
            Answer::Committed(revision) if record.covered(i) => {
                if by_id.get(id) != Some(revision) {
                    return Err(format!(
                        "transaction {id} was answered committed at revision {revision}, and \
                         is applied at {:?}",
                        by_id.get(id)
                    ));
                }
            }
            // Held back in the session right before this reopen, and covered by no barrier:
            // applied if the state reaches its revision, never past it.
            Answer::Committed(revision) if session + 1 == index => {
                let expected = (*revision <= state.revision).then_some(revision);
                if by_id.get(id) != expected {
                    return Err(format!(
                        "transaction {id}, held back and answered committed at revision \
                         {revision}, is applied at {:?} in a state at revision {}",
                        by_id.get(id),
                        state.revision
                    ));
                }
            }
            Answer::Conflict if by_id.contains_key(id) => {
                return Err(format!(
                    "transaction {id} was answered with a conflict, and is applied"
                ));
            }
            _ => {}
        }
    }
    let model = MemMeta::new();
    for (revision, id) in &applied {
        let txn = record.txns[id].clone();
        match now(model.txn(txn)) {
            Ok(Outcome::Committed { revision: again }) if again == *revision => {}
            other => {
                return Err(format!(
                    "replaying transaction {id}, applied at revision {revision}, gives {other:?}"
                ));
            }
        }
    }
    let expected = now(model.scan(KeyRange::all(), usize::MAX)).map_err(|e| e.to_string())?;
    if expected != *state {
        return Err(format!(
            "the state differs from the replay of the applied transactions:\n{}",
            differences(&expected.value, &state.value)
        ));
    }
    Ok(applied)
}

/// The first few differences between two states.
fn differences(expected: &[(Key, Entry)], found: &[(Key, Entry)]) -> String {
    let expected: BTreeMap<&Key, &Entry> = expected.iter().map(|(k, e)| (k, e)).collect();
    let found: BTreeMap<&Key, &Entry> = found.iter().map(|(k, e)| (k, e)).collect();
    let mut keys: Vec<&&Key> = expected.keys().chain(found.keys()).collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .filter(|key| expected.get(*key) != found.get(*key))
        .take(5)
        .map(|key| {
            let version = |e: Option<&&Entry>| e.map(|e| (e.version, writer(e)));
            format!(
                "  {key:?}: replay {:?}, store {:?}",
                version(expected.get(*key)),
                version(found.get(*key))
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The first of `seeds` whose trial, of the store or of the store with the deliberate bug
/// `bug`, finds a broken promise, and the promise.
pub(crate) fn first_violation(seeds: u64, bug: Option<Bug>) -> Option<(u64, String)> {
    first_violation_in(Setup::Durable, seeds, bug)
}

/// The first of `seeds` whose trial in `setup`, of the store or of the store with the
/// deliberate bug `bug`, finds a broken promise, and the promise.
pub(crate) fn first_violation_in(
    setup: Setup,
    seeds: u64,
    bug: Option<Bug>,
) -> Option<(u64, String)> {
    (0..seeds).find_map(|seed| trial_in(setup, seed, bug).violation.map(|why| (seed, why)))
}
