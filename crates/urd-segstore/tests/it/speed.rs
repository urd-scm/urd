//! The memory and the time of the store on a real disk, with its index in a metadata store
//! on the same disk: printed, not asserted, since a machine shared with other work gives
//! times that vary. Run by hand in release, one at a time:
//!
//! ```text
//! cargo test --release -p urd-segstore --test it -- --ignored --nocapture \
//!   --test-threads 1 speed::<name>
//! ```
//!
//! What they make goes under the build's folder for tests (`CARGO_TARGET_TMPDIR`,
//! `segstore-speed/`), and is removed after. The load of the machine is printed beside each
//! figure. `URD_SEGSTORE_RUNS` sets the runs of the timed ones (5 by default), and
//! `URD_SEGSTORE_CASE` the cases of the puts, by a part of their names.
//!
//! - `a_long_session_holds_flat_memory`: 5,000,000 puts of objects of 100 bytes by 64
//!   tasks, the index lag at its default; for each million, the most the store held in
//!   memory (counted from its maps, every 20 ms) and the memory of the process;
//! - `gets_of_objects_out_of_memory`: gets of objects written earlier in the session, after
//!   a sync, against gets of objects of an earlier session, with the page cache warm;
//! - `puts_of_new_objects_that_defer`: 100,000 puts of 1 KiB in a store that defers its
//!   syncs, then a sync and a barrier of the index's store, as a repository makes them: one
//!   after the other and by 16 tasks, in a new store and in one whose index holds objects
//!   already; and in a new store with a sync every 10,000 puts, after which the objects
//!   synced leave memory.
//!
//! These read the store of a repository that `URD_SEGSTORE_STORE` names (`.urd/store`, as
//! `urd` makes it), and leave it as it is:
//!
//! - `the_store_of_a_repository_by_type`: per type of object, the frames, how many are
//!   compressed, the bytes they take and the bytes they would take whole;
//! - `the_levels_of_zstd_on_the_objects_of_a_repository`: one object in
//!   `URD_SEGSTORE_SAMPLE` (8 by default) of the types `URD_SEGSTORE_TYPES` names
//!   (`Content` by default; `Tree,TreeShard` for the nodes of trees), compressed one by one
//!   at each level of `URD_SEGSTORE_LEVELS`, on one thread: the ratio with the store's rule
//!   (compressed only if that saves an eighth) and with every object compressed, and the
//!   speeds of writing and reading, in MB of whole bytes a second;
//! - `gets_of_contents_of_a_repository`: 10,000 contents spread over the order of their ids
//!   (the same in two stores of the same contents, whatever their order), got one
//!   after the other by a store open for reading, warm; it writes their blob ids (the SHA-1
//!   of a header and the bytes) to `segstore-speed/gets-of-contents/blobs`, for a reader of
//!   blobs to time beside;
//! - `recovery_scans_frames_written_compressed_and_whole`: about 1 GiB of the contents,
//!   written to a store that compresses and to one that does not, then each opened without
//!   an index, which scans every segment, warm, in turns.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a measurement, which may panic on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "a measurement on a real disk: its folder, its clock and the load of the machine"
)]
#![allow(
    clippy::cast_precision_loss,
    reason = "counts and sizes shown as rates"
)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::task::JoinSet;
use tokio::time::Instant;
use urd_env::RealEnv;
use urd_meta::{LocalMeta, LocalOptions};
use urd_segstore::{Index, Options, Put, SegStore, segment};
use urd_types::Hash;
use urd_types::frame::{self, Codec, Frame};
use urd_types::object::ObjectType;

/// The prefix of the index's keys.
const PREFIX: &[u8] = b"objects/";

fn runs() -> usize {
    std::env::var("URD_SEGSTORE_RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(5)
}

/// The load of the machine: the averages over 1, 5 and 15 minutes.
fn load() -> String {
    std::fs::read_to_string("/proc/loadavg").map_or_else(
        |_| "unknown".to_owned(),
        |text| {
            text.split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ")
        },
    )
}

/// A line of `/proc/self/status`, in MiB.
fn memory(field: &str) -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find(|line| line.starts_with(field))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|kib| kib.parse::<f64>().ok())
        .map_or(0.0, |kib| kib / 1024.0)
}

fn mib(bytes: usize) -> f64 {
    bytes as f64 / f64::from(1 << 20)
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

fn us(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000_000.0
}

/// The object numbered `n`, of `len` bytes, at least 8: its id and its bytes.
fn object(n: u64, len: usize) -> (Hash, Vec<u8>) {
    let mut bytes: Vec<u8> = n.to_le_bytes().iter().copied().cycle().take(len).collect();
    for (byte, i) in bytes.iter_mut().zip(0_u8..).skip(8) {
        *byte = byte.wrapping_add(i);
    }
    (ObjectType::Content.hash(&bytes), bytes)
}

/// Puts the object numbered `n`, of `len` bytes, which must be new.
async fn put_new(store: &SegStore<RealEnv>, n: u64, len: usize) {
    let (id, bytes) = object(n, len);
    let put = store.put(id, ObjectType::Content.tag(), &bytes).await;
    assert_eq!(put.unwrap(), Put::Stored);
}

/// An empty directory `name` under the build's folder for tests.
fn fresh(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("segstore-speed")
        .join(name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// Opens the store in `dir/objects`, with its index in the metadata store in `dir/meta`;
/// both defer if `defer`, as in a repository.
async fn open(env: &RealEnv, dir: &Path, defer: bool) -> (SegStore<RealEnv>, LocalMeta<RealEnv>) {
    let meta_options = LocalOptions {
        defer,
        ..LocalOptions::default()
    };
    let meta = LocalMeta::open(env.clone(), &dir.join("meta"), meta_options)
        .await
        .unwrap();
    let options = Options::default()
        .with_index(Index::new(meta.clone(), PREFIX))
        .with_defer(defer);
    let (store, _) = SegStore::open(env.clone(), &dir.join("objects"), options)
        .await
        .unwrap();
    (store, meta)
}

async fn close(store: SegStore<RealEnv>, meta: LocalMeta<RealEnv>) {
    store.close().await;
    meta.close().await.unwrap();
}

/// Puts the objects numbered `from..to`, of `len` bytes, by `tasks` tasks.
async fn put_range(store: &SegStore<RealEnv>, from: u64, to: u64, len: usize, tasks: u64) {
    let mut putting = JoinSet::new();
    for task in 0..tasks {
        let store = store.clone();
        putting.spawn(async move {
            let mut n = from + task;
            while n < to {
                put_new(&store, n, len).await;
                n += tasks;
            }
        });
    }
    while let Some(done) = putting.join_next().await {
        done.unwrap();
    }
}

#[test]
#[ignore = "a measurement on a real disk, run by hand in release"]
fn a_long_session_holds_flat_memory() {
    const MILLION: u64 = 1_000_000;
    let dir = fresh("long");
    runtime().block_on(async {
        let env = RealEnv::new();
        let (store, meta) = open(&env, &dir, false).await;
        // The most held in memory since the last million: objects, and bytes of the maps.
        let most: Arc<Mutex<(usize, usize)>> = Arc::default();
        let sampling = Arc::new(AtomicBool::new(true));
        let sampler = {
            let (store, most, sampling) = (store.clone(), most.clone(), sampling.clone());
            tokio::spawn(async move {
                while sampling.load(Ordering::SeqCst) {
                    let held = store.held();
                    {
                        let mut most = most.lock().unwrap();
                        most.0 = most.0.max(held.objects);
                        most.1 = most.1.max(held.bytes);
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
        };
        println!(
            "5,000,000 puts of 100 bytes by 64 tasks, load before {}",
            load()
        );
        for million in 0..5 {
            let start = Instant::now();
            put_range(&store, million * MILLION, (million + 1) * MILLION, 100, 64).await;
            let took = start.elapsed();
            let held = store.held();
            let (objects, bytes) = std::mem::take(&mut *most.lock().unwrap());
            println!(
                "  after {} puts: {:.1} s; held now {} objects, {} waiting; at most {objects} \
                 objects, {:.1} MiB counted from the maps; RSS {:.0} MiB, peak {:.0} MiB; \
                 load {}",
                (million + 1) * MILLION,
                took.as_secs_f64(),
                held.objects,
                held.pending,
                mib(bytes),
                memory("VmRSS:"),
                memory("VmHWM:"),
                load()
            );
        }
        sampling.store(false, Ordering::SeqCst);
        sampler.await.unwrap();
        let start = Instant::now();
        close(store, meta).await;
        println!("  close: {:.1} s", start.elapsed().as_secs_f64());
    });
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[ignore = "a measurement on a real disk, run by hand in release"]
fn gets_of_objects_out_of_memory() {
    const COUNT: u64 = 20_000;
    const SAMPLE: u64 = 1_000;
    let dir = fresh("gets");
    runtime().block_on(async {
        let env = RealEnv::new();
        // The earlier session: objects `0..COUNT`.
        let (store, meta) = open(&env, &dir, false).await;
        put_range(&store, 0, COUNT, 1024, 32).await;
        close(store, meta).await;
        // This session: objects `COUNT..2 * COUNT`, then a sync, so that they leave memory.
        let (store, meta) = open(&env, &dir, false).await;
        put_range(&store, COUNT, 2 * COUNT, 1024, 32).await;
        store.sync().await.unwrap();
        println!(
            "gets of 1 KiB, held in memory after the sync: {:?}; load {}",
            store.held(),
            load()
        );
        let time = |n: u64| {
            let store = store.clone();
            async move {
                let (id, _) = object(n, 1024);
                let start = Instant::now();
                assert!(store.get(id).await.unwrap().is_some());
                start.elapsed()
            }
        };
        let (mut earlier, mut later) = (Vec::new(), Vec::new());
        for run in 0..runs() as u64 {
            // Objects not read before in the session, so that each get reads the index.
            let picks: Vec<u64> = (0..SAMPLE).map(|i| (run + i * 17) % COUNT).collect();
            let (mut before, mut this) = (Vec::new(), Vec::new());
            for &n in &picks {
                if run % 2 == 0 {
                    before.push(time(n).await);
                    this.push(time(COUNT + n).await);
                } else {
                    this.push(time(COUNT + n).await);
                    before.push(time(n).await);
                }
            }
            let (before, this) = (median(before), median(this));
            println!(
                "  run {run}: a get of an earlier session's object {:.1} µs, of this \
                 session's out of memory {:.1} µs ({:+.1}%); load {}",
                us(before),
                us(this),
                (this.as_secs_f64() / before.as_secs_f64() - 1.0) * 100.0,
                load()
            );
            earlier.push(before);
            later.push(this);
        }
        let (before, this) = (median(earlier), median(later));
        println!(
            "  medians: earlier session {:.1} µs, this session {:.1} µs ({:+.1}%)",
            us(before),
            us(this),
            (this.as_secs_f64() / before.as_secs_f64() - 1.0) * 100.0
        );
        close(store, meta).await;
    });
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[ignore = "a measurement on a real disk, run by hand in release"]
fn puts_of_new_objects_that_defer() {
    const COUNT: u64 = 100_000;
    let runtime = runtime();
    println!(
        "100,000 puts of 1 KiB that defer, then a sync; load before {}",
        load()
    );
    // Each case: its name, whether the index holds objects already, the tasks that put,
    // and the puts between two syncs (each with a barrier of the index's store).
    let cases = [
        ("a new store, one task", false, 1, COUNT),
        ("a store indexed already, one task", true, 1, COUNT),
        ("a new store, 16 tasks", false, 16, COUNT),
        ("a store indexed already, 16 tasks", true, 16, COUNT),
        (
            "a new store, one task, a sync every 10,000",
            false,
            1,
            10_000,
        ),
        (
            "a new store, 16 tasks, a sync every 10,000",
            false,
            16,
            10_000,
        ),
    ];
    let mut times: Vec<Vec<Duration>> = vec![Vec::new(); cases.len()];
    for run in 0..runs() {
        for (case, &(name, indexed, tasks, every)) in cases.iter().enumerate() {
            let chosen = std::env::var("URD_SEGSTORE_CASE").unwrap_or_default();
            if !name.contains(chosen.as_str()) {
                continue;
            }
            let dir = fresh("puts");
            let took = runtime.block_on(async {
                let env = RealEnv::new();
                let base = 1_000_000;
                if indexed {
                    let (store, meta) = open(&env, &dir, true).await;
                    put_range(&store, 0, 1_000, 1024, 1).await;
                    close(store, meta).await;
                }
                let (store, meta) = open(&env, &dir, true).await;
                let start = Instant::now();
                let mut from = base;
                while from < base + COUNT {
                    put_range(&store, from, from + every, 1024, tasks).await;
                    store.sync().await.unwrap();
                    meta.barrier().await.unwrap();
                    from += every;
                }
                let took = start.elapsed();
                close(store, meta).await;
                took
            });
            println!(
                "  run {run}, {name}: {:.0} ms, {:.1} µs a put; load {}",
                took.as_secs_f64() * 1000.0,
                us(took) / COUNT as f64,
                load()
            );
            times[case].push(took);
        }
    }
    for (&(name, _, _, _), times) in cases.iter().zip(times) {
        if times.is_empty() {
            continue;
        }
        let took = median(times);
        println!(
            "  median, {name}: {:.0} ms, {:.1} µs a put",
            took.as_secs_f64() * 1000.0,
            us(took) / COUNT as f64
        );
    }
    std::fs::remove_dir_all(PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("segstore-speed"))
        .unwrap();
}

/// The store of a repository that `URD_SEGSTORE_STORE` names: the directory that holds its
/// `objects` and its `meta`, as `urd` makes it (`.urd/store`).
fn repository_store() -> PathBuf {
    PathBuf::from(
        std::env::var("URD_SEGSTORE_STORE")
            .unwrap_or_else(|_| panic!("URD_SEGSTORE_STORE: the store of a repository")),
    )
}

/// Calls `each` with every frame of the segments in `dir`, in order, and its encoded
/// length. The segments must be whole: a frame that does not decode stops the measurement.
fn each_frame(dir: &Path, mut each: impl FnMut(&Frame<'_>, usize)) {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "seg"))
        .collect();
    paths.sort();
    for path in paths {
        let bytes = std::fs::read(&path).unwrap();
        let mut at = segment::HEADER_LEN;
        while at < bytes.len() {
            let (frame, used) = frame::decode(&bytes[at..]).unwrap();
            each(&frame, used);
            at += used;
        }
    }
}

/// The name of the type whose tag is `tag`.
fn type_name(tag: u8) -> String {
    ObjectType::from_tag(tag).map_or_else(|| format!("tag {tag:#04x}"), |ty| format!("{ty:?}"))
}

fn stored_mib(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1 << 20)
}

#[test]
#[ignore = "a measurement of a repository's store, run by hand in release"]
fn the_store_of_a_repository_by_type() {
    // Per type: frames, frames compressed, bytes of the frames, bytes they would take whole.
    let mut types: std::collections::BTreeMap<u8, (u64, u64, u64, u64)> =
        std::collections::BTreeMap::new();
    let store = repository_store();
    let overhead = (frame::HEADER_LEN + frame::TRAILER_LEN) as u64;
    each_frame(&store.join("objects"), |frame, used| {
        let row = types.entry(frame.tag).or_default();
        row.0 += 1;
        row.1 += u64::from(frame.codec == Codec::Zstd);
        row.2 += used as u64;
        row.3 += overhead + u64::from(frame.raw_len);
    });
    println!("the store in {}; load {}", store.display(), load());
    println!("| type | objects | compressed | stored MiB | whole MiB | ratio |");
    println!("|---|---|---|---|---|---|");
    let mut total = (0, 0, 0, 0);
    for (tag, (count, compressed, stored, whole)) in &types {
        println!(
            "| {} | {count} | {compressed} | {:.1} | {:.1} | {:.2} |",
            type_name(*tag),
            stored_mib(*stored),
            stored_mib(*whole),
            *whole as f64 / *stored as f64
        );
        total = (
            total.0 + count,
            total.1 + compressed,
            total.2 + stored,
            total.3 + whole,
        );
    }
    println!(
        "| all | {} | {} | {:.1} | {:.1} | {:.2} |",
        total.0,
        total.1,
        stored_mib(total.2),
        stored_mib(total.3),
        total.3 as f64 / total.2 as f64
    );
    let size = |dir: &Path| -> u64 {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap().len())
            .sum()
    };
    println!(
        "segments {:.1} MiB, metadata store {:.1} MiB",
        stored_mib(size(&store.join("objects"))),
        stored_mib(size(&store.join("meta")))
    );
}

/// The objects of the types `types` in the repository's store: every `sample`-th, whole,
/// and the count of all.
fn objects_of(types: &[ObjectType], sample: u64) -> (Vec<Vec<u8>>, u64) {
    let (mut picked, mut seen) = (Vec::new(), 0);
    each_frame(&repository_store().join("objects"), |frame, _| {
        if !types.iter().any(|ty| ty.tag() == frame.tag) {
            return;
        }
        if seen % sample == 0 {
            picked.push(frame.unpack().unwrap().into_owned());
        }
        seen += 1;
    });
    (picked, seen)
}

/// The types `URD_SEGSTORE_TYPES` names, separated by commas, by the names of
/// [`type_name`]; the contents alone by default.
fn chosen_types() -> Vec<ObjectType> {
    let all = [
        ObjectType::Content,
        ObjectType::Chunk,
        ObjectType::Changeset,
        ObjectType::FileChangeList,
        ObjectType::Tree,
        ObjectType::TreeShard,
    ];
    std::env::var("URD_SEGSTORE_TYPES")
        .unwrap_or_else(|_| "Content".to_owned())
        .split(',')
        .map(|name| {
            *all.iter()
                .find(|ty| type_name(ty.tag()) == name)
                .unwrap_or_else(|| panic!("URD_SEGSTORE_TYPES: no type {name}"))
        })
        .collect()
}

#[test]
#[ignore = "a measurement of a repository's objects, run by hand in release"]
fn the_levels_of_zstd_on_the_objects_of_a_repository() {
    let sample: u64 = std::env::var("URD_SEGSTORE_SAMPLE")
        .ok()
        .and_then(|sample| sample.parse().ok())
        .unwrap_or(8);
    let levels: Vec<i32> = std::env::var("URD_SEGSTORE_LEVELS")
        .unwrap_or_else(|_| "-1,1,2,3,4,5,6,7,9,12,15,19".to_owned())
        .split(',')
        .map(|level| level.parse().unwrap())
        .collect();
    let types = chosen_types();
    let (objects, all) = objects_of(&types, sample);
    let whole: usize = objects.iter().map(Vec::len).sum();
    println!(
        "{} of {all} objects of {types:?} (one in {sample}), {:.1} MiB whole; one thread; \
         load {}",
        objects.len(),
        mib(whole),
        load()
    );
    println!(
        "| level | ratio, an eighth saved | ratio, all compressed | compressed | write MB/s \
         | read MB/s | load |"
    );
    println!("|---|---|---|---|---|---|---|");
    for level in levels {
        let (mut stored, mut every, mut compressed) = (0, 0, 0_u32);
        let mut payloads = Vec::with_capacity(objects.len());
        let start = std::time::Instant::now();
        for bytes in &objects {
            let payload = frame::compress(bytes, level, usize::MAX).unwrap();
            every += payload.len();
            let limit = bytes.len() - bytes.len().div_ceil(8);
            if payload.len() <= limit {
                stored += payload.len();
                compressed += 1;
                payloads.push(Some(payload));
            } else {
                stored += bytes.len();
                payloads.push(None);
            }
        }
        let wrote = start.elapsed();
        let start = std::time::Instant::now();
        let mut read = 0;
        for (bytes, payload) in objects.iter().zip(&payloads) {
            let raw_len = u32::try_from(bytes.len()).unwrap();
            let (codec, payload) = match payload {
                Some(payload) => (Codec::Zstd, payload.as_slice()),
                None => (Codec::None, bytes.as_slice()),
            };
            let frame = Frame {
                id: Hash::from_bytes([0; 32]),
                tag: ObjectType::Content.tag(),
                codec,
                raw_len,
                payload,
            };
            // As a get gives it: owned.
            read += frame.unpack().unwrap().into_owned().len();
        }
        let took = start.elapsed();
        assert_eq!(read, whole);
        println!(
            "| {level} | {:.2} | {:.2} | {:.0}% | {:.0} | {:.0} | {} |",
            whole as f64 / stored as f64,
            whole as f64 / every as f64,
            100.0 * f64::from(compressed) / objects.len() as f64,
            whole as f64 / wrote.as_secs_f64() / 1e6,
            whole as f64 / took.as_secs_f64() / 1e6,
            load()
        );
    }
}

/// The id the other system gives the content `bytes`, in hexadecimal: the SHA-1 of a
/// header and the bytes.
fn blob_id(bytes: &[u8]) -> String {
    use sha1_checked::Digest as _;
    let mut sha = sha1_checked::Sha1::new();
    sha.update(format!("blob {}\0", bytes.len()).as_bytes());
    sha.update(bytes);
    let digest: [u8; 20] = sha.finalize().into();
    digest.iter().fold(String::new(), |mut hex, byte| {
        write!(hex, "{byte:02x}").unwrap();
        hex
    })
}

#[test]
#[ignore = "a measurement of a repository's store, run by hand in release"]
fn gets_of_contents_of_a_repository() {
    const COUNT: u64 = 10_000;
    let store = repository_store();
    // Contents spread evenly over the order of their ids, so that two stores of the same
    // contents, written in another order, give the same ones; and their blob ids, for
    // `cat-file`, in the same order.
    let mut all = Vec::new();
    each_frame(&store.join("objects"), |frame, _| {
        if frame.tag == ObjectType::Content.tag() {
            all.push(frame.id);
        }
    });
    all.sort_unstable();
    all.dedup();
    let total = all.len();
    let every = (total / usize::try_from(COUNT).unwrap()).max(1);
    let ids: Vec<Hash> = all
        .into_iter()
        .step_by(every)
        .take(usize::try_from(COUNT).unwrap())
        .collect();
    let wanted: std::collections::BTreeSet<Hash> = ids.iter().copied().collect();
    let mut found = std::collections::BTreeMap::new();
    each_frame(&store.join("objects"), |frame, _| {
        if wanted.contains(&frame.id) {
            let object = frame.unpack().unwrap();
            found.insert(frame.id, (blob_id(&object), object.len()));
        }
    });
    let (mut blob_ids, mut bytes) = (String::new(), 0);
    for id in &ids {
        let (blob, len) = &found[id];
        blob_ids.push_str(blob);
        blob_ids.push('\n');
        bytes += len;
    }
    let list = fresh("gets-of-contents").join("blobs");
    std::fs::write(&list, blob_ids).unwrap();
    println!(
        "{} contents of {total}, {:.1} MiB whole; their blob ids in {}",
        ids.len(),
        mib(bytes),
        list.display()
    );
    runtime().block_on(async {
        let env = RealEnv::new();
        let meta =
            LocalMeta::open_reading(env.clone(), &store.join("meta"), LocalOptions::default())
                .await
                .unwrap()
                .unwrap();
        let options = Options::default().with_index(Index::new(meta.clone(), PREFIX));
        let (objects, _) = SegStore::open_reading(env.clone(), &store.join("objects"), options)
            .await
            .unwrap();
        let mut times = Vec::new();
        for run in 0..=runs() {
            let start = Instant::now();
            let mut got = 0;
            for &id in &ids {
                got += objects.get(id).await.unwrap().unwrap().bytes.len();
            }
            let took = start.elapsed();
            assert_eq!(got, bytes);
            println!(
                "  run {run}{}: {:.0} ms, {:.1} µs a get; load {}",
                if run == 0 { " (warming)" } else { "" },
                took.as_secs_f64() * 1000.0,
                us(took) / ids.len() as f64,
                load()
            );
            if run > 0 {
                times.push(took);
            }
        }
        let took = median(times);
        println!(
            "  median: {:.0} ms, {:.1} µs a get",
            took.as_secs_f64() * 1000.0,
            us(took) / ids.len() as f64
        );
        objects.close().await;
        meta.close().await.unwrap();
    });
}

#[test]
#[ignore = "a measurement on a real disk, run by hand in release"]
fn recovery_scans_frames_written_compressed_and_whole() {
    // About 1 GiB of the repository's contents, whole.
    const WHOLE: usize = 1 << 30;
    let (all, _) = objects_of(&[ObjectType::Content], 1);
    let mut objects = Vec::new();
    let mut whole = 0;
    for bytes in all {
        if whole >= WHOLE {
            break;
        }
        whole += bytes.len();
        objects.push(bytes);
    }
    let objects = Arc::new(objects);
    println!(
        "{} contents, {:.1} MiB whole; load {}",
        objects.len(),
        mib(whole),
        load()
    );
    let runtime = runtime();
    let mut dirs = Vec::new();
    for (name, level) in [
        ("compressed", Some(Options::DEFAULT_ZSTD_LEVEL)),
        ("whole", None),
    ] {
        let dir = fresh(&format!("scan-{name}"));
        runtime.block_on(async {
            let env = RealEnv::new();
            let options = Options::default().with_compression(level);
            let (store, _) = SegStore::open(env, &dir, options).await.unwrap();
            let mut putting = JoinSet::new();
            for task in 0..8 {
                let (store, objects) = (store.clone(), objects.clone());
                putting.spawn(async move {
                    for bytes in objects.iter().skip(task).step_by(8) {
                        let id = ObjectType::Content.hash(bytes);
                        store
                            .put(id, ObjectType::Content.tag(), bytes)
                            .await
                            .unwrap();
                    }
                });
            }
            while let Some(done) = putting.join_next().await {
                done.unwrap();
            }
            println!("  {name}: {:?}", store.stats());
            store.close().await;
        });
        dirs.push((name, dir));
    }
    let mut times: Vec<Vec<Duration>> = vec![Vec::new(); dirs.len()];
    for run in 0..=runs() {
        for (i, (name, dir)) in dirs.iter().enumerate() {
            let (took, report) = runtime.block_on(async {
                let start = Instant::now();
                let (store, report) = SegStore::open(RealEnv::new(), dir, Options::default())
                    .await
                    .unwrap();
                let took = start.elapsed();
                store.close().await;
                (took, report)
            });
            println!(
                "  run {run}{}, {name}: scanned {:.1} MiB, {} frames, in {:.0} ms ({:.0} MB/s \
                 of segments, {:.0} MB/s whole); load {}",
                if run == 0 { " (warming)" } else { "" },
                stored_mib(report.scanned),
                report.frames,
                took.as_secs_f64() * 1000.0,
                report.scanned as f64 / took.as_secs_f64() / 1e6,
                whole as f64 / took.as_secs_f64() / 1e6,
                load()
            );
            if run > 0 {
                times[i].push(took);
            }
        }
    }
    for ((name, _), times) in dirs.iter().zip(times) {
        println!(
            "  median, {name}: {:.0} ms",
            median(times).as_secs_f64() * 1000.0
        );
    }
    for (_, dir) in dirs {
        std::fs::remove_dir_all(dir).unwrap();
    }
}
