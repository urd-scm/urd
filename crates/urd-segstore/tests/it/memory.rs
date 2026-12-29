//! A session's objects leave memory for the index: once the transaction that writes an
//! object's entry commits, the object is found through the index, as an object of an
//! earlier session is, and the mark below which the index is trusted moves to the mark that
//! transaction wrote, under the same lock. So what a session holds in memory stays bounded,
//! whatever it writes.
//!
//! A model of random sessions checks every object and the count after every step; then,
//! case by case: what memory holds, a get racing the indexer's commits, puts of objects
//! that left memory, a rebuild, an index that fails, a put that raced a flush; and the
//! deliberate bugs each case catches.
//!
//! `URD_SEGSTORE_SEEDS` sets how many seeds the model tries (16 by default).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use support::{DIR, Machine, Object, segment_path, write_file};
use tokio::task::JoinSet;
use urd_env::sim::{DiskFaults, SimEnv, SimRng};
use urd_env::{Env, File, Fs, OpenOptions};
use urd_meta::{Entry, Key, KeyRange, MemMeta, MetaBackend, MetaError, Outcome, Read, Txn, Write};
use urd_segstore::{Bug, Index, IndexOpen, Options, Put, Rebuild, Recovery, SegStore, StoreError};
use urd_types::Hash;
use urd_types::frame;

/// The prefix of the index's keys.
const PREFIX: &[u8] = b"objects/";

/// How long a slow read of [`Meta`] takes.
const SLOW_READ: Duration = Duration::from_millis(20);

/// A metadata store in memory, slowed down or failing on purpose.
#[derive(Clone, Debug)]
struct Meta {
    inner: MemMeta,
    /// How long after it is sent a transaction applies, and answers.
    late: Duration,
    /// How many transactions apply before every later one fails.
    left: Arc<AtomicI64>,
    /// Whether a read started now answers [`SLOW_READ`] later. It reads at once: what it
    /// answers is what the store held when it started.
    slow_reads: Arc<AtomicBool>,
    /// The reads of a single key so far.
    reads: Arc<AtomicU64>,
}

impl Meta {
    fn over(inner: &MemMeta) -> Self {
        Self {
            inner: inner.clone(),
            late: Duration::ZERO,
            left: Arc::new(AtomicI64::new(i64::MAX)),
            slow_reads: Arc::default(),
            reads: Arc::default(),
        }
    }

    fn late(mut self, late: Duration) -> Self {
        self.late = late;
        self
    }

    fn failing_after(self, txns: i64) -> Self {
        self.left.store(txns, Ordering::SeqCst);
        self
    }
}

impl MetaBackend for Meta {
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        let applies = self.left.fetch_sub(1, Ordering::SeqCst) > 0;
        let (inner, late) = (self.inner.clone(), self.late);
        async move {
            if !late.is_zero() {
                tokio::time::sleep(late).await;
            }
            if !applies {
                return Err(MetaError::Io(Arc::new(io::Error::other(
                    "failed on purpose",
                ))));
            }
            inner.txn(txn).await
        }
    }

    fn get(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Read<Option<Entry>>, MetaError>> + Send {
        let read = self.inner.get(key);
        let slow = self.slow_reads.load(Ordering::SeqCst);
        self.reads.fetch_add(1, Ordering::SeqCst);
        async move {
            let read = read.await;
            if slow {
                tokio::time::sleep(SLOW_READ).await;
            }
            read
        }
    }

    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, Entry)>>, MetaError>> + Send {
        self.inner.scan(range, limit)
    }
}

async fn open(env: &SimEnv, options: Options) -> (SegStore<SimEnv>, Recovery) {
    SegStore::open(env.clone(), Path::new(DIR), options)
        .await
        .unwrap()
}

/// The length of the frame of an object of `len` bytes.
fn frame_len(len: u64) -> u64 {
    (frame::HEADER_LEN + frame::TRAILER_LEN) as u64 + len
}

/// A disk whose every operation takes no time: the tasks meet at each one.
fn instant() -> DiskFaults {
    DiskFaults {
        min_latency: Duration::ZERO,
        max_latency: Duration::ZERO,
        min_sync_latency: Duration::ZERO,
        max_sync_latency: Duration::ZERO,
        ..DiskFaults::default()
    }
}

/// Makes the directory `path`: an event to find in the trace.
async fn mark(env: &SimEnv, path: &str) {
    let (fs, path) = (env.fs().clone(), Path::new(path).to_path_buf());
    env.blocking(move || fs.create_dir_all(&path))
        .await
        .unwrap();
}

/// The disk events of the machine between the marks `from` and `to`.
fn between(machine: &Machine, from: &str, to: &str) -> Vec<String> {
    let events = machine.disk_events(0);
    let at = |name: &str| {
        let start = format!("create_dir_all {name}");
        events
            .iter()
            .position(|event| event.starts_with(&start))
            .unwrap()
    };
    events[at(from)..at(to)].to_vec()
}

/// The events of `events` that change the disk or wait on it.
fn writes(events: &[String]) -> Vec<String> {
    events
        .iter()
        .filter(|event| {
            [
                "write ",
                "set_len ",
                "sync ",
                "sync_dir ",
                "rename ",
                "remove_",
            ]
            .iter()
            .any(|word| event.starts_with(word))
        })
        .cloned()
        .collect()
}

async fn put_all(store: &SegStore<SimEnv>, objects: &[Object]) {
    for object in objects {
        object.put(store).await.unwrap();
    }
}

/// Checks that `store` returns every object of `objects`, and that `contains` agrees.
async fn check(store: &SegStore<SimEnv>, objects: &[Object]) {
    for object in objects {
        assert_eq!(
            store.get(object.id).await.unwrap(),
            Some(object.stored()),
            "a get of {}",
            object.id
        );
        assert!(
            store.contains(object.id).await.unwrap(),
            "contains {}",
            object.id
        );
    }
}

/// Checks that `store` holds none of `objects`: no get answers them, not even as damage.
async fn check_gone(store: &SegStore<SimEnv>, objects: &[Object]) {
    for object in objects {
        assert_eq!(
            store.get(object.id).await.unwrap(),
            None,
            "a get of {}",
            object.id
        );
        assert!(
            !store.contains(object.id).await.unwrap(),
            "contains {}",
            object.id
        );
    }
}

/// Runs `test` on a machine whose disk has `faults`, and says what it found wrong: the
/// message of its first panic.
fn wrong(seed: u64, faults: DiskFaults, test: impl FnOnce(&mut Machine)) -> Option<String> {
    let mut machine = Machine::new(seed, faults);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(&mut machine)));
    result.err().map(|payload| {
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
            .unwrap_or_default()
    })
}

// The model.

fn seeds() -> u64 {
    std::env::var("URD_SEGSTORE_SEEDS")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(16)
}

/// What the model knows: the objects the store must return.
#[derive(Clone, Debug, Default)]
struct Model {
    /// The objects that are durable.
    durable: BTreeMap<Hash, Object>,
    /// In a store that defers its syncs, the objects answered since the last sync: a power
    /// cut may lose them.
    answered: BTreeMap<Hash, Object>,
    /// The number of the next new object.
    next: u64,
}

impl Model {
    fn count(&self) -> u64 {
        (self.durable.len() + self.answered.len()) as u64
    }

    fn all(&self) -> Vec<Object> {
        self.durable
            .values()
            .chain(self.answered.values())
            .cloned()
            .collect()
    }

    /// A new object, of 1 to 300 bytes.
    fn new_object(&mut self) -> Object {
        let n = self.next;
        self.next += 1;
        Object::numbered(n, 1 + usize::try_from(n * 7919 % 300).unwrap())
    }

    /// An object the store holds, if any, drawn by `rng`.
    fn any(&self, rng: &mut SimRng) -> Option<Object> {
        let all = self.all();
        (!all.is_empty()).then(|| all[rng.index(all.len())].clone())
    }

    /// Notes a put of `object` answered.
    fn answer(&mut self, object: Object, defer: bool) {
        if defer {
            self.answered.insert(object.id, object);
        } else {
            self.durable.insert(object.id, object);
        }
    }

    /// Notes that a sync, or a close, made every put answered durable.
    fn synced(&mut self) {
        self.durable.append(&mut self.answered);
    }
}

/// What happens to the index before a session of the model opens the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lose {
    /// Nothing.
    Keep,
    /// It is removed: the opening rebuilds it.
    Remove,
    /// Another store's index takes its place: the segments disagree with it.
    Swap,
}

/// How a session of the model ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Close,
    /// The power goes, the store open.
    Crash,
}

/// One session of the model.
#[derive(Clone, Debug)]
struct Session {
    label: String,
    options: Options,
    defer: bool,
    /// Whether the index's store works for the whole session.
    index_works: bool,
    lose: Lose,
    steps: usize,
    end: End,
}

/// The entries of another store's index, for [`Lose::Swap`].
type Swapped = Vec<(Key, Vec<u8>)>;

/// Makes a store of other objects in `/other`, with its own index, and gives the entries of
/// that index.
async fn other_index(env: &SimEnv) -> Swapped {
    let meta = MemMeta::new();
    let options = Options::default()
        .with_segment_size(2_000)
        .with_index(Index::new(meta.clone(), PREFIX));
    let (store, _) = SegStore::open(env.clone(), Path::new("/other"), options)
        .await
        .unwrap();
    let objects: Vec<Object> = (0..12)
        .map(|n| Object::numbered(500_000 + n, 150))
        .collect();
    put_all(&store, &objects).await;
    store.close().await;
    meta.scan(KeyRange::prefix(PREFIX), 10_000)
        .await
        .unwrap()
        .value
        .into_iter()
        .map(|(key, entry)| (key, entry.value))
        .collect()
}

/// Puts the entries `swapped` in place of the index in `meta`.
async fn swap_index(meta: &MemMeta, swapped: &Swapped) {
    Index::new(meta.clone(), PREFIX).remove().await.unwrap();
    for chunk in swapped.chunks(500) {
        let writes = chunk
            .iter()
            .map(|(key, value)| Write::Put(key.clone(), value.clone()))
            .collect();
        meta.txn(Txn::new(Vec::new(), writes)).await.unwrap();
    }
}

/// Checks every object of the model, and the count.
async fn check_model(store: &SegStore<SimEnv>, model: &Model, when: &str) {
    for object in model.all() {
        let got = store.get(object.id).await;
        assert!(
            matches!(&got, Ok(Some(stored)) if *stored == object.stored()),
            "{when}: a get of {} answered {:?}",
            object.id,
            got.map(|found| found.map(|stored| stored.bytes.len()))
        );
        assert!(
            store.contains(object.id).await.unwrap(),
            "{when}: contains {}",
            object.id
        );
    }
    assert_eq!(store.stats().objects, model.count(), "{when}: the count");
}

/// One step of a session: what it did.
async fn step(
    store: &SegStore<SimEnv>,
    model: &mut Model,
    rng: &mut SimRng,
    session: &Session,
) -> String {
    match rng.below(100) {
        0..40 => {
            let object = model.new_object();
            let put = object.put(store).await.unwrap();
            assert_eq!(put, Put::Stored, "a put of new {}", object.id);
            let what = format!("a put of {}", object.id);
            model.answer(object, session.defer);
            what
        }
        40..55 => match model.any(rng) {
            Some(object) => {
                let put = object.put(store).await.unwrap();
                assert_eq!(put, Put::AlreadyPresent, "a put again of {}", object.id);
                format!("a put again of {}", object.id)
            }
            None => "nothing to put again".to_owned(),
        },
        55..65 => {
            // New objects put at once, by several tasks.
            let objects: Vec<Object> = (0..2 + rng.below(5)).map(|_| model.new_object()).collect();
            let mut puts = JoinSet::new();
            for object in &objects {
                let (store, object) = (store.clone(), object.clone());
                puts.spawn(async move { object.put(&store).await.unwrap() });
            }
            while let Some(put) = puts.join_next().await {
                assert_eq!(put.unwrap(), Put::Stored);
            }
            let what = format!("{} puts at once", objects.len());
            for object in objects {
                model.answer(object, session.defer);
            }
            what
        }
        65..72 => {
            // One new object, put twice at once.
            let object = model.new_object();
            let (first, second) = (store.clone(), store.clone());
            let (a, b) = (object.clone(), object.clone());
            let one = tokio::spawn(async move { a.put(&first).await.unwrap() });
            let two = tokio::spawn(async move { b.put(&second).await.unwrap() });
            let answers = [one.await.unwrap(), two.await.unwrap()];
            assert!(answers.contains(&Put::Stored), "{answers:?}");
            let what = format!("two puts at once of {}", object.id);
            model.answer(object, session.defer);
            what
        }
        72..85 => {
            store.sync().await.unwrap();
            model.synced();
            if session.index_works {
                let held = store.held();
                assert_eq!(
                    (held.objects, held.foreign),
                    (0, 0),
                    "after a flush, every object left memory: {held:?}"
                );
            }
            "a sync".to_owned()
        }
        _ => {
            let never = Object::numbered(1_000_000 + model.next, 20);
            assert_eq!(store.get(never.id).await.unwrap(), None);
            assert!(!store.contains(never.id).await.unwrap());
            "a get of an object never put".to_owned()
        }
    }
}

/// Runs `session` from `model`, on the store whose index is in `meta`.
async fn run_session(
    env: SimEnv,
    meta: MemMeta,
    swapped: Swapped,
    mut model: Model,
    mut rng: SimRng,
    session: Session,
) -> (Model, SimRng) {
    match session.lose {
        Lose::Keep => {}
        Lose::Remove => Index::new(meta.clone(), PREFIX).remove().await.unwrap(),
        Lose::Swap => swap_index(&meta, &swapped).await,
    }
    let label = &session.label;
    let (store, report) = open(&env, session.options.clone()).await;
    // After a power cut, what a store that defers answered since its last sync may be lost:
    // what the store finds of it is durable now.
    for object in std::mem::take(&mut model.answered).into_values() {
        if store.get(object.id).await.unwrap().is_some() {
            model.durable.insert(object.id, object);
        }
    }
    check_model(
        &store,
        &model,
        &format!("{label}, opened {:?}", report.index),
    )
    .await;
    for n in 0..session.steps {
        let what = step(&store, &mut model, &mut rng, &session).await;
        check_model(&store, &model, &format!("{label}, step {n}: {what}")).await;
    }
    match session.end {
        End::Close => {
            store.close().await;
            model.synced();
        }
        End::Crash => std::mem::forget(store),
    }
    (model, rng)
}

/// Runs the model for `seed`, with `bug`: random sessions of puts, puts again, gets,
/// contains, syncs (each a flush of the index), on small segments that seal often and an
/// index whose lag is small, so that objects leave memory often; sessions end in a close or
/// a power cut, and the next may find its index removed or another store's, or have an
/// index whose store fails partway. Says what it found wrong.
fn model(seed: u64, bug: Bug) -> Option<String> {
    wrong(seed, instant(), move |machine| {
        let mut rng = machine.sim.rng("model");
        let defer = seed % 2 == 1;
        let meta = MemMeta::new();
        let swapped = machine.run(|env| async move { other_index(&env).await });
        let mut model = Model::default();
        let sessions = 6 + rng.below(4);
        for n in 0..sessions {
            let lose = match rng.below(100) {
                _ if n == 0 => Lose::Keep,
                0..15 => Lose::Remove,
                15..25 => Lose::Swap,
                _ => Lose::Keep,
            };
            let index_works = n == 0 || !rng.chance(0.2);
            let index = if index_works {
                Index::new(meta.clone(), PREFIX)
            } else {
                let after = i64::try_from(rng.below(4)).unwrap();
                Index::new(Meta::over(&meta).failing_after(after), PREFIX)
            };
            let options = Options::default()
                .with_segment_size([600, 2_000, 8_000][rng.index(3)])
                .with_index_lag([0, 300, 2_000][rng.index(3)])
                .with_defer(defer)
                .with_bug(bug)
                .with_index(index);
            let end = if rng.chance(0.3) {
                End::Crash
            } else {
                End::Close
            };
            let session = Session {
                label: format!("seed {seed}, session {n}"),
                options,
                defer,
                index_works,
                lose,
                steps: 15 + rng.index(30),
                end,
            };
            let (meta, swapped) = (meta.clone(), swapped.clone());
            (model, rng) =
                machine.run(move |env| run_session(env, meta, swapped, model, rng, session));
            if end == End::Crash {
                machine.crash();
            }
        }
    })
}

#[test]
fn the_model_holds_over_random_sessions() {
    for seed in 0..seeds() {
        if let Some(why) = model(seed, Bug::None) {
            panic!("seed {seed}: {why}");
        }
    }
}

// What memory holds.

/// The objects of 100 bytes that fit in the lag of [`leaving_is_observable`].
const LAG_FRAMES: usize = 10;

/// A long session in which objects leave memory: after each flush memory holds none, and
/// across the session never more than the index lag's worth of frames, and the one put
/// that passed it.
fn leaving_is_observable(bug: Bug) -> Option<String> {
    let options = Options::default().with_bug(bug);
    wrong(30, DiskFaults::default(), move |machine| {
        machine.run(move |env| async move {
            let meta = MemMeta::new();
            let lag = LAG_FRAMES as u64 * frame_len(100);
            let options = options
                .with_index(Index::new(meta, PREFIX))
                .with_index_lag(lag);
            let (store, _) = open(&env, options.clone()).await;
            let objects: Vec<Object> = (0..2_000).map(|n| Object::numbered(n, 100)).collect();
            let mut most = 0;
            for (n, object) in objects.iter().enumerate() {
                assert_eq!(object.put(&store).await.unwrap(), Put::Stored);
                most = most.max(store.held().objects);
                if (n + 1) % 250 == 0 {
                    store.sync().await.unwrap();
                    let held = store.held();
                    assert_eq!(held.objects, 0, "after a flush: {held:?}");
                }
            }
            assert!(
                most <= LAG_FRAMES + 1,
                "{most} objects held at most, for a lag of {LAG_FRAMES} frames"
            );
            check(&store, &objects).await;
            assert_eq!(store.stats().objects, 2_000);
            store.close().await;
            let (store, report) = open(&env, options).await;
            assert_eq!((report.objects, report.scanned), (2_000, 0));
            check(&store, &objects[..50]).await;
            store.close().await;
        });
    })
}

#[test]
fn objects_leave_memory_at_each_flush_and_stay_within_the_index_lag() {
    assert_eq!(leaving_is_observable(Bug::None), None);
}

#[test]
fn a_store_without_a_working_index_keeps_every_object_in_memory() {
    assert_eq!(failed_index_keeps_objects(Bug::None), None);
    let mut machine = Machine::new(37, DiskFaults::default());
    machine.run(|env| async move {
        // No index at all.
        let (store, _) = open(&env, Options::default()).await;
        let objects: Vec<Object> = (0..30).map(|n| Object::numbered(n, 100)).collect();
        put_all(&store, &objects).await;
        store.sync().await.unwrap();
        assert_eq!(store.held().objects, 30);
        check(&store, &objects).await;
        store.close().await;
    });
}

// A get racing the indexer.

/// The most recent objects a getter of [`race`] reads.
const RECENT: usize = 8;

/// Gets and contains of the most recent objects acknowledged, by several tasks, while a
/// task puts and the indexer commits after every few puts; on disks whose operations take
/// no time (the tasks meet at each) or 10 to 200 µs, with one to five getters and lags of
/// one to eight frames, over the seeds. Says the first object not found.
fn race(bug: Bug) -> Option<String> {
    let options = Options::default().with_bug(bug);
    (0..12).find_map(|seed| {
        let faults = if seed % 3 == 0 {
            DiskFaults {
                min_latency: Duration::from_micros(10),
                max_latency: Duration::from_micros(200),
                min_sync_latency: Duration::from_micros(10),
                max_sync_latency: Duration::from_micros(200),
                ..DiskFaults::default()
            }
        } else {
            instant()
        };
        let options = options.clone();
        wrong(seed, faults, move |machine| {
            machine.run(move |env| async move {
                let getters = 1 + usize::try_from(seed % 5).unwrap();
                let lag = (1 + seed % 8) * frame_len(100);
                let options = options
                    .with_index(Index::new(MemMeta::new(), PREFIX))
                    .with_index_lag(lag);
                let (store, _) = open(&env, options).await;
                // One object first, so that the getters always have one to read: on a disk
                // whose operations take no time, the simulated time does not pass while the
                // puts run, and a getter asleep would sleep until they end.
                let first = Object::numbered(0, 100);
                first.put(&store).await.unwrap();
                let acknowledged = Arc::new(Mutex::new(vec![first]));
                let done = Arc::new(AtomicBool::new(false));
                let missed: Arc<Mutex<Vec<String>>> = Arc::default();
                let gets = Arc::new(AtomicU64::new(0));
                let mut tasks = JoinSet::new();
                for getter in 0..getters {
                    let (store, acknowledged) = (store.clone(), acknowledged.clone());
                    let (done, missed, gets) = (done.clone(), missed.clone(), gets.clone());
                    tasks.spawn(async move {
                        let mut turn = getter;
                        while !done.load(Ordering::SeqCst) {
                            let recent: Vec<Object> = {
                                let all = acknowledged.lock().unwrap();
                                all.iter().rev().take(RECENT).cloned().collect()
                            };
                            turn += 1;
                            let object = &recent[turn % recent.len()];
                            gets.fetch_add(1, Ordering::SeqCst);
                            let got = store.get(object.id).await;
                            if !matches!(&got, Ok(Some(stored)) if *stored == object.stored()) {
                                missed.lock().unwrap().push(format!(
                                    "seed {seed}: a get of {} answered {:?}",
                                    object.id,
                                    got.map(|found| found.is_some())
                                ));
                                return;
                            }
                            if !matches!(store.contains(object.id).await, Ok(true)) {
                                missed
                                    .lock()
                                    .unwrap()
                                    .push(format!("seed {seed}: contains {}", object.id));
                                return;
                            }
                            // A get answered from the index alone waits for nothing: the
                            // other tasks run here.
                            tokio::task::yield_now().await;
                        }
                    });
                }
                for n in 1..300 {
                    let object = Object::numbered(n, 100);
                    assert_eq!(object.put(&store).await.unwrap(), Put::Stored);
                    acknowledged.lock().unwrap().push(object);
                }
                done.store(true, Ordering::SeqCst);
                while let Some(task) = tasks.join_next().await {
                    task.unwrap();
                }
                store.close().await;
                let missed = missed.lock().unwrap().clone();
                assert!(
                    missed.is_empty(),
                    "{} missed, first {:?}",
                    missed.len(),
                    missed[0]
                );
                let gets = gets.load(Ordering::SeqCst);
                assert!(gets >= 300, "seed {seed}: only {gets} gets beside the puts");
            });
        })
    })
}

#[test]
fn a_get_while_the_indexer_commits_finds_the_object() {
    assert_eq!(race(Bug::None), None);
}

/// Objects are found while the transaction that writes their entries is under way: they
/// leave memory only once it commits.
fn found_while_entries_are_written(bug: Bug) -> Option<String> {
    let options = Options::default().with_bug(bug);
    wrong(34, DiskFaults::default(), move |machine| {
        machine.run(move |env| async move {
            let meta = Meta::over(&MemMeta::new()).late(Duration::from_millis(50));
            let (store, _) = open(&env, options.with_index(Index::new(meta, PREFIX))).await;
            let objects: Vec<Object> = (0..20).map(|n| Object::numbered(n, 100)).collect();
            put_all(&store, &objects).await;
            let flushing = {
                let store = store.clone();
                tokio::spawn(async move { store.sync().await })
            };
            tokio::time::sleep(Duration::from_millis(10)).await;
            check(&store, &objects).await;
            flushing.await.unwrap().unwrap();
            assert_eq!(store.held().objects, 0);
            check(&store, &objects).await;
            store.close().await;
        });
    })
}

#[test]
fn objects_are_found_while_their_entries_are_written() {
    assert_eq!(found_while_entries_are_written(Bug::None), None);
}

// Puts of objects that left memory.

/// Puts again of objects that left memory answer that they are there and write nothing,
/// once their frames are read and checked.
fn re_put_writes_nothing(bug: Bug) -> Option<String> {
    let options = Options::default().with_bug(bug);
    wrong(31, DiskFaults::default(), move |machine| {
        machine.run(move |env| async move {
            let options = options.with_index(Index::new(MemMeta::new(), PREFIX));
            let (store, _) = open(&env, options).await;
            let objects: Vec<Object> = (0..10).map(|n| Object::numbered(n, 300)).collect();
            put_all(&store, &objects).await;
            store.sync().await.unwrap();
            assert_eq!(store.held().objects, 0, "the objects left memory");
            mark(&env, "/putting").await;
            for object in &objects {
                assert_eq!(object.put(&store).await.unwrap(), Put::AlreadyPresent);
            }
            mark(&env, "/put").await;
            let held = store.held();
            assert_eq!((held.checked_puts, held.objects), (10, 0), "{held:?}");
            assert_eq!(store.stats().objects, 10);
            store.close().await;
        });
        let written = writes(&between(machine, "/putting", "/put"));
        assert_eq!(written, Vec::<String>::new());
    })
}

#[test]
fn a_put_of_an_object_that_left_memory_writes_nothing() {
    assert_eq!(re_put_writes_nothing(Bug::None), None);
}

/// Flips the byte at `at` of segment `number`.
async fn flip(env: &SimEnv, number: u64, at: u64) {
    let fs = env.fs().clone();
    env.blocking(move || {
        let file = fs.open(&segment_path(number), &OpenOptions::read_write())?;
        let mut byte = [0];
        file.read_exact_at(&mut byte, at)?;
        file.write_all_at(&[!byte[0]], at)?;
        file.sync_data()
    })
    .await
    .unwrap();
}

/// A frame of an object that left memory, damaged, is replaced by a put of it; the new copy
/// leaves memory in its turn, and is found; the count stays exact throughout.
fn damaged_frame_replaced(bug: Bug) -> Option<String> {
    let options = Options::default().with_bug(bug);
    wrong(32, DiskFaults::default(), move |machine| {
        machine.run(move |env| async move {
            let (a, b) = (Object::numbered(1, 300), Object::numbered(2, 300));
            let options = options.with_index(Index::new(MemMeta::new(), PREFIX));
            let (store, _) = open(&env, options.clone()).await;
            put_all(&store, &[a.clone(), b.clone()]).await;
            store.sync().await.unwrap();
            assert_eq!(store.held().objects, 0);
            // A byte of the payload of `a` flips, after `a` left memory.
            flip(&env, 1, 16 + 100).await;
            assert!(matches!(
                store.get(a.id).await,
                Err(StoreError::Corrupt { .. })
            ));
            assert_eq!(a.put(&store).await.unwrap(), Put::Stored);
            assert_eq!(store.stats().objects, 2, "with the new copy in memory");
            assert_eq!(store.get(a.id).await.unwrap(), Some(a.stored()));
            store.sync().await.unwrap();
            assert_eq!(store.held().objects, 0);
            assert_eq!(store.stats().objects, 2, "with the new copy indexed");
            assert_eq!(
                store.get(a.id).await.unwrap(),
                Some(a.stored()),
                "a get of the new copy, through the index"
            );
            assert_eq!(a.put(&store).await.unwrap(), Put::AlreadyPresent);
            store.close().await;
            let (store, report) = open(&env, options).await;
            assert_eq!((report.objects, report.scanned), (2, 0));
            check(&store, &[a, b]).await;
            store.close().await;
        });
    })
}

#[test]
fn a_damaged_frame_of_an_object_that_left_memory_is_replaced() {
    assert_eq!(damaged_frame_replaced(Bug::None), None);
}

/// A put that read the index slowly, and found its object absent, while another put of it
/// was answered and its entry written: its frame is a second copy, which the index counts
/// once.
fn raced_put_counted_once(bug: Bug) -> Option<String> {
    let options = Options::default().with_bug(bug);
    wrong(33, DiskFaults::default(), move |machine| {
        machine.run(move |env| async move {
            let meta = Meta::over(&MemMeta::new());
            let options = options
                .with_index(Index::new(meta.clone(), PREFIX))
                .with_index_lag(0);
            // A first session leaves the index a mark: from then on, a put reads the index.
            let (store, _) = open(&env, options.clone()).await;
            Object::numbered(0, 100).put(&store).await.unwrap();
            store.close().await;
            let (store, _) = open(&env, options.clone()).await;
            let a = Object::numbered(1, 100);
            meta.slow_reads.store(true, Ordering::SeqCst);
            let slow = {
                let (store, a) = (store.clone(), a.clone());
                tokio::spawn(async move { a.put(&store).await.unwrap() })
            };
            // The slow put starts its read.
            tokio::task::yield_now().await;
            meta.slow_reads.store(false, Ordering::SeqCst);
            assert_eq!(a.put(&store).await.unwrap(), Put::Stored);
            store.sync().await.unwrap();
            assert_eq!(store.held().objects, 0, "`a` left memory");
            let late = slow.await.unwrap();
            store.sync().await.unwrap();
            assert_eq!(store.stats().objects, 2, "the slow put answered {late:?}");
            check(&store, std::slice::from_ref(&a)).await;
            store.close().await;
            let (store, report) = open(&env, options).await;
            assert_eq!(report.objects, 2, "the slow put answered {late:?}");
            store.close().await;
        });
    })
}

#[test]
fn a_put_that_raced_a_flush_is_counted_once() {
    assert_eq!(raced_put_counted_once(Bug::None), None);
}

// A rebuild, and an index that fails.

/// Nine objects of 150 bytes, three to a segment of 800 bytes.
fn nine(base: u64) -> Vec<Object> {
    (base..base + 9).map(|n| Object::numbered(n, 150)).collect()
}

/// The bytes of segment `number` of a store of `objects` made in another directory, in
/// segments of 800 bytes.
async fn other_store_segment(env: &SimEnv, objects: &[Object], number: u64) -> Vec<u8> {
    let dir = Path::new("/other");
    let (store, _) = SegStore::open(env.clone(), dir, Options::default().with_segment_size(800))
        .await
        .unwrap();
    put_all(&store, objects).await;
    store.close().await;
    let (fs, path) = (
        env.fs().clone(),
        dir.join(urd_segstore::segment::file_name(number)),
    );
    env.blocking(move || {
        let file = fs.open(&path, &OpenOptions::read_only())?;
        let mut bytes = vec![0; usize::try_from(file.len()?).unwrap()];
        file.read_exact_at(&mut bytes, 0)?;
        Ok::<_, io::Error>(bytes)
    })
    .await
    .unwrap()
}

/// A rebuild over another store's segments keeps the objects it found in memory until the
/// index is cleared and their entries written: while that is under way, they are found,
/// and nothing of the old index answers.
fn rebuild_keeps_objects_until_cleared(bug: Bug) -> Option<String> {
    let options = Options::default().with_bug(bug);
    wrong(35, DiskFaults::default(), move |machine| {
        machine.run(move |env| async move {
            let meta = MemMeta::new();
            let (ours, theirs) = (nine(0), nine(100));
            let small = Options::default()
                .with_segment_size(800)
                .with_index(Index::new(meta.clone(), PREFIX));
            let (store, _) = open(&env, small).await;
            put_all(&store, &ours).await;
            store.close().await;
            for number in 1..=3 {
                let bytes = other_store_segment(&env, &theirs, number).await;
                write_file(&env, segment_path(number), bytes).await.unwrap();
            }
            let late = Meta::over(&meta).late(Duration::from_millis(50));
            let options = options
                .with_segment_size(800)
                .with_index(Index::new(late, PREFIX));
            let (store, report) = open(&env, options).await;
            assert!(
                matches!(report.index, IndexOpen::Rebuild(Rebuild::Disagrees(_))),
                "{report:?}"
            );
            let flushing = {
                let store = store.clone();
                tokio::spawn(async move { store.sync().await })
            };
            tokio::time::sleep(Duration::from_millis(10)).await;
            check(&store, &theirs).await;
            check_gone(&store, &ours).await;
            flushing.await.unwrap().unwrap();
            assert_eq!(store.held().objects, 0);
            check(&store, &theirs).await;
            check_gone(&store, &ours).await;
            assert_eq!(store.stats().objects, 9);
            store.close().await;
        });
    })
}

#[test]
fn a_rebuild_keeps_its_objects_in_memory_until_its_clearing_commits() {
    assert_eq!(rebuild_keeps_objects_until_cleared(Bug::None), None);
}

/// A store whose index fails keeps every object in memory.
fn failed_index_keeps_objects(bug: Bug) -> Option<String> {
    let options = Options::default().with_bug(bug);
    wrong(36, DiskFaults::default(), move |machine| {
        machine.run(move |env| async move {
            // Every transaction fails: the first is a flush of frames, at the first sync.
            let failing = Meta::over(&MemMeta::new()).failing_after(0);
            let (store, _) = open(&env, options.with_index(Index::new(failing, PREFIX))).await;
            let objects: Vec<Object> = (0..30).map(|n| Object::numbered(n, 100)).collect();
            put_all(&store, &objects[..15]).await;
            store.sync().await.unwrap();
            put_all(&store, &objects[15..]).await;
            store.sync().await.unwrap();
            check(&store, &objects).await;
            assert_eq!(store.held().objects, 30, "every object stays in memory");
            assert_eq!(store.stats().objects, 30);
            store.close().await;
        });
    })
}

/// A frame of `object` that this version can't read: its codec is one it doesn't decode.
fn foreign_frame(object: &Object) -> Vec<u8> {
    let frame = frame::Frame {
        id: object.id,
        tag: object.ty.tag(),
        codec: frame::Codec::ZstdDict,
        raw_len: 100,
        payload: b"no dictionary here",
    };
    let mut out = Vec::new();
    frame::encode(&frame, &mut out).unwrap();
    out
}

#[test]
fn an_id_held_only_in_a_foreign_frame_leaves_memory_once_indexed() {
    let mut machine = Machine::new(38, DiskFaults::default());
    machine.run(|env| async move {
        let options = Options::default().with_index(Index::new(MemMeta::new(), PREFIX));
        let (a, b) = (Object::numbered(1, 100), Object::numbered(2, 100));
        let (store, _) = open(&env, options.clone()).await;
        b.put(&store).await.unwrap();
        let end = store.stats().bytes;
        store.close().await;
        // A frame of `a` that this version can't read follows the mark.
        let (fs, foreign) = (env.fs().clone(), foreign_frame(&a));
        env.blocking(move || {
            let file = fs.open(&segment_path(1), &OpenOptions::read_write())?;
            file.write_all_at(&foreign, end)?;
            file.sync_data()
        })
        .await
        .unwrap();
        let (store, report) = open(&env, options).await;
        assert_eq!((report.foreign, store.held().foreign), (1, 1));
        store.sync().await.unwrap();
        assert_eq!(store.held().foreign, 0);
        assert!(matches!(
            store.get(a.id).await,
            Err(StoreError::Unsupported { id }) if id == a.id
        ));
        assert!(!store.contains(a.id).await.unwrap());
        check(&store, std::slice::from_ref(&b)).await;
        // A put of it stores a copy this version reads, which leaves memory in its turn.
        assert_eq!(a.put(&store).await.unwrap(), Put::Stored);
        store.sync().await.unwrap();
        assert_eq!(store.held().objects, 0);
        check(&store, &[a, b]).await;
        assert_eq!(store.stats().objects, 2);
        store.close().await;
    });
}

#[test]
fn an_id_held_only_in_a_foreign_frame_is_unsupported_once_a_rebuild_indexed_it() {
    // A rebuild trusts only the entries it writes, and keeps the filter of their ids: the id
    // of a foreign frame is among them, so that a get of it asks the index, which says it is
    // held in a frame this version can't read.
    let mut machine = Machine::new(40, DiskFaults::default());
    machine.run(|env| async move {
        let (a, b) = (Object::numbered(1, 100), Object::numbered(2, 100));
        let options = Options::default().with_index(Index::new(MemMeta::new(), PREFIX));
        let (store, _) = open(&env, options).await;
        b.put(&store).await.unwrap();
        let end = store.stats().bytes;
        store.close().await;
        let (fs, foreign) = (env.fs().clone(), foreign_frame(&a));
        env.blocking(move || {
            let file = fs.open(&segment_path(1), &OpenOptions::read_write())?;
            file.write_all_at(&foreign, end)?;
            file.sync_data()
        })
        .await
        .unwrap();
        // An index that holds nothing: the opening rebuilds it.
        let options = Options::default().with_index(Index::new(MemMeta::new(), PREFIX));
        let (store, report) = open(&env, options).await;
        assert_eq!((report.foreign, store.held().foreign), (1, 1));
        store.sync().await.unwrap();
        assert_eq!(store.held().foreign, 0);
        assert!(matches!(
            store.get(a.id).await,
            Err(StoreError::Unsupported { id }) if id == a.id
        ));
        assert!(!store.contains(a.id).await.unwrap());
        check(&store, std::slice::from_ref(&b)).await;
        store.close().await;
    });
}

#[test]
fn a_location_read_while_a_later_copy_left_memory_is_not_kept() {
    let mut machine = Machine::new(39, DiskFaults::default());
    machine.run(|env| async move {
        let meta = Meta::over(&MemMeta::new());
        let options = Options::default().with_index(Index::new(meta.clone(), PREFIX));
        let (a, b) = (Object::numbered(1, 300), Object::numbered(2, 300));
        let (store, _) = open(&env, options).await;
        put_all(&store, &[a.clone(), b.clone()]).await;
        store.sync().await.unwrap();
        // A byte of `a` flips; a get reads the entry of that copy, slowly.
        flip(&env, 1, 16 + 100).await;
        meta.slow_reads.store(true, Ordering::SeqCst);
        let slow = {
            let (store, id) = (store.clone(), a.id);
            tokio::spawn(async move { store.get(id).await })
        };
        tokio::task::yield_now().await;
        meta.slow_reads.store(false, Ordering::SeqCst);
        // Meanwhile a put replaces the copy, and the new one leaves memory.
        assert_eq!(a.put(&store).await.unwrap(), Put::Stored);
        store.sync().await.unwrap();
        assert_eq!(store.held().objects, 0);
        let first = slow.await.unwrap();
        assert!(
            matches!(first, Err(StoreError::Corrupt { .. })),
            "the slow get read the damaged copy: {first:?}"
        );
        // Later gets find the new copy, through the index.
        assert_eq!(store.get(a.id).await.unwrap(), Some(a.stored()));
        check(&store, &[a, b]).await;
        store.close().await;
    });
}

// The filter of a session's own ids.

/// Puts of new objects, gets of missing ones, and puts again, in a session that opened its
/// index holding nothing, or holding an earlier session's objects; the reads of the index
/// each makes, once objects left memory.
fn own_ids(bug: Bug) -> Option<String> {
    let options = Options::default().with_bug(bug);
    wrong(40, DiskFaults::default(), move |machine| {
        machine.run(move |env| async move {
            let meta = Meta::over(&MemMeta::new());
            let options = options.with_index(Index::new(meta.clone(), PREFIX));
            let reads = || meta.reads.load(Ordering::SeqCst);
            let objects: Vec<Object> = (0..300).map(|n| Object::numbered(n, 100)).collect();
            // A new store: its index holds nothing.
            let (store, _) = open(&env, options.clone()).await;
            put_all(&store, &objects[..100]).await;
            store.sync().await.unwrap();
            assert_eq!(store.held().objects, 0);
            let before = reads();
            put_all(&store, &objects[100..200]).await;
            check_gone(&store, &objects[200..210]).await;
            assert_eq!(
                reads(),
                before,
                "new objects, in a session that wrote every entry"
            );
            for object in &objects[..100] {
                assert_eq!(object.put(&store).await.unwrap(), Put::AlreadyPresent);
            }
            assert!(
                reads() >= before + 100,
                "objects the session wrote are read"
            );
            store.close().await;
            // The next session: the index holds the objects of the first.
            let (store, _) = open(&env, options).await;
            put_all(&store, &objects[200..250]).await;
            store.sync().await.unwrap();
            let before = reads();
            put_all(&store, &objects[250..]).await;
            assert!(
                reads() >= before + 50,
                "new objects, beside an earlier session's"
            );
            for object in &objects[..200] {
                assert_eq!(object.put(&store).await.unwrap(), Put::AlreadyPresent);
            }
            check(&store, &objects).await;
            assert_eq!(store.stats().objects, 300);
            store.close().await;
        });
    })
}

#[test]
fn a_session_that_wrote_every_entry_reads_no_index_for_a_new_object() {
    assert_eq!(own_ids(Bug::None), None);
}

// The deliberate bugs.

/// A check that a deliberate bug breaks: what it found wrong with stores that have this
/// bug, if anything.
type BugCheck = fn(Bug) -> Option<String>;

/// The model over a few seeds, as a check of a bug.
fn a_few_sessions(bug: Bug) -> Option<String> {
    (0..4).find_map(|seed| model(seed, bug))
}

/// Each bug of leaving memory, and the check that catches it.
const BUGS: [(Bug, BugCheck); 13] = [
    (Bug::LeaveBeforeCommit, found_while_entries_are_written),
    (Bug::MarkNotLifted, leaving_is_observable),
    (Bug::MarkNotLifted, a_few_sessions),
    (Bug::MarkLiftedLate, race),
    (Bug::CountLeftTwice, damaged_frame_replaced),
    (Bug::RebuildLeavesEarly, rebuild_keeps_objects_until_cleared),
    (Bug::RePutWithoutIndex, re_put_writes_nothing),
    (Bug::DropOnFailure, failed_index_keeps_objects),
    (Bug::DropOnFailure, a_few_sessions),
    (Bug::StaleAbsent, raced_put_counted_once),
    (Bug::IndexerTrustsOpenMark, raced_put_counted_once),
    (Bug::LookedUpKept, damaged_frame_replaced),
    (Bug::OwnIdsOverOthers, own_ids),
];

#[test]
fn the_deliberate_bugs_of_leaving_memory_are_caught() {
    let mut missed = Vec::new();
    for (bug, check) in BUGS {
        match check(bug) {
            Some(why) => println!("{bug:?}: caught: {why}"),
            None => missed.push(bug),
        }
    }
    assert_eq!(missed, Vec::new(), "not caught");
}

#[test]
fn the_checks_of_the_deliberate_bugs_pass_without_them() {
    for (bug, check) in BUGS {
        assert_eq!(check(Bug::None), None, "the check of {bug:?}");
    }
}
