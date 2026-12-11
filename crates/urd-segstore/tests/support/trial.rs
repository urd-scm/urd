//! The trial: the store on one simulated machine, with its index in a metadata store on
//! the same disk, under a workload of puts and gets from several tasks at once, and a
//! seeded nemesis that cuts the power (in both crash modes), restarts the process, makes
//! the disk fail and fill up for a while, and flips bytes in segment files. Between boots,
//! the machine sometimes loses the index: it removes it, or deletes the file of its store.
//! And now and then it closes the store cleanly, and opens it again.
//!
//! A log outside the simulated disk keeps what the store acknowledged. After every
//! opening, and once more at the end with the disk healed, the machine checks:
//! - every acknowledged object is returned, with its bytes, unless a flipped byte hit its
//!   frame since, in which case it may be absent or corrupt;
//! - no get ever returns bytes that are not the object's (checked on every get);
//! - opening never fails, unless the disk had faults meanwhile;
//! - opening reports no new damage unless, since the last opening, a byte was flipped or
//!   a crash kept any subset of the writes. Only new damaged ranges count: damage once
//!   reported is reported again at each opening that scans it, within the range first
//!   reported, since a damaged segment is sealed and never written again (an opening that
//!   scans from a mark past the first damaged frame, its header read alone, reports the
//!   header's damage without the frames that followed it);
//! - opening scans exactly what follows the mark it reports, and nothing before it;
//! - after a clean close, opening scans nothing;
//! - opening trusts the index, after any crash, unless the index was lost, a byte was
//!   flipped, the disk had faults, or an earlier rebuild may not have finished: the index
//!   never runs ahead of the segments.
//!
//! The workload writes some objects twice at about the same time, as two clients that
//! store the same content, so that a put often finds the first copy on its way to the
//! disk. The nemesis acts at random times, but prefers moments when puts wait for the
//! disk.
//!
//! **The setup that defers** ([`Setup::Deferred`]) opens the store to defer its syncs, and
//! at odd seeds its index's metadata store to defer durability, as a repository does; at
//! even seeds that store makes each entry durable as it is written, so that an entry
//! written for a frame not yet synced shows at once. A task syncs the store, then makes a
//! barrier of the metadata store, at moments the seed chooses: only then are the puts
//! answered before it acknowledged, as a clean close acknowledges every put answered before
//! it. A get must still find every put answered in its session.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::task::JoinSet;
use urd_env::sim::{
    CrashMode, DirSync, DiskFaults, Sim, SimBuilder, SimEnv, SimError, SimRng, Trace,
};
use urd_env::{Env, Fs};
use urd_meta::{LOCAL_FILE, LocalMeta, LocalOptions};
use urd_segstore::{
    Bug, Damage, Index, IndexOpen, Options, Recovery, SegStore, StoreError, Stored, scan, segment,
};
use urd_types::Hash;

use super::{DIR, HOST, Object, segment_path};

/// The directory of the metadata store that holds the index.
const META: &str = "/meta";
/// The prefix of the index's keys.
const PREFIX: &[u8] = b"objects/";
/// A small bound of the frames past the mark, so that entries are written often, while
/// puts wait for the disk.
const INDEX_LAG: u64 = 4 << 10;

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

/// How the store is run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Setup {
    /// Every put answered once durable, as the store's default.
    #[default]
    Durable,
    /// The store defers its syncs, and its index's metadata store its durability: a task
    /// syncs both at moments of the seed.
    Deferred,
}

/// The longest the task of the deferred setup waits before its next sync.
const SYNC_EVERY: Duration = Duration::from_millis(30);

/// The object numbered `n`: 1 to 997 bytes long, so that frames cross sector boundaries.
/// One in three is text, which the store writes compressed when it is long enough; the
/// others are noise, written whole.
fn object(n: u64) -> Object {
    let len = 1 + usize::try_from(n * 7919 % 997).unwrap_or(0);
    if n.is_multiple_of(3) {
        let mut bytes = Vec::with_capacity(len);
        let mut line = 0;
        while bytes.len() < len {
            bytes.extend_from_slice(format!("line {line} of object {n}\n").as_bytes());
            line += 1;
        }
        bytes.truncate(len);
        Object::new(urd_types::object::ObjectType::Content, &bytes)
    } else {
        Object::numbered(n, len)
    }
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
#[derive(Clone, Copy, Default)]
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
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is one fact the checks of an opening read"
)]
struct Log {
    setup: Setup,
    /// Whether the index's metadata store defers its durability too.
    index_defers: bool,
    /// The objects the store acknowledged, by id, with their numbers.
    acknowledged: BTreeMap<Hash, u64>,
    /// In the deferred setup, the puts answered in this session and not yet acknowledged,
    /// in order: a get finds them, a power cut may lose them.
    answered: Vec<(Hash, u64)>,
    /// The syncs of the deferred setup that answered.
    pub(crate) syncs: usize,
    /// The ids whose frame a flipped byte hit since the store last acknowledged them.
    flipped: BTreeSet<Hash>,
    /// Every damaged range an opening reported.
    damage_seen: BTreeSet<Damage>,
    /// Whether, since the last opening, a byte was flipped or a crash kept any subset.
    damage_expected: bool,
    /// Whether damage may lie where no opening scanned since it may have come: before the
    /// mark of an opening that followed a flip or a crash that kept any subset. The next
    /// opening that scans every segment reports it.
    damage_unseen: bool,
    /// Whether the disk has faults now.
    faulty: bool,
    /// How many times the disk broke.
    breaks: u64,
    /// The number of the next new object.
    next_object: u64,
    /// How many puts wait for their answer.
    puts_in_flight: usize,
    /// Whether the index was lost since the last opening: removed, or its store's file
    /// deleted, or never written yet.
    index_lost: bool,
    /// Whether a byte was flipped since the last opening.
    flipped_since: bool,
    /// Whether the last opening rebuilt the index, and no clean close has written it since.
    rebuilding: bool,
    /// Whether the store was closed cleanly, on a healthy disk, since the last opening.
    closed_cleanly: bool,
    /// Whether the machine is closing the store: its puts are refused, as it says.
    closing: bool,
    /// The faults of the disk when the store last opened.
    session: Mark,
    phase: Phase,
    opens: usize,
    crashes: usize,
    flips: usize,
    pub(crate) index: IndexStats,
    violations: Vec<String>,
}

/// What the trial did with the index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct IndexStats {
    /// Openings that trusted the index up to its mark.
    pub(crate) from_mark: usize,
    /// Openings that rebuilt it.
    pub(crate) rebuilds: usize,
    /// Clean closes, each followed by an opening.
    pub(crate) clean_closes: usize,
    /// Times the machine lost the index between boots.
    pub(crate) lost: usize,
    /// The bytes the openings scanned.
    pub(crate) scanned: u64,
}

impl std::ops::AddAssign for IndexStats {
    fn add_assign(&mut self, other: Self) {
        self.from_mark += other.from_mark;
        self.rebuilds += other.rebuilds;
        self.clean_closes += other.clean_closes;
        self.lost += other.lost;
        self.scanned += other.scanned;
    }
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

    /// Notes that the store answered a put of object `n`, of id `id`: acknowledged in the
    /// durable setup; in the deferred one, once a sync or a clean close covers it.
    fn answer(&mut self, id: Hash, n: u64) {
        match self.setup {
            Setup::Durable => self.acknowledge(id, n),
            Setup::Deferred => self.answered.push((id, n)),
        }
    }

    fn acknowledge(&mut self, id: Hash, n: u64) {
        self.acknowledged.insert(id, n);
        self.flipped.remove(&id);
    }

    /// Acknowledges the first `count` puts answered in this session: a sync, or a clean
    /// close, called once they were answered, returned.
    fn acknowledge_answered(&mut self, count: usize) {
        let count = count.min(self.answered.len());
        for (id, n) in self.answered.drain(..count).collect::<Vec<_>>() {
            self.acknowledge(id, n);
        }
    }

    /// Whether a get of `id` must find it: acknowledged, or answered in this session, and
    /// not hit by a flipped byte since.
    fn must_find(&self, id: Hash) -> bool {
        let answered = self.answered.iter().any(|&(answered, _)| answered == id);
        (self.acknowledged.contains_key(&id) || answered) && !self.flipped.contains(&id)
    }

    /// Notes that the machine lost the index: what a clean close before promised of it holds
    /// no more.
    fn lose_index(&mut self) {
        self.index_lost = true;
        self.closed_cleanly = false;
        self.index.lost += 1;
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

    /// Checks the report of an opening of segments whose lengths were `lengths` just
    /// before, on a disk whose faults since `mark` say whether the index may have failed.
    fn opened(&mut self, report: &Recovery, lengths: &BTreeMap<u64, u64>, mark: Mark) {
        self.opens += 1;
        self.session = mark;
        let opens = self.opens;
        let expected = scanned_from(report, lengths);
        if report.scanned != expected {
            let what = format!(
                "opening {opens} scanned {} bytes, not the {expected} that follow its mark: {:?}",
                report.scanned, report.index
            );
            self.violation(what);
        }
        if self.closed_cleanly && report.scanned != 0 {
            let what = format!(
                "opening {opens}, after a clean close, scanned {} bytes: {:?}",
                report.scanned, report.index
            );
            self.violation(what);
        }
        let excused =
            self.index_lost || self.flipped_since || self.rebuilding || self.faulty_since(mark);
        match &report.index {
            IndexOpen::FromMark { .. } => self.index.from_mark += 1,
            IndexOpen::Rebuild(why) => {
                self.index.rebuilds += 1;
                if !excused {
                    let what = format!("opening {opens} rebuilt the index for no reason: {why}");
                    self.violation(what);
                }
            }
            other => self.violation(format!("opening {opens} has no index: {other:?}")),
        }
        self.index.scanned += report.scanned;
        self.rebuilding = matches!(report.index, IndexOpen::Rebuild(_));
        self.index_lost = false;
        self.flipped_since = false;
        self.closed_cleanly = false;
        let seen = |damage: &Damage| {
            self.damage_seen.iter().any(|seen| {
                seen.segment == damage.segment
                    && seen.offset <= damage.offset
                    && damage.offset + damage.len <= seen.offset + seen.len
            })
        };
        let new: Vec<Damage> = report
            .damaged
            .iter()
            .filter(|damage| !seen(damage))
            .copied()
            .collect();
        if !new.is_empty() && !self.damage_expected && !self.damage_unseen {
            let what = format!(
                "opening {} reports damage that nothing made: {new:?}",
                self.opens
            );
            self.violation(what);
        }
        self.damage_seen.extend(new);
        match report.index {
            IndexOpen::FromMark { segment, .. } if segment != 0 => {
                self.damage_unseen |= self.damage_expected;
            }
            // Every segment was scanned: all damage is seen.
            _ => self.damage_unseen = false,
        }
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

/// The bytes an opening that reports `report` scans of segments of `lengths`: those after
/// its mark, headers left out; none of a segment it removed.
fn scanned_from(report: &Recovery, lengths: &BTreeMap<u64, u64>) -> u64 {
    let header = segment::HEADER_LEN as u64;
    let mark = match report.index {
        IndexOpen::FromMark { segment, offset } => (segment, offset),
        _ => (0, 0),
    };
    lengths
        .iter()
        .filter(|&(&number, _)| Some(number) != report.removed)
        .map(|(&number, &len)| {
            let from = match number.cmp(&mark.0) {
                std::cmp::Ordering::Less => len,
                std::cmp::Ordering::Equal => mark.1.max(header),
                std::cmp::Ordering::Greater => header,
            };
            len.saturating_sub(from)
        })
        .sum()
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
    pub(crate) index: IndexStats,
    pub(crate) simulated: Duration,
    /// The syncs of the deferred setup that answered.
    pub(crate) syncs: usize,
    /// The frames that verify on the disk at the end, and those of them compressed.
    pub(crate) frames: usize,
    pub(crate) compressed: usize,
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
    trial_in(Setup::Durable, seed, bug)
}

/// Runs the trial for `seed` in `setup`, with `bug` switched on.
pub(crate) fn trial_in(setup: Setup, seed: u64, bug: Bug) -> Result<Outcome, SimError> {
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_hours(1))
        .dir_sync(dir_sync())
        .build();
    let log: Shared = Arc::default();
    {
        let mut log = lock(&log);
        log.setup = setup;
        log.index_defers = setup == Setup::Deferred && seed % 2 == 1;
        // No index is written yet.
        log.index_lost = true;
    }
    let options = Options::default()
        .with_segment_size(SEGMENT_SIZE)
        .with_index_lag(INDEX_LAG)
        .with_defer(setup == Setup::Deferred)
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
    let (frames, compressed) = compressed_frames(&sim)?;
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
        index: log.index,
        simulated: sim.elapsed(),
        syncs: log.syncs,
        frames,
        compressed,
    })
}

/// The frames that verify in the segments on the disk, and those of them compressed.
fn compressed_frames(sim: &Sim<'_>) -> Result<(usize, usize), SimError> {
    let (mut frames, mut compressed) = (0, 0);
    for (_, bytes) in segment_files(sim)? {
        let body = bytes.get(segment::HEADER_LEN..).unwrap_or_default();
        for found in scan::scan(body).objects {
            frames += 1;
            let at = usize::try_from(found.offset).unwrap_or(usize::MAX);
            let codec = urd_types::frame::decode(&body[at..]).map(|(frame, _)| frame.codec);
            if codec == Ok(urd_types::frame::Codec::Zstd) {
                compressed += 1;
            }
        }
    }
    Ok((frames, compressed))
}

/// The software of the machine: may lose the index, then opens the store, checks it, and
/// runs the workload until the store stops (fail-stop: the process exits, and the nemesis
/// starts it again), or until the machine closes it cleanly, to open it again.
async fn machine(env: SimEnv, log: Shared, options: Options) -> io::Result<()> {
    let (mut mark, setup, index_defers) = {
        let mut log = lock(&log);
        // The puts of the last boot, if any, will never return; those it answered and no
        // sync covered may be lost.
        log.puts_in_flight = 0;
        log.closing = false;
        log.answered.clear();
        (log.mark(), log.setup, log.index_defers)
    };
    let meta_options = LocalOptions {
        defer: index_defers,
        ..LocalOptions::default()
    };
    let chaos = lock(&log).phase == Phase::Chaos;
    let draw = env.random_u64()?;
    if chaos && draw % 16 == 0 {
        // The file of the index's store is deleted. Noted first: the power may go before
        // the deletion returns, and after it is done.
        lock(&log).lose_index();
        let fs = env.fs().clone();
        let file = Path::new(META).join(LOCAL_FILE);
        match env.blocking(move || fs.remove_file(&file)).await {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return failed_by_disk(&log, mark, &error.to_string()),
        }
    }
    let mut lose = chaos && draw % 16 == 1;
    loop {
        let meta = match LocalMeta::open(env.clone(), Path::new(META), meta_options.clone()).await {
            Ok(meta) => meta,
            Err(error) => return failed_by_disk(&log, mark, &error.to_string()),
        };
        let index = Index::new(meta.clone(), PREFIX);
        if std::mem::take(&mut lose) {
            // The index is removed through its store: noted first, as above.
            lock(&log).lose_index();
            if let Err(error) = index.remove().await {
                return failed_by_disk(&log, mark, &error.to_string());
            }
        }
        let lengths = match segment_lengths(&env).await {
            Ok(lengths) => lengths,
            Err(error) => return failed_by_disk(&log, mark, &error.to_string()),
        };
        let opening = options.clone().with_index(index);
        let (store, report) = match SegStore::open(env.clone(), Path::new(DIR), opening).await {
            Ok(opened) => opened,
            Err(error) => {
                let mut log = lock(&log);
                if !(matches!(error, StoreError::Io(_)) && log.faulty_since(mark)) {
                    log.violation(format!("opening failed: {error}"));
                }
                return Err(io::Error::other(error.to_string()));
            }
        };
        lock(&log).opened(&report, &lengths, mark);
        if !check(&store, &log, mark).await {
            return Err(io::Error::other("the disk failed during the check"));
        }
        if lock(&log).phase == Phase::Finishing {
            lock(&log).phase = Phase::Checked;
            return Ok(());
        }
        let close_after = (draw >> 8)
            .is_multiple_of(4)
            .then(|| Duration::from_millis(20 + (draw >> 16) % 300));
        if !run_workload(&env, &store, &meta, &log, close_after).await {
            return Err(io::Error::other("the store stopped"));
        }
        // A clean close: the store, then its index's store. Clean only if nothing failed
        // since the opening: an index whose store failed is written no more. In the
        // deferred setup, the store is synced first, as a repository does, so that a
        // failure says so: then the puts it answered are not acknowledged.
        let answered = lock(&log).answered.len();
        let synced = setup == Setup::Durable || store.sync().await.is_ok();
        store.close().await;
        let closed = if synced {
            meta.close().await
        } else {
            meta.abandon();
            Err(urd_meta::MetaError::Poisoned)
        };
        let mut log = lock(&log);
        log.closing = false;
        if closed.is_ok() {
            log.acknowledge_answered(answered);
        }
        if closed.is_ok() && !log.faulty_since(mark) {
            log.closed_cleanly = true;
            log.rebuilding = false;
            log.index.clean_closes += 1;
        }
        mark = log.mark();
    }
}

/// Runs the workload on `store` until the store stops, or, if `close_after` is given, until
/// that time has passed and every worker returned. Says whether the store still runs. In
/// the deferred setup, a task syncs the store and its index's store, `meta`, beside it.
async fn run_workload(
    env: &SimEnv,
    store: &SegStore<SimEnv>,
    meta: &LocalMeta<SimEnv>,
    log: &Shared,
    close_after: Option<Duration>,
) -> bool {
    let mut workers = JoinSet::new();
    for _ in 0..WORKERS {
        workers.spawn(work(env.clone(), store.clone(), log.clone()));
    }
    if lock(log).setup == Setup::Deferred {
        workers.spawn(syncs(env.clone(), store.clone(), meta.clone(), log.clone()));
    }
    let Some(after) = close_after else {
        // A worker returns only once the store has stopped.
        let _ = workers.join_next().await;
        return false;
    };
    tokio::select! {
        biased;
        _ = workers.join_next() => return false,
        () = tokio::time::sleep(after) => {}
    }
    lock(log).closing = true;
    while workers.join_next().await.is_some() {}
    !matches!(store.get(object(0).id).await, Err(StoreError::Poisoned(_)))
}

/// The task of the deferred setup: at moments of the seed, syncs the store, then makes a
/// barrier of its index's store, and acknowledges the puts answered before; until either
/// fails, or the machine closes the store.
async fn syncs(env: SimEnv, store: SegStore<SimEnv>, meta: LocalMeta<SimEnv>, log: Shared) {
    loop {
        if lock(&log).closing {
            return;
        }
        let Ok(draw) = env.random_u64() else {
            return;
        };
        let most = u64::try_from(SYNC_EVERY.as_micros()).unwrap_or(1);
        let pause = Duration::from_micros(draw % most);
        tokio::time::sleep(pause).await;
        let answered = lock(&log).answered.len();
        if store.sync().await.is_err() || meta.barrier().await.is_err() {
            return;
        }
        let mut log = lock(&log);
        log.acknowledge_answered(answered);
        log.syncs += 1;
    }
}

/// Notes a failure of the disk while the machine prepares the store, which only a disk
/// with faults since `mark` may cause, and stops the machine.
fn failed_by_disk(log: &Shared, mark: Mark, what: &str) -> io::Result<()> {
    let mut log = lock(log);
    if !log.faulty_since(mark) {
        log.violation(format!("before the opening, the disk failed: {what}"));
    }
    Err(io::Error::other(what.to_owned()))
}

/// The length of every segment file of the store, by number.
async fn segment_lengths(env: &SimEnv) -> io::Result<BTreeMap<u64, u64>> {
    let fs = env.fs().clone();
    env.blocking(move || {
        let mut lengths = BTreeMap::new();
        let entries = match fs.read_dir(Path::new(DIR)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(lengths),
            Err(error) => return Err(error),
        };
        for entry in entries {
            if let Some(number) = segment::parse_file_name(&entry.name) {
                let found = fs.metadata(&Path::new(DIR).join(&entry.name))?;
                lengths.insert(number, found.len);
            }
        }
        Ok(lengths)
    })
    .await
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
/// store stops, or the machine closes it.
async fn work(env: SimEnv, store: SegStore<SimEnv>, log: Shared) {
    loop {
        if lock(&log).closing {
            return;
        }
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
            log.answer(object.id, n);
            true
        }
        // Closed only by the machine, which closes it cleanly.
        Err(StoreError::Io(_) | StoreError::Poisoned(_) | StoreError::Closed) => false,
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
        (log.must_find(id), log.mark())
    };
    let got = store.get(id).await;
    let mut log = lock(log);
    match got {
        Ok(got) => log.got(n, got.as_ref(), must, "while running"),
        Err(StoreError::Corrupt { .. }) if !must => {}
        // A failed read stops nothing: go on.
        Err(StoreError::Io(_)) if log.faulty_since(mark) => {}
        // The index's store stops after a fault of the disk, until it is opened again.
        Err(ref error) if by_the_index(error) && log.faulty_since(log.session) => {}
        Err(StoreError::Poisoned(_) | StoreError::Closed) => return false,
        Err(error) => {
            log.violation(format!("while running: get of object {n}: {error}"));
            return false;
        }
    }
    true
}

/// Whether `error` is a failure of the index's store: a disk error whose cause is the
/// metadata store's.
fn by_the_index(error: &StoreError) -> bool {
    match error {
        StoreError::Io(error) => error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<urd_meta::MetaError>())
            .is_some(),
        _ => false,
    }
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
                    let meta = sim.read_file(HOST, &Path::new(META).join(LOCAL_FILE))?;
                    let used: u64 = segment_files(sim)?
                        .iter()
                        .map(|(_, bytes)| bytes.len() as u64)
                        .chain(meta.map(|bytes| bytes.len() as u64))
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
        log.flipped_since = true;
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
