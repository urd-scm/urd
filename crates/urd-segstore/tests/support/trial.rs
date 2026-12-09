//! The trial: the store on one simulated machine, under a workload of puts and gets from
//! several tasks at once, and a seeded nemesis that cuts the power (in both crash modes),
//! restarts the process, makes the disk fail and fill up for a while, and flips bytes in
//! segment files.
//!
//! A log outside the simulated disk keeps what the store acknowledged. After every
//! opening, and once more at the end with the disk healed, the machine checks:
//! - every acknowledged object is returned, with its bytes, unless a flipped byte hit its
//!   frame since, in which case it may be absent or corrupt;
//! - no get ever returns bytes that are not the object's (checked on every get);
//! - opening never fails, unless the disk had faults meanwhile;
//! - opening reports no new damage unless, since the last opening, a byte was flipped or
//!   a crash kept any subset of the writes. Only new damaged ranges count: damage once
//!   reported is reported again at each opening, as it is, since a damaged segment is
//!   sealed and never written again.
//!
//! The workload writes some objects twice at about the same time, as two clients that
//! store the same content, so that a put often finds the first copy on its way to the
//! disk. The nemesis acts at random times, but prefers moments when puts wait for the
//! disk.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::task::JoinSet;
use urd_env::Env;
use urd_env::sim::{
    CrashMode, DirSync, DiskFaults, Sim, SimBuilder, SimEnv, SimError, SimRng, Trace,
};
use urd_segstore::{Bug, Damage, Options, Recovery, SegStore, StoreError, Stored, scan, segment};
use urd_types::Hash;

use super::{DIR, HOST, Object, segment_path};

/// How long the nemesis acts, in simulated time.
const CHAOS: Duration = Duration::from_secs(4);
/// Small segments, so that the store starts new ones often.
const SEGMENT_SIZE: u64 = 16 << 10;
/// The tasks that put and get at once.
const WORKERS: usize = 8;
/// How many of the newest objects count as recent.
const RECENT: u64 = 32;

const fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// The object numbered `n`: 1 to 997 bytes long, so that frames cross sector boundaries.
fn object(n: u64) -> Object {
    Object::numbered(n, 1 + usize::try_from(n * 7919 % 997).unwrap_or(0))
}

/// The disk when nothing is wrong: an operation takes 10 to 100 µs, a sync 1 to 10 ms,
/// and a crash keeps a prefix of what wasn't synced.
fn healthy() -> DiskFaults {
    DiskFaults {
        min_latency: Duration::from_micros(10),
        max_latency: Duration::from_micros(100),
        min_sync_latency: ms(1),
        max_sync_latency: ms(10),
        ..DiskFaults::default()
    }
}

/// Whether the disk had faults at a point in time, and how many times it had broken.
#[derive(Clone, Copy)]
struct Mark {
    faulty: bool,
    breaks: u64,
}

/// Where the trial is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    /// The nemesis acts, and the workload runs.
    #[default]
    Chaos,
    /// The last boot opens the store and checks it, and nothing else.
    Finishing,
    /// The last boot checked the store.
    Checked,
}

/// What the trial knows, outside the simulated disk.
#[derive(Default)]
struct Log {
    /// The objects the store acknowledged, by id, with their numbers.
    acknowledged: BTreeMap<Hash, u64>,
    /// The ids whose frame a flipped byte hit since the store last acknowledged them.
    flipped: BTreeSet<Hash>,
    /// Every damaged range an opening reported.
    damage_seen: BTreeSet<Damage>,
    /// Whether, since the last opening, a byte was flipped or a crash kept any subset.
    damage_expected: bool,
    /// Whether the disk has faults now.
    faulty: bool,
    /// How many times the disk broke.
    breaks: u64,
    /// The number of the next new object.
    next_object: u64,
    /// How many puts wait for their answer.
    puts_in_flight: usize,
    phase: Phase,
    opens: usize,
    crashes: usize,
    flips: usize,
    violations: Vec<String>,
}

impl Log {
    /// The number of a new object.
    fn new_object(&mut self) -> u64 {
        self.next_object += 1;
        self.next_object - 1
    }

    /// The number of a recent object, from `draw`.
    fn recent(&self, draw: u64) -> u64 {
        let recent = RECENT.min(self.next_object).max(1);
        self.next_object.saturating_sub(1 + draw % recent)
    }

    fn violation(&mut self, what: String) {
        self.violations.push(what);
    }

    fn mark(&self) -> Mark {
        Mark {
            faulty: self.faulty,
            breaks: self.breaks,
        }
    }

    /// Whether the disk had faults at some time since `mark`. An operation drawn while the
    /// disk had faults may return its error after the disk is healed.
    fn faulty_since(&self, mark: Mark) -> bool {
        mark.faulty || self.faulty || self.breaks != mark.breaks
    }

    /// Checks the report of an opening.
    fn opened(&mut self, report: &Recovery) {
        self.opens += 1;
        let new: Vec<Damage> = report
            .damaged
            .iter()
            .filter(|damage| !self.damage_seen.contains(damage))
            .copied()
            .collect();
        if !new.is_empty() && !self.damage_expected {
            let what = format!(
                "opening {} reports damage that nothing made: {new:?}",
                self.opens
            );
            self.violation(what);
        }
        self.damage_seen.extend(new);
        self.damage_expected = false;
    }

    /// Checks what a get of object `n` returned. `must` says whether the object must be
    /// there: acknowledged before the get, and not hit since.
    fn got(&mut self, n: u64, got: Option<&Stored>, must: bool, when: &str) {
        match got {
            Some(stored) if *stored != object(n).stored() => {
                self.violation(format!("{when}: object {n} came back with other bytes"));
            }
            None if must => self.violation(format!("{when}: acknowledged object {n} is lost")),
            _ => {}
        }
    }
}

type Shared = Arc<Mutex<Log>>;

fn lock(log: &Shared) -> MutexGuard<'_, Log> {
    log.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a trial did.
pub(crate) struct Outcome {
    pub(crate) trace: Trace,
    /// What broke the invariants, in order.
    pub(crate) violations: Vec<String>,
    pub(crate) acknowledged: usize,
    pub(crate) opens: usize,
    pub(crate) crashes: usize,
    pub(crate) flips: usize,
    pub(crate) simulated: Duration,
}

/// What a sync of a directory makes durable on the simulated disk, as
/// `URD_SEGSTORE_DIR_SYNC` says: `journal` (the default) for one ordered journal, `own` for
/// each directory on its own, as `Fs::sync_dir` promises (see [`DirSync`]).
pub(crate) fn dir_sync() -> DirSync {
    let mode = std::env::var("URD_SEGSTORE_DIR_SYNC").unwrap_or_default();
    assert!(
        matches!(mode.as_str(), "" | "journal" | "own"),
        "URD_SEGSTORE_DIR_SYNC={mode}: `journal` (the default) or `own`"
    );
    if mode == "own" {
        DirSync::Own
    } else {
        DirSync::Journal
    }
}

/// Runs the trial for `seed`, with `bug` switched on.
pub(crate) fn trial(seed: u64, bug: Bug) -> Result<Outcome, SimError> {
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_hours(1))
        .dir_sync(dir_sync())
        .build();
    let log: Shared = Arc::default();
    let options = Options::default()
        .with_segment_size(SEGMENT_SIZE)
        .with_bug(bug);
    let shared = log.clone();
    sim.host(HOST, move |env| {
        machine(env, shared.clone(), options.clone())
    })?;
    sim.set_disk_faults(HOST, healthy())?;

    let mut nemesis = Nemesis {
        rng: sim.rng("nemesis"),
        log: log.clone(),
        undo: Vec::new(),
    };
    nemesis.act(&mut sim)?;

    // The end: a healthy disk, one more opening, and its check.
    {
        let mut log = lock(&log);
        log.phase = Phase::Finishing;
        log.faulty = false;
    }
    sim.set_disk_faults(HOST, healthy())?;
    sim.restart(HOST)?;
    while lock(&log).phase != Phase::Checked && sim.is_running(HOST)? {
        sim.step()?;
    }
    let mut log = lock(&log);
    if log.phase != Phase::Checked {
        log.violation("the last opening never finished its check".to_owned());
    }
    Ok(Outcome {
        trace: sim.trace(),
        violations: std::mem::take(&mut log.violations),
        acknowledged: log.acknowledged.len(),
        opens: log.opens,
        crashes: log.crashes,
        flips: log.flips,
        simulated: sim.elapsed(),
    })
}

/// The software of the machine: opens the store, checks it, then runs the workload until
/// the store stops (fail-stop: the process exits, and the nemesis starts it again).
async fn machine(env: SimEnv, log: Shared, options: Options) -> io::Result<()> {
    let mark = {
        let mut log = lock(&log);
        // The puts of the last boot, if any, will never return.
        log.puts_in_flight = 0;
        log.mark()
    };
    let (store, report) = match SegStore::open(env.clone(), Path::new(DIR), options).await {
        Ok(opened) => opened,
        Err(error) => {
            let mut log = lock(&log);
            if !(matches!(error, StoreError::Io(_)) && log.faulty_since(mark)) {
                log.violation(format!("opening failed: {error}"));
            }
            return Err(io::Error::other(error.to_string()));
        }
    };
    lock(&log).opened(&report);
    if !check(&store, &log, mark).await {
        return Err(io::Error::other("the disk failed during the check"));
    }
    if lock(&log).phase == Phase::Finishing {
        lock(&log).phase = Phase::Checked;
        return Ok(());
    }
    let mut workers = JoinSet::new();
    for _ in 0..WORKERS {
        workers.spawn(work(env.clone(), store.clone(), log.clone()));
    }
    // A worker returns only once the store has stopped.
    let _ = workers.join_next().await;
    Err(io::Error::other("the store stopped"))
}

/// Checks that the store returns every acknowledged object. Returns `false` if the disk
/// failed, which only a disk with faults since `mark` may do.
async fn check(store: &SegStore<SimEnv>, log: &Shared, mark: Mark) -> bool {
    let acknowledged: Vec<(Hash, u64)> = lock(log)
        .acknowledged
        .iter()
        .map(|(&id, &n)| (id, n))
        .collect();
    for (id, n) in acknowledged {
        let must = !lock(log).flipped.contains(&id);
        if must && matches!(store.contains(id).await, Ok(false)) {
            lock(log).violation(format!(
                "after opening: acknowledged object {n} is not indexed"
            ));
        }
        match store.get(id).await {
            Ok(got) => lock(log).got(n, got.as_ref(), must, "after opening"),
            Err(StoreError::Corrupt { .. }) if !must => {}
            Err(StoreError::Io(_)) if lock(log).faulty_since(mark) => return false,
            Err(error) => {
                lock(log).violation(format!("after opening: get of object {n}: {error}"));
            }
        }
    }
    true
}

/// One task of the workload: puts and gets, of new objects and recent ones, until the
/// store stops.
async fn work(env: SimEnv, store: SegStore<SimEnv>, log: Shared) {
    loop {
        let Ok(draw) = env.random_u64() else {
            return;
        };
        let go = match draw % 8 {
            // A new object.
            0..=3 => {
                let n = lock(&log).new_object();
                if draw % 8 == 0 {
                    // Another client puts the same object a moment later.
                    let (store, log) = (store.clone(), log.clone());
                    let lag = Duration::from_micros((draw >> 8) % 20_000);
                    tokio::spawn(async move {
                        tokio::time::sleep(lag).await;
                        put(&store, &log, n).await
                    });
                }
                put(&store, &log, n).await
            }
            // A recent object, put again.
            4..=5 => {
                let n = lock(&log).recent(draw >> 8);
                put(&store, &log, n).await
            }
            // A recent object, read.
            _ => {
                let n = lock(&log).recent(draw >> 8);
                get(&store, &log, n).await
            }
        };
        if !go {
            return;
        }
        tokio::time::sleep(Duration::from_micros((draw >> 24) % 2000)).await;
    }
}

/// Puts object `n`, and notes it acknowledged if the store says so. Returns whether the
/// store still runs.
async fn put(store: &SegStore<SimEnv>, log: &Shared, n: u64) -> bool {
    let object = object(n);
    lock(log).puts_in_flight += 1;
    let put = object.put(store).await;
    let mut log = lock(log);
    log.puts_in_flight -= 1;
    match put {
        Ok(_) => {
            log.acknowledged.insert(object.id, n);
            log.flipped.remove(&object.id);
            true
        }
        Err(StoreError::Io(_) | StoreError::Poisoned(_)) => false,
        Err(error) => {
            log.violation(format!("put of object {n}: {error}"));
            false
        }
    }
}

/// Gets object `n`, and checks what comes back. Returns whether the store still runs.
async fn get(store: &SegStore<SimEnv>, log: &Shared, n: u64) -> bool {
    let id = object(n).id;
    let (must, mark) = {
        let log = lock(log);
        let must = log.acknowledged.contains_key(&id) && !log.flipped.contains(&id);
        (must, log.mark())
    };
    let got = store.get(id).await;
    let mut log = lock(log);
    match got {
        Ok(got) => log.got(n, got.as_ref(), must, "while running"),
        Err(StoreError::Corrupt { .. }) if !must => {}
        // A failed read stops nothing: go on.
        Err(StoreError::Io(_)) if log.faulty_since(mark) => {}
        Err(StoreError::Poisoned(_)) => return false,
        Err(error) => {
            log.violation(format!("while running: get of object {n}: {error}"));
            return false;
        }
    }
    true
}

/// What the nemesis undoes later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Undo {
    Restart,
    Heal,
}

struct Nemesis {
    rng: SimRng,
    log: Shared,
    undo: Vec<(Duration, Undo)>,
}

/// Every segment file on the machine's disk, by number, with its bytes. Segments are
/// numbered from 1 without gaps; a few misses in a row end the search.
fn segment_files(sim: &Sim<'_>) -> Result<Vec<(u64, Vec<u8>)>, SimError> {
    let mut found = Vec::new();
    let mut misses = 0;
    let mut number = 1;
    while misses < 3 {
        match sim.read_file(HOST, &segment_path(number))? {
            Some(bytes) => {
                found.push((number, bytes));
                misses = 0;
            }
            None => misses += 1,
        }
        number += 1;
    }
    Ok(found)
}

impl Nemesis {
    /// Acts for [`CHAOS`], from the seed.
    fn act(&mut self, sim: &mut Sim<'_>) -> Result<(), SimError> {
        let end = sim.elapsed() + CHAOS;
        let mut next = sim.elapsed() + self.rng.duration(ms(50), ms(300));
        while sim.elapsed() < end {
            sim.step()?;
            let now = sim.elapsed();

            // A machine that is down, crashed or stopped by the store, starts again soon.
            let running = sim.is_running(HOST)?;
            if !running && !self.undo.iter().any(|&(_, undo)| undo == Undo::Restart) {
                let at = now + self.rng.duration(ms(1), ms(50));
                self.undo.push((at, Undo::Restart));
            }
            let mut i = 0;
            while i < self.undo.len() {
                if self.undo[i].0 <= now {
                    match self.undo.remove(i).1 {
                        Undo::Restart => sim.restart(HOST)?,
                        Undo::Heal => {
                            lock(&self.log).faulty = false;
                            sim.set_disk_faults(HOST, healthy())?;
                        }
                    }
                } else {
                    i += 1;
                }
            }

            // The power can only go out while the machine runs.
            if now < next || !running {
                continue;
            }
            // What happens while puts wait for the disk tests the most: when none does,
            // wait a little, most of the time.
            if lock(&self.log).puts_in_flight == 0 && !self.rng.chance(0.25) {
                next = now + self.rng.duration(ms(1), ms(5));
                continue;
            }
            next = now + self.rng.duration(ms(30), ms(300));
            match self.rng.below(20) {
                // The power goes out.
                0..=6 => self.crash(sim, CrashMode::Prefix)?,
                // The power goes out, and the disk keeps any subset of what wasn't synced.
                7..=8 => self.crash(sim, CrashMode::AnySubset)?,
                // The power goes out, and a byte or two of the segments flip meanwhile.
                9..=11 => {
                    self.crash(sim, CrashMode::Prefix)?;
                    for _ in 0..=self.rng.below(2) {
                        self.flip(sim)?;
                    }
                }
                // The process restarts.
                12..=14 => sim.restart(HOST)?,
                // The disk fails some of its operations for a while.
                15..=16 => {
                    let faults = DiskFaults {
                        read_error: 0.02,
                        write_error: 0.1,
                        sync_error: 0.1,
                        ..healthy()
                    };
                    self.break_disk(sim, faults, now)?;
                }
                // The disk fills up for a while.
                17 => {
                    let used: u64 = segment_files(sim)?
                        .iter()
                        .map(|(_, bytes)| bytes.len() as u64)
                        .sum();
                    let faults = DiskFaults {
                        capacity: Some(used + self.rng.below(4096)),
                        ..healthy()
                    };
                    self.break_disk(sim, faults, now)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn crash(&mut self, sim: &mut Sim<'_>, mode: CrashMode) -> Result<(), SimError> {
        let faults = sim.disk_faults(HOST)?;
        sim.set_disk_faults(
            HOST,
            DiskFaults {
                crash_mode: mode,
                ..faults.clone()
            },
        )?;
        sim.crash(HOST)?;
        sim.set_disk_faults(HOST, faults)?;
        let mut log = lock(&self.log);
        log.crashes += 1;
        if mode == CrashMode::AnySubset {
            log.damage_expected = true;
        }
        Ok(())
    }

    fn break_disk(
        &mut self,
        sim: &mut Sim<'_>,
        faults: DiskFaults,
        now: Duration,
    ) -> Result<(), SimError> {
        {
            let mut log = lock(&self.log);
            log.faulty = true;
            log.breaks += 1;
        }
        sim.set_disk_faults(HOST, faults)?;
        let at = now + self.rng.duration(ms(50), ms(300));
        self.undo.push((at, Undo::Heal));
        Ok(())
    }

    /// Flips a byte of a segment file, of the last one three times in four (where opening
    /// must tell damage from a torn tail), while the machine is down after a crash (so that
    /// every byte on the disk is durable), and notes the object whose frame it hit, if any.
    fn flip(&mut self, sim: &mut Sim<'_>) -> Result<(), SimError> {
        let mut files = segment_files(sim)?;
        if files.is_empty() {
            return Ok(());
        }
        let pick = if self.rng.chance(0.75) {
            files.len() - 1
        } else {
            self.rng.index(files.len())
        };
        let (number, before) = files.swap_remove(pick);
        let Some(at) = sim.corrupt(HOST, &segment_path(number))? else {
            return Ok(());
        };
        let mut log = lock(&self.log);
        log.flips += 1;
        log.damage_expected = true;
        // The frames as an opening sees them: from the end of the header.
        let body = before.len().min(segment::HEADER_LEN);
        let hit = scan::scan(&before[body..])
            .objects
            .iter()
            .find(|found| {
                let start = found.offset + body as u64;
                start <= at && at < start + found.len
            })
            .map(|found| found.id);
        if let Some(id) = hit {
            log.flipped.insert(id);
        }
        Ok(())
    }
}
