//! The index kept in a metadata store, case by case: an opening after a clean close reads
//! no frame and writes nothing, one after a crash scans only from the mark, an index that
//! is missing or disagrees with the segments is rebuilt and never answers from a stale
//! entry, a reader writes nothing, and a put never waits for the index.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use support::{DIR, Machine, Object, disk_with_syncs_of, segment_bytes, segment_path, write_file};
use tokio::time::Instant;
use urd_env::sim::{CrashMode, DiskFaults, SimEnv};
use urd_env::{Env, File, Fs, OpenOptions};
use urd_meta::{
    Entry, InvalidTxn, Key, KeyRange, LocalMeta, LocalOptions, MemMeta, MetaBackend, MetaError,
    Outcome, Read, Txn,
};
use urd_segstore::{
    Bug, Disagreement, Index, IndexOpen, Options, Put, Rebuild, Recovery, SegStore, StoreError,
};
use urd_types::Hash;
use urd_types::frame::{self, Codec, Frame};

/// The directory of the metadata store that holds the index, on the simulated disk.
const META: &str = "/meta";

/// The prefix of the index's keys.
const PREFIX: &[u8] = b"objects/";

/// The options of a store whose index is in `meta`.
fn indexed(meta: &impl MetaBackend) -> Options {
    Options::default().with_index(Index::new(meta.clone(), PREFIX))
}

async fn local_meta(env: &SimEnv) -> LocalMeta<SimEnv> {
    LocalMeta::open(env.clone(), Path::new(META), LocalOptions::default())
        .await
        .unwrap()
}

async fn open(env: &SimEnv, options: Options) -> (SegStore<SimEnv>, Recovery) {
    SegStore::open(env.clone(), Path::new(DIR), options)
        .await
        .unwrap()
}

async fn open_reading(env: &SimEnv, options: Options) -> (SegStore<SimEnv>, Recovery) {
    SegStore::open_reading(env.clone(), Path::new(DIR), options)
        .await
        .unwrap()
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

/// The reads of segment files in `events`: their offsets and lengths.
fn segment_reads(events: &[String]) -> Vec<(u64, u64)> {
    events
        .iter()
        .filter(|event| event.starts_with("read ") && event.contains(".seg @"))
        .map(|event| {
            let place = event.split(".seg @").nth(1).unwrap();
            let (offset, rest) = place.split_once(" +").unwrap();
            let len = rest.split_whitespace().next().unwrap();
            (offset.parse().unwrap(), len.parse().unwrap())
        })
        .collect()
}

/// The length of the frame of an object of `len` bytes.
fn frame_len(len: u64) -> u64 {
    (frame::HEADER_LEN + frame::TRAILER_LEN) as u64 + len
}

/// Puts every object of `objects` in `store`.
async fn put_all(store: &SegStore<SimEnv>, objects: &[Object]) {
    for object in objects {
        object.put(store).await.unwrap();
    }
}

/// Checks that `store` returns every object of `objects`, and holds none of `gone`.
async fn check(store: &SegStore<SimEnv>, objects: &[Object], gone: &[Object]) {
    for object in objects {
        assert_eq!(
            store.get(object.id).await.unwrap(),
            Some(object.stored()),
            "{object:?}"
        );
        assert!(store.contains(object.id).await.unwrap());
    }
    for object in gone {
        assert_eq!(store.get(object.id).await.unwrap(), None, "{object:?}");
        assert!(!store.contains(object.id).await.unwrap());
    }
    // All at once, as each.
    let ids: Vec<Hash> = objects.iter().chain(gone).map(|object| object.id).collect();
    let expected: Vec<bool> = objects
        .iter()
        .map(|_| true)
        .chain(gone.iter().map(|_| false))
        .collect();
    assert_eq!(store.contains_many(&ids).await.unwrap(), expected);
}

#[test]
fn objects_the_index_holds_below_its_mark_are_answered_at_once_without_reading_a_frame() {
    let objects: Vec<Object> = (0..20).map(|n| Object::numbered(n, 300)).collect();
    let mut machine = Machine::new(1, DiskFaults::default());
    let all = objects.clone();
    machine.run(move |env| async move {
        let meta = MemMeta::new();
        let (store, _) = open(&env, indexed(&meta)).await;
        put_all(&store, &all).await;
        store.close().await;
        let (store, _) = open(&env, indexed(&meta)).await;
        let ids: Vec<Hash> = all.iter().map(|object| object.id).collect();
        mark(&env, "/asking").await;
        let held = store.contains_many(&ids).await.unwrap();
        mark(&env, "/answered").await;
        assert_eq!(held, vec![true; ids.len()]);
        store.close().await;
    });
    // The index answers for each: no frame of a segment is read to check it.
    let asking = between(&machine, "/asking", "/answered");
    assert_eq!(segment_reads(&asking), Vec::<(u64, u64)>::new());
}

#[test]
fn after_a_clean_close_an_opening_writes_nothing_and_reads_no_frame() {
    let objects: Vec<Object> = (0..20).map(|n| Object::numbered(n, 300)).collect();
    let mut machine = Machine::new(1, DiskFaults::default());
    let all = objects.clone();
    let first = machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, report) = open(&env, indexed(&meta)).await;
        put_all(&store, &all).await;
        store.close().await;
        meta.close().await.unwrap();
        report
    });
    assert_eq!(first.index, IndexOpen::Rebuild(Rebuild::Missing));

    let all = objects.clone();
    let (report, stats) = machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        mark(&env, "/opening").await;
        let (store, report) = open(&env, indexed(&meta)).await;
        mark(&env, "/opened").await;
        check(&store, &all, &[]).await;
        let stats = store.stats();
        store.close().await;
        meta.close().await.unwrap();
        (report, stats)
    });
    let end = 16 + 20 * frame_len(300);
    assert_eq!(
        report.index,
        IndexOpen::FromMark {
            segment: 1,
            offset: end
        }
    );
    assert_eq!(
        (report.scanned, report.frames, report.objects, report.active),
        (0, 0, 20, Some(1))
    );
    assert_eq!((stats.objects, stats.segments, stats.bytes), (20, 1, end));
    let opening = between(&machine, "/opening", "/opened");
    assert_eq!(writes(&opening), Vec::<String>::new());
    // A header, and the header of the frame before the mark.
    let reads = segment_reads(&opening);
    assert!(
        reads
            .iter()
            .all(|&(_, len)| len <= frame::HEADER_LEN as u64),
        "{reads:?}"
    );
}

#[test]
fn after_a_crash_an_opening_scans_only_from_the_mark() {
    let (indexed_first, later): (Vec<Object>, Vec<Object>) = (
        (0..10).map(|n| Object::numbered(n, 300)).collect(),
        (10..16).map(|n| Object::numbered(n, 300)).collect(),
    );
    let mut machine = Machine::new(2, DiskFaults::default());
    let (first, then) = (indexed_first.clone(), later.clone());
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, _) = open(&env, indexed(&meta)).await;
        put_all(&store, &first).await;
        store.close().await;
        let (store, report) = open(&env, indexed(&meta)).await;
        assert_eq!(report.scanned, 0);
        put_all(&store, &then).await;
        // The power goes with the store open.
        std::mem::forget(store);
        std::mem::forget(meta);
    });
    machine.crash();
    let all: Vec<Object> = indexed_first.iter().chain(&later).cloned().collect();
    let everything = all.clone();
    let report = machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        mark(&env, "/opening").await;
        let (store, report) = open(&env, indexed(&meta)).await;
        mark(&env, "/opened").await;
        check(&store, &everything, &[]).await;
        assert_eq!(store.stats().objects, 16);
        store.close().await;
        meta.close().await.unwrap();
        report
    });
    let mark_offset = 16 + 10 * frame_len(300);
    assert_eq!(
        report.index,
        IndexOpen::FromMark {
            segment: 1,
            offset: mark_offset
        }
    );
    assert_eq!(
        (report.scanned, report.frames, report.objects),
        (6 * frame_len(300), 6, 16)
    );
    // Nothing before the mark is read but frame headers.
    let reads = segment_reads(&between(&machine, "/opening", "/opened"));
    for (offset, len) in reads {
        assert!(
            offset >= mark_offset || len <= frame::HEADER_LEN as u64,
            "a read of {len} bytes at {offset}"
        );
    }
    // The close wrote the entries of what was scanned: the next opening scans nothing.
    let report = machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, report) = open(&env, indexed(&meta)).await;
        check(&store, &all, &[]).await;
        store.close().await;
        meta.close().await.unwrap();
        report
    });
    assert_eq!((report.scanned, report.objects), (0, 16));
}

#[test]
fn a_missing_or_removed_index_is_rebuilt_from_the_segments() {
    let objects: Vec<Object> = (0..5).map(|n| Object::numbered(n, 100)).collect();
    let mut machine = Machine::new(3, DiskFaults::default());
    let reports = machine.run(move |env| async move {
        // Made without an index.
        let (store, report) = open(&env, Options::default()).await;
        assert_eq!(report.index, IndexOpen::Unindexed);
        put_all(&store, &objects).await;
        store.close().await;
        let meta = MemMeta::new();
        let (store, rebuilt) = open(&env, indexed(&meta)).await;
        check(&store, &objects, &[]).await;
        store.close().await;
        let (store, read) = open(&env, indexed(&meta)).await;
        check(&store, &objects, &[]).await;
        store.close().await;
        Index::new(meta.clone(), PREFIX).remove().await.unwrap();
        let after = meta.scan(KeyRange::prefix(PREFIX), 10).await.unwrap();
        assert_eq!(after.value, Vec::new());
        let (store, removed) = open(&env, indexed(&meta)).await;
        check(&store, &objects, &[]).await;
        store.close().await;
        [rebuilt, read, removed]
    });
    let [rebuilt, read, removed] = reports;
    let all = 5 * frame_len(100);
    assert_eq!(rebuilt.index, IndexOpen::Rebuild(Rebuild::Missing));
    assert_eq!((rebuilt.scanned, rebuilt.objects), (all, 5));
    assert!(matches!(read.index, IndexOpen::FromMark { segment: 1, .. }));
    assert_eq!((read.scanned, read.objects), (0, 5));
    assert_eq!(removed.index, IndexOpen::Rebuild(Rebuild::Missing));
    assert_eq!(removed.scanned, all);
}

/// Options of segments of three frames of objects of 150 bytes.
fn small(meta: &MemMeta) -> Options {
    indexed(meta).with_segment_size(800)
}

/// Nine objects of 150 bytes, three to a segment: the first three in segment 1, and so on.
fn nine(base: u64) -> Vec<Object> {
    (base..base + 9).map(|n| Object::numbered(n, 150)).collect()
}

/// Makes a store of `objects` in segments of three, with its index in `meta`, closed.
async fn made(env: &SimEnv, meta: &MemMeta, objects: &[Object]) {
    let (store, _) = open(env, small(meta)).await;
    put_all(&store, objects).await;
    assert_eq!(store.stats().segments, 3);
    store.close().await;
}

/// The bytes of segment `number` of a store of `objects` made in another directory.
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

/// A change to the segments of a store, given the bytes of another store's segment.
type Change = fn(&SimEnv, Vec<u8>) -> std::pin::Pin<Box<dyn Future<Output = ()>>>;

/// Makes a store of nine objects in three segments, indexed, closes it, changes its
/// segments with `change`, given segment `replaced` of a store of nine other objects if
/// any, then opens it twice. Checks at each opening that the objects at the positions
/// `lost` are gone, the others there, and the other store's objects of its segment found.
/// Says what the openings made of the index, and checks that the second trusted it.
fn disagreeing(
    seed: u64,
    change: Change,
    lost: &'static [usize],
    replaced: Option<u64>,
) -> IndexOpen {
    let (ours, theirs) = (nine(0), nine(100));
    let mut machine = Machine::new(seed, DiskFaults::default());
    let (report, again) = machine.run(move |env| async move {
        let meta = MemMeta::new();
        made(&env, &meta, &ours).await;
        let bytes = match replaced {
            Some(number) => other_store_segment(&env, &theirs, number).await,
            None => Vec::new(),
        };
        change(&env, bytes).await;
        let kept: Vec<Object> = (0..9)
            .filter(|i| !lost.contains(i))
            .map(|i| ours[i].clone())
            .collect();
        let gone: Vec<Object> = lost.iter().map(|&i| ours[i].clone()).collect();
        let found: Vec<Object> = match replaced {
            Some(number) => {
                let first = usize::try_from(number - 1).unwrap() * 3;
                theirs[first..first + 3].to_vec()
            }
            None => Vec::new(),
        };
        let mut reports = Vec::new();
        // Rebuilt at the first: the second trusts the index, and its stale entries are gone.
        for _ in 0..2 {
            let (store, report) = open(&env, small(&meta)).await;
            check(&store, &kept, &gone).await;
            check(&store, &found, &[]).await;
            store.close().await;
            reports.push(report);
        }
        (reports[0].clone(), reports[1].clone())
    });
    assert!(
        matches!(again.index, IndexOpen::FromMark { .. }),
        "{again:?}"
    );
    assert_eq!(again.scanned, 0);
    report.index
}

#[test]
fn a_segment_removed_makes_a_rebuild_never_a_stale_answer() {
    let found = disagreeing(
        0,
        |env, _| {
            let (env, fs) = (env.clone(), env.fs().clone());
            Box::pin(async move {
                env.blocking(move || fs.remove_file(&segment_path(2)))
                    .await
                    .unwrap();
            })
        },
        &[3, 4, 5],
        None,
    );
    let why = Disagreement::Missing { segment: 2 };
    assert_eq!(found, IndexOpen::Rebuild(Rebuild::Disagrees(why)));
}

#[test]
fn a_segment_cut_shorter_makes_a_rebuild_never_a_stale_answer() {
    let found = disagreeing(
        1,
        |env, _| {
            let (env, fs) = (env.clone(), env.fs().clone());
            Box::pin(async move {
                env.blocking(move || {
                    let file = fs.open(&segment_path(2), &OpenOptions::read_write())?;
                    file.set_len(16 + 202)?;
                    file.sync_data()
                })
                .await
                .unwrap();
            })
        },
        &[4, 5],
        None,
    );
    let why = Disagreement::Length {
        segment: 2,
        len: 16 + 202,
        indexed: 16 + 3 * 202,
    };
    assert_eq!(found, IndexOpen::Rebuild(Rebuild::Disagrees(why)));
}

/// Writes `bytes` as segment `number` of the store.
fn replace(number: u64) -> Change {
    match number {
        1 => |env, bytes| {
            let env = env.clone();
            Box::pin(async move { write_file(&env, segment_path(1), bytes).await.unwrap() })
        },
        _ => |env, bytes| {
            let env = env.clone();
            Box::pin(async move { write_file(&env, segment_path(3), bytes).await.unwrap() })
        },
    }
}

#[test]
fn a_segment_replaced_by_another_stores_makes_a_rebuild_never_a_stale_answer() {
    // The mark's segment, then an earlier one.
    for (seed, number, lost) in [(2, 3, &[6, 7, 8]), (3, 1, &[0, 1, 2])] {
        let found = disagreeing(seed, replace(number), lost, Some(number));
        let why = Disagreement::Frame {
            segment: number,
            offset: 16 + 2 * 202,
        };
        assert_eq!(found, IndexOpen::Rebuild(Rebuild::Disagrees(why)));
    }
}

/// What the file at `path` holds.
async fn read_file(env: &SimEnv, path: std::path::PathBuf) -> Vec<u8> {
    let fs = env.fs().clone();
    env.blocking(move || {
        let file = fs.open(&path, &OpenOptions::read_only())?;
        let mut bytes = vec![0; usize::try_from(file.len()?).unwrap()];
        file.read_exact_at(&mut bytes, 0)?;
        Ok::<_, io::Error>(bytes)
    })
    .await
    .unwrap()
}

/// Opens the store of `meta` twice, and checks `objects` each time: the first opening
/// rebuilds the index, for the reason `why`, and the second trusts it and scans nothing.
async fn rebuilt_then_trusted(env: &SimEnv, meta: &MemMeta, objects: &[Object], why: Rebuild) {
    for round in 0..2 {
        let (store, report) = open(env, small(meta)).await;
        check(&store, objects, &[]).await;
        store.close().await;
        if round == 0 {
            assert_eq!(report.index, IndexOpen::Rebuild(why.clone()));
        } else {
            assert!(
                matches!(report.index, IndexOpen::FromMark { .. }),
                "{report:?}"
            );
            assert_eq!(report.scanned, 0);
        }
    }
}

#[test]
fn a_segment_the_mark_passed_that_grew_makes_a_rebuild_never_a_lost_object() {
    let (ours, extra) = (nine(0), Object::numbered(50, 150));
    let mut machine = Machine::new(20, DiskFaults::default());
    machine.run(move |env| async move {
        let meta = MemMeta::new();
        made(&env, &meta, &ours).await;
        // A frame appended by hand to segment 1, which the store never writes again: the
        // index has no entry for it, and the mark has passed it.
        let (fs, frame) = (env.fs().clone(), extra.frame());
        env.blocking(move || {
            let file = fs.open(&segment_path(1), &OpenOptions::read_write())?;
            let end = file.len()?;
            file.write_all_at(&frame, end)?;
            file.sync_data()
        })
        .await
        .unwrap();
        let all: Vec<Object> = ours.iter().chain([&extra]).cloned().collect();
        let why = Disagreement::Length {
            segment: 1,
            len: 16 + 4 * frame_len(150),
            indexed: 16 + 3 * frame_len(150),
        };
        rebuilt_then_trusted(&env, &meta, &all, Rebuild::Disagrees(why)).await;
    });
}

#[test]
fn a_segment_before_the_mark_that_the_index_does_not_know_makes_a_rebuild() {
    let ours = nine(0);
    let mut machine = Machine::new(21, DiskFaults::default());
    machine.run(move |env| async move {
        let meta = MemMeta::new();
        made(&env, &meta, &ours).await;
        // Segment 1 is set aside and the index rebuilt without it, then it is put back, as
        // from a backup: the mark is in segment 3, and the index knows segment 2 only.
        let first = read_file(&env, segment_path(1)).await;
        let fs = env.fs().clone();
        env.blocking(move || fs.remove_file(&segment_path(1)))
            .await
            .unwrap();
        let (store, report) = open(&env, small(&meta)).await;
        let why = Disagreement::Missing { segment: 1 };
        assert_eq!(report.index, IndexOpen::Rebuild(Rebuild::Disagrees(why)));
        check(&store, &ours[3..], &ours[..3]).await;
        store.close().await;
        write_file(&env, segment_path(1), first).await.unwrap();
        let why = Disagreement::Unknown { segment: 1 };
        rebuilt_then_trusted(&env, &meta, &ours, Rebuild::Disagrees(why)).await;
    });
}

#[test]
fn a_removal_of_the_index_cut_short_leaves_it_missing_never_short_of_entries() {
    let objects: Vec<Object> = (0..5).map(|n| Object::numbered(n, 100)).collect();
    let mut machine = Machine::new(22, DiskFaults::default());
    let report = machine.run(move |env| async move {
        let meta = MemMeta::new();
        let (store, _) = open(&env, indexed(&meta)).await;
        put_all(&store, &objects).await;
        store.close().await;
        // The removal's second transaction is refused: only its first applies.
        let refusing = Refusing {
            inner: meta.clone(),
            seen: Arc::default(),
            refused: 2,
        };
        assert!(Index::new(refusing, PREFIX).remove().await.is_err());
        let (store, report) = open(&env, indexed(&meta)).await;
        check(&store, &objects, &[]).await;
        store.close().await;
        report
    });
    assert_eq!(report.index, IndexOpen::Rebuild(Rebuild::Missing));
}

/// A frame of `object` that this version can't read: its codec is one it doesn't decode.
fn foreign_frame(object: &Object) -> Vec<u8> {
    let frame = Frame {
        id: object.id,
        tag: object.ty.tag(),
        codec: Codec::ZstdDict,
        raw_len: 100,
        payload: b"no dictionary here",
    };
    let mut out = Vec::new();
    frame::encode(&frame, &mut out).unwrap();
    out
}

#[test]
fn a_foreign_copy_past_the_mark_leaves_an_indexed_object_readable() {
    let (a, b) = (Object::numbered(1, 100), Object::numbered(2, 100));
    let foreign = foreign_frame(&a);
    let mut machine = Machine::new(23, DiskFaults::default());
    machine.run(move |env| async move {
        let meta = MemMeta::new();
        let (store, _) = open(&env, indexed(&meta)).await;
        put_all(&store, &[a.clone(), b.clone()]).await;
        let end = store.stats().bytes;
        store.close().await;
        // A copy of `a` that this version can't read follows the mark.
        let fs = env.fs().clone();
        env.blocking(move || {
            let file = fs.open(&segment_path(1), &OpenOptions::read_write())?;
            file.write_all_at(&foreign, end)?;
            file.sync_data()
        })
        .await
        .unwrap();
        // The first opening scans it, and its close moves the mark past it.
        for round in 0..2 {
            let (store, report) = open(&env, indexed(&meta)).await;
            assert_eq!(
                (report.scanned > 0, report.foreign),
                (round == 0, 1 - round)
            );
            check(&store, &[a.clone(), b.clone()], &[]).await;
            store.close().await;
        }
    });
}

#[test]
fn an_opening_makes_durable_the_entry_of_a_segment_past_the_mark() {
    let (a, b) = (Object::numbered(1, 100), Object::numbered(2, 100));
    let mut machine = Machine::new(24, DiskFaults::default());
    let meta = MemMeta::new();
    let kept = meta.clone();
    let (first, second) = (a.clone(), b.clone());
    machine.run(move |env| async move {
        let (store, _) = open(&env, indexed(&kept)).await;
        first.put(&store).await.unwrap();
        store.close().await;
        // A run that started segment 2 and synced its header, then stopped before it
        // synced the directory: the segment's entry may vanish at a crash.
        let fs = env.fs().clone();
        env.blocking(move || {
            let file = fs.open(&segment_path(2), &OpenOptions::create())?;
            file.write_all_at(&urd_segstore::segment::header(2), 0)?;
            file.sync_data()
        })
        .await
        .unwrap();
        mark(&env, "/opening").await;
        let (store, report) = open(&env, indexed(&kept)).await;
        mark(&env, "/opened").await;
        assert_eq!(report.active, Some(2));
        // Its put goes to segment 2, and relies on the opening for the segment's entry.
        assert_eq!(second.put(&store).await.unwrap(), Put::Stored);
        std::mem::forget(store);
    });
    let syncs: Vec<String> = writes(&between(&machine, "/opening", "/opened"))
        .into_iter()
        .filter(|event| event.split(" ->").next().map(str::trim) == Some("sync_dir /store"))
        .collect();
    assert_eq!(syncs.len(), 1, "{syncs:?}");
    machine.crash();
    machine.run(move |env| async move {
        let (store, _) = open(&env, indexed(&meta)).await;
        check(&store, &[a, b], &[]).await;
        store.close().await;
    });
}

#[test]
fn a_rebuild_clears_the_old_entries_before_the_mark_passes_them() {
    let ours = nine(0);
    let theirs = nine(100);
    let mut machine = Machine::new(5, DiskFaults::default());
    machine.run(move |env| async move {
        let meta = MemMeta::new();
        made(&env, &meta, &ours).await;
        // Every segment replaced by another store's: frames of other objects at the places
        // the old entries name.
        for number in 1..=3 {
            let bytes = other_store_segment(&env, &theirs, number).await;
            write_file(&env, segment_path(number), bytes).await.unwrap();
        }
        let (store, report) = open(&env, small(&meta)).await;
        assert!(matches!(
            report.index,
            IndexOpen::Rebuild(Rebuild::Disagrees(_))
        ));
        store.close().await;
        let (store, report) = open(&env, small(&meta)).await;
        assert!(matches!(report.index, IndexOpen::FromMark { .. }));
        check(&store, &theirs, &ours).await;
        store.close().await;
    });
}

/// A metadata store in memory that fails every transaction once `left` have been applied.
#[derive(Clone, Debug)]
struct Failing {
    inner: MemMeta,
    left: Arc<AtomicI64>,
}

impl Failing {
    fn after(inner: &MemMeta, left: i64) -> Self {
        Self {
            inner: inner.clone(),
            left: Arc::new(AtomicI64::new(left)),
        }
    }
}

impl MetaBackend for Failing {
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        let applied = (self.left.fetch_sub(1, Ordering::SeqCst) > 0).then(|| self.inner.txn(txn));
        async move {
            match applied {
                Some(applied) => applied.await,
                None => Err(MetaError::Io(Arc::new(io::Error::other(
                    "failed on purpose",
                )))),
            }
        }
    }

    fn get(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Read<Option<Entry>>, MetaError>> + Send {
        self.inner.get(key)
    }

    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, Entry)>>, MetaError>> + Send {
        self.inner.scan(range, limit)
    }
}

#[test]
fn an_entry_left_by_a_rebuild_cut_short_is_never_trusted() {
    let ours = nine(0);
    let theirs = nine(100);
    let mut machine = Machine::new(6, DiskFaults::default());
    machine.run(move |env| async move {
        let meta = MemMeta::new();
        made(&env, &meta, &ours).await;
        for number in 1..=3 {
            let bytes = other_store_segment(&env, &theirs, number).await;
            write_file(&env, segment_path(number), bytes).await.unwrap();
        }
        // The rebuild says it clears the index, then its store fails: the old entries stay.
        let failing = Failing::after(&meta, 1);
        let options = Options::default()
            .with_segment_size(800)
            .with_index(Index::new(failing, PREFIX));
        let (store, _) = open(&env, options).await;
        store.close().await;
        let left = meta
            .scan(KeyRange::prefix(PREFIX), 100)
            .await
            .unwrap()
            .value
            .len();
        assert!(left > 2, "the old entries are gone: {left} keys");
        for reading in [true, false] {
            let (store, report) = if reading {
                open_reading(&env, small(&meta)).await
            } else {
                open(&env, small(&meta)).await
            };
            assert_eq!(report.index, IndexOpen::Rebuild(Rebuild::Unfinished));
            check(&store, &theirs, &ours).await;
            store.close().await;
        }
        let (store, report) = open(&env, small(&meta)).await;
        assert!(matches!(report.index, IndexOpen::FromMark { .. }));
        check(&store, &theirs, &ours).await;
        store.close().await;
    });
}

#[test]
fn a_reader_answers_over_an_index_behind_its_segments_and_writes_nothing() {
    let first: Vec<Object> = (0..6).map(|n| Object::numbered(n, 200)).collect();
    let later: Vec<Object> = (6..10).map(|n| Object::numbered(n, 200)).collect();
    let all: Vec<Object> = first.iter().chain(&later).cloned().collect();
    let mut machine = Machine::new(7, DiskFaults::default());
    // The index in memory outlives the power cut, as a store that keeps it elsewhere would.
    let meta = MemMeta::new();
    let kept = meta.clone();
    machine.run(move |env| async move {
        let (store, _) = open(&env, indexed(&kept)).await;
        put_all(&store, &first).await;
        store.close().await;
        let (store, _) = open(&env, indexed(&kept)).await;
        put_all(&store, &later).await;
        std::mem::forget(store);
    });
    machine.crash();
    let kept = meta.clone();
    let everything = all.clone();
    let (report, revisions) = machine.run(move |env| async move {
        let revision = |meta: MemMeta| async move { meta.get(b"x").await.unwrap().revision };
        let before = revision(kept.clone()).await;
        mark(&env, "/reading").await;
        let (reader, report) = open_reading(&env, indexed(&kept)).await;
        check(&reader, &everything, &[]).await;
        reader.close().await;
        mark(&env, "/read").await;
        let after = revision(kept.clone()).await;
        // The opening for writing after it catches up.
        let (store, written) = open(&env, indexed(&kept)).await;
        assert_eq!(written.scanned, 4 * frame_len(200));
        store.close().await;
        let (store, caught_up) = open(&env, indexed(&kept)).await;
        assert_eq!(caught_up.scanned, 0);
        check(&store, &everything, &[]).await;
        store.close().await;
        (report, (before, after))
    });
    assert!(matches!(report.index, IndexOpen::FromMark { .. }));
    assert_eq!(report.scanned, 4 * frame_len(200));
    assert_eq!(revisions.0, revisions.1, "the reader wrote to the index");
    assert_eq!(
        writes(&between(&machine, "/reading", "/read")),
        Vec::<String>::new()
    );
}

/// A metadata store in memory whose transactions apply at once, and answer `delay` later.
#[derive(Clone, Debug)]
struct Slow {
    inner: MemMeta,
    delay: Duration,
}

impl MetaBackend for Slow {
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        let applied = self.inner.txn(txn);
        let delay = self.delay;
        async move {
            tokio::time::sleep(delay).await;
            applied.await
        }
    }

    fn get(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Read<Option<Entry>>, MetaError>> + Send {
        self.inner.get(key)
    }

    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, Entry)>>, MetaError>> + Send {
        self.inner.scan(range, limit)
    }
}

#[test]
fn a_put_is_answered_without_waiting_for_the_index() {
    let mut machine = Machine::new(8, disk_with_syncs_of(Duration::from_millis(5)));
    let (puts, close) = machine.run(|env| async move {
        let slow = Slow {
            inner: MemMeta::new(),
            delay: Duration::from_secs(1),
        };
        // Every put asks for its entry at once.
        let options = indexed(&slow).with_index_lag(0);
        let (store, _) = open(&env, options).await;
        let start = Instant::now();
        for n in 0..10 {
            Object::numbered(n, 100).put(&store).await.unwrap();
        }
        let puts = start.elapsed();
        let start = Instant::now();
        store.close().await;
        (puts, start.elapsed())
    });
    // Ten syncs of 5 ms, and the segment's making: no wait of a second for the index.
    assert!(puts < Duration::from_millis(200), "ten puts took {puts:?}");
    // The close waits for the entries.
    assert!(close >= Duration::from_secs(1), "the close took {close:?}");
}

#[test]
fn entries_are_written_only_once_their_frames_are_durable() {
    let mut rebuilds = Vec::new();
    for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
        for seed in 0..8 {
            let mut machine = Machine::new(
                seed,
                DiskFaults {
                    crash_mode: mode,
                    ..disk_with_syncs_of(Duration::from_millis(50))
                },
            );
            // The index outlives the power cut: if it ran ahead of the disk, the next
            // opening finds it so.
            let meta = MemMeta::new();
            let kept = meta.clone();
            let x = Object::numbered(seed, 300);
            let y = Object::numbered(seed + 100, 3000);
            let put = x.clone();
            machine.run(move |env| async move {
                let options = indexed(&kept).with_index_lag(0);
                let (store, _) = open(&env, options).await;
                put.put(&store).await.unwrap();
                let held = store.clone();
                tokio::spawn(async move { y.put(&held).await });
                // The frame of `y` is written, and its sync under way.
                tokio::time::sleep(Duration::from_millis(10)).await;
                std::mem::forget(store);
            });
            machine.crash();
            let report = machine.run(move |env| async move {
                let (store, report) = open(&env, indexed(&meta)).await;
                assert_eq!(store.get(x.id).await.unwrap(), Some(x.stored()));
                store.close().await;
                report
            });
            if !matches!(report.index, IndexOpen::FromMark { .. }) {
                rebuilds.push((mode, seed, report.index));
            }
        }
    }
    assert_eq!(rebuilds, Vec::new());
}

#[test]
fn an_object_held_only_in_a_foreign_frame_stays_unsupported_until_put() {
    let (a, b) = (Object::numbered(1, 100), Object::numbered(2, 100));
    let compressed = {
        let frame = Frame {
            id: a.id,
            tag: a.ty.tag(),
            codec: Codec::ZstdDict,
            raw_len: 100,
            payload: b"no dictionary here",
        };
        let mut out = Vec::new();
        frame::encode(&frame, &mut out).unwrap();
        out
    };
    let bytes = segment_bytes(1, &[&compressed, &b.frame()]);
    let mut machine = Machine::new(9, DiskFaults::default());
    machine.run(move |env| async move {
        write_file(&env, segment_path(1), bytes).await.unwrap();
        let meta = MemMeta::new();
        for round in 0..2 {
            let (store, report) = open(&env, indexed(&meta)).await;
            assert_eq!(report.scanned > 0, round == 0);
            assert!(matches!(
                store.get(a.id).await,
                Err(StoreError::Unsupported { id }) if id == a.id
            ));
            assert!(!store.contains(a.id).await.unwrap());
            check(&store, std::slice::from_ref(&b), &[]).await;
            store.close().await;
        }
        let (store, _) = open(&env, indexed(&meta)).await;
        assert_eq!(a.put(&store).await.unwrap(), Put::Stored);
        store.close().await;
        let (store, report) = open(&env, indexed(&meta)).await;
        assert_eq!(report.scanned, 0);
        check(&store, &[a.clone(), b.clone()], &[]).await;
        store.close().await;
    });
}

#[test]
fn the_index_names_the_first_copy_of_an_object() {
    let (a, b) = (Object::numbered(1, 300), Object::numbered(2, 300));
    let bytes = segment_bytes(1, &[&a.frame(), &b.frame(), &a.frame()]);
    let second = 16 + 2 * frame_len(300);
    let mut machine = Machine::new(10, DiskFaults::default());
    machine.run(move |env| async move {
        write_file(&env, segment_path(1), bytes).await.unwrap();
        let meta = MemMeta::new();
        let (store, report) = open(&env, indexed(&meta)).await;
        assert_eq!((report.frames, report.objects), (3, 2));
        store.close().await;
        // A byte of the second copy's payload flips: the first copy still answers.
        let fs = env.fs().clone();
        env.blocking(move || {
            let file = fs.open(&segment_path(1), &OpenOptions::read_write())?;
            file.write_all_at(&[0xff], second + 100)?;
            file.sync_data()
        })
        .await
        .unwrap();
        let (store, report) = open(&env, indexed(&meta)).await;
        assert_eq!(report.scanned, 0);
        check(&store, &[a.clone(), b.clone()], &[]).await;
        store.close().await;
    });
}

#[test]
fn damage_before_the_mark_keeps_the_last_segment_sealed() {
    let (a, b, c) = (
        Object::numbered(1, 100),
        Object::numbered(2, 100),
        Object::numbered(3, 100),
    );
    let bytes = segment_bytes(1, &[&a.frame(), &[0; 100], &b.frame()]);
    let mut machine = Machine::new(11, DiskFaults::default());
    machine.run(move |env| async move {
        write_file(&env, segment_path(1), bytes).await.unwrap();
        let meta = MemMeta::new();
        let (store, report) = open(&env, indexed(&meta)).await;
        assert_eq!((report.active, report.damaged.len()), (None, 1));
        store.close().await;
        let (store, report) = open(&env, indexed(&meta)).await;
        assert_eq!(report.scanned, 0);
        assert_eq!(report.active, None);
        assert_eq!(c.put(&store).await.unwrap(), Put::Stored);
        assert_eq!(store.stats().segments, 2);
        check(&store, &[a.clone(), b.clone(), c.clone()], &[]).await;
        store.close().await;
        let (store, report) = open(&env, indexed(&meta)).await;
        assert_eq!((report.scanned, report.active), (0, Some(2)));
        check(&store, &[a, b, c], &[]).await;
        store.close().await;
    });
}

#[test]
fn a_torn_tail_past_the_mark_is_cut_back_to_it() {
    let (a, b, c) = (
        Object::numbered(1, 300),
        Object::numbered(2, 300),
        Object::numbered(3, 300),
    );
    let mut machine = Machine::new(12, DiskFaults::default());
    machine.run(move |env| async move {
        let meta = MemMeta::new();
        let (store, _) = open(&env, indexed(&meta)).await;
        put_all(&store, &[a.clone(), b.clone()]).await;
        store.close().await;
        // Half a frame after the mark.
        let torn = c.frame()[..150].to_vec();
        let fs = env.fs().clone();
        let end = 16 + 2 * frame_len(300);
        env.blocking(move || {
            let file = fs.open(&segment_path(1), &OpenOptions::read_write())?;
            file.write_all_at(&torn, end)?;
            file.sync_data()
        })
        .await
        .unwrap();
        let (store, report) = open(&env, indexed(&meta)).await;
        assert_eq!(
            (report.torn, report.scanned, report.active),
            (150, 150, Some(1))
        );
        assert_eq!(c.put(&store).await.unwrap(), Put::Stored);
        store.close().await;
        let (store, report) = open(&env, indexed(&meta)).await;
        assert_eq!((report.scanned, report.objects), (0, 3));
        check(&store, &[a, b, c], &[]).await;
        store.close().await;
    });
}

#[test]
fn a_put_replaces_an_indexed_copy_that_fails_its_checks() {
    let (a, b) = (Object::numbered(1, 300), Object::numbered(2, 300));
    let mut machine = Machine::new(14, DiskFaults::default());
    let meta = MemMeta::new();
    let kept = meta.clone();
    let (object, other) = (a.clone(), b.clone());
    machine.run(move |env| async move {
        let (store, _) = open(&env, indexed(&kept)).await;
        put_all(&store, &[object.clone(), other]).await;
        store.close().await;
        // A byte of the payload of `a` flips, before the mark: no opening sees it.
        let fs = env.fs().clone();
        env.blocking(move || {
            let file = fs.open(&segment_path(1), &OpenOptions::read_write())?;
            file.write_all_at(&[0xff], 16 + 100)?;
            file.sync_data()
        })
        .await
        .unwrap();
        let (store, report) = open(&env, indexed(&kept)).await;
        assert_eq!(report.scanned, 0);
        assert!(matches!(
            store.get(object.id).await,
            Err(StoreError::Corrupt { .. })
        ));
        // The put finds the copy damaged, and writes another.
        assert_eq!(object.put(&store).await.unwrap(), Put::Stored);
        assert_eq!(store.get(object.id).await.unwrap(), Some(object.stored()));
        std::mem::forget(store);
    });
    // The power goes before the new entry is written: the new copy follows the mark.
    machine.crash();
    let reports = machine.run(move |env| async move {
        let (store, crashed) = open(&env, indexed(&meta)).await;
        check(&store, &[a.clone(), b.clone()], &[]).await;
        store.close().await;
        let (store, closed) = open(&env, indexed(&meta)).await;
        check(&store, &[a, b], &[]).await;
        store.close().await;
        (crashed, closed)
    });
    assert_eq!(reports.0.scanned, frame_len(300));
    assert_eq!(reports.1.scanned, 0);
    // The index counts `a` once, though it holds it at its second copy.
    assert_eq!(reports.1.objects, 2);
}

#[test]
fn an_object_stored_again_counts_once() {
    let (a, b) = (Object::numbered(1, 300), Object::numbered(2, 300));
    let mut machine = Machine::new(16, DiskFaults::default());
    let counts = machine.run(move |env| async move {
        let meta = MemMeta::new();
        let (store, _) = open(&env, indexed(&meta)).await;
        put_all(&store, &[a.clone(), b.clone()]).await;
        store.close().await;
        // A byte of the payload of `a` flips: a put of `a` writes another copy.
        let fs = env.fs().clone();
        env.blocking(move || {
            let file = fs.open(&segment_path(1), &OpenOptions::read_write())?;
            file.write_all_at(&[0xff], 16 + 100)?;
            file.sync_data()
        })
        .await
        .unwrap();
        let (store, _) = open(&env, indexed(&meta)).await;
        assert_eq!(a.put(&store).await.unwrap(), Put::Stored);
        let replaced = store.stats().objects;
        store.close().await;
        let (store, reopened) = open(&env, indexed(&meta)).await;
        let end = store.stats().bytes;
        store.close().await;
        // A copy of `b`, which the index holds before its mark, follows the mark.
        let copy = b.frame();
        let fs = env.fs().clone();
        env.blocking(move || {
            let file = fs.open(&segment_path(1), &OpenOptions::read_write())?;
            file.write_all_at(&copy, end)?;
            file.sync_data()
        })
        .await
        .unwrap();
        let (store, found) = open(&env, indexed(&meta)).await;
        assert_eq!(found.scanned, frame_len(300));
        store.close().await;
        let (store, written) = open(&env, indexed(&meta)).await;
        check(&store, &[a, b], &[]).await;
        let stats = store.stats().objects;
        store.close().await;
        (replaced, reopened.objects, written.objects, stats)
    });
    assert_eq!(counts, (2, 2, 2, 2));
}

/// A metadata store in memory that refuses its `refused`-th transaction (from 1) as
/// invalid, which applies nothing and stops nothing, as a store with smaller limits would.
#[derive(Clone, Debug)]
struct Refusing {
    inner: MemMeta,
    seen: Arc<AtomicI64>,
    refused: i64,
}

impl MetaBackend for Refusing {
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        let n = self.seen.fetch_add(1, Ordering::SeqCst) + 1;
        let applied = (n != self.refused).then(|| self.inner.txn(txn));
        async move {
            match applied {
                Some(applied) => applied.await,
                None => Err(MetaError::Invalid(InvalidTxn::TooManyOps {
                    count: 1000,
                    max: 100,
                })),
            }
        }
    }

    fn get(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Read<Option<Entry>>, MetaError>> + Send {
        self.inner.get(key)
    }

    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, Entry)>>, MetaError>> + Send {
        self.inner.scan(range, limit)
    }
}

#[test]
fn a_refused_transaction_of_a_flush_moves_no_mark_past_its_entries() {
    // 2,500 entries: a flush of three transactions. Each refused in turn.
    let objects: Vec<Object> = (0..2_500).map(|n| Object::numbered(n, 20)).collect();
    for refused in 1..=3 {
        let mut machine = Machine::new(17, DiskFaults::default());
        let all = objects.clone();
        let report = machine.run(move |env| async move {
            let meta = MemMeta::new();
            let refusing = Refusing {
                inner: meta.clone(),
                seen: Arc::default(),
                refused,
            };
            let (store, _) = open(&env, indexed(&refusing)).await;
            let mut puts = tokio::task::JoinSet::new();
            for chunk in all.chunks(250) {
                let (store, chunk) = (store.clone(), chunk.to_vec());
                puts.spawn(async move { put_all(&store, &chunk).await });
            }
            while let Some(done) = puts.join_next().await {
                done.unwrap();
            }
            store.close().await;
            let (store, report) = open(&env, indexed(&meta)).await;
            check(&store, &all, &[]).await;
            store.close().await;
            report
        });
        // Every object is found: the index trusted only entries it holds, or was rebuilt.
        assert!(
            matches!(report.index, IndexOpen::Rebuild(_))
                || report.scanned == 2_500 * frame_len(20),
            "transaction {refused} refused: {report:?}"
        );
    }
}

/// A metadata store in memory that counts its reads of one key.
#[derive(Clone, Debug)]
struct Counting {
    inner: MemMeta,
    gets: Arc<AtomicI64>,
}

impl MetaBackend for Counting {
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        self.inner.txn(txn)
    }

    fn get(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Read<Option<Entry>>, MetaError>> + Send {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(key)
    }

    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, Entry)>>, MetaError>> + Send {
        self.inner.scan(range, limit)
    }
}

#[test]
fn the_index_is_asked_once_per_object_in_a_session() {
    let objects: Vec<Object> = (0..3).map(|n| Object::numbered(n, 100)).collect();
    let mut machine = Machine::new(15, DiskFaults::default());
    let gets = machine.run(move |env| async move {
        let meta = MemMeta::new();
        let (store, _) = open(&env, indexed(&meta)).await;
        put_all(&store, &objects).await;
        store.close().await;
        let counting = Counting {
            inner: meta,
            gets: Arc::default(),
        };
        let (store, _) = open(&env, indexed(&counting)).await;
        for _ in 0..3 {
            check(&store, &objects, &[]).await;
            for object in &objects {
                assert_eq!(object.put(&store).await.unwrap(), Put::AlreadyPresent);
            }
        }
        store.close().await;
        counting.gets.load(Ordering::SeqCst)
    });
    // One read of the index per object: every later get, contains or put finds the
    // location in memory.
    assert_eq!(gets, 3);
}

#[test]
fn a_put_of_an_object_the_index_holds_writes_nothing() {
    let objects: Vec<Object> = (0..4).map(|n| Object::numbered(n, 100)).collect();
    let mut machine = Machine::new(13, DiskFaults::default());
    let all = objects.clone();
    machine.run(move |env| async move {
        let meta = MemMeta::new();
        let (store, _) = open(&env, indexed(&meta)).await;
        put_all(&store, &all).await;
        store.close().await;
        let (store, _) = open(&env, indexed(&meta)).await;
        mark(&env, "/putting").await;
        for object in &all {
            assert_eq!(object.put(&store).await.unwrap(), Put::AlreadyPresent);
        }
        mark(&env, "/put").await;
        store.close().await;
    });
    assert_eq!(
        writes(&between(&machine, "/putting", "/put")),
        Vec::<String>::new()
    );
    assert!(machine.file(&segment_path(2)).is_none());
}

/// A check that a deliberate bug of the index breaks: what it found wrong with the store
/// opened with these options, if anything.
type BugCheck = fn(Options) -> Option<String>;

/// The bugs of the index that a test of this file catches, each with the test.
fn caught(bug: Bug, test: BugCheck) {
    let found = test(Options::default().with_bug(bug));
    match found {
        Some(why) => println!("{bug:?}: caught: {why}"),
        None => panic!("{bug:?}: not caught"),
    }
}

/// Runs `test` on a machine and says what it found wrong: the message of its first panic.
fn wrong(seed: u64, test: impl FnOnce(&mut Machine)) -> Option<String> {
    let mut machine = Machine::new(seed, DiskFaults::default());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(&mut machine)));
    result.err().map(|payload| {
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
            .unwrap_or_default()
    })
}

/// The objects of a store whose index was written at a close are all found after it.
fn objects_after_a_close(options: Options) -> Option<String> {
    wrong(20, move |machine| {
        machine.run(move |env| async move {
            let meta = MemMeta::new();
            let options = options.with_index(Index::new(meta.clone(), PREFIX));
            let objects: Vec<Object> = (0..5).map(|n| Object::numbered(n, 100)).collect();
            let (store, _) = open(&env, options.clone()).await;
            put_all(&store, &objects).await;
            store.close().await;
            let (store, _) = open(&env, options).await;
            check(&store, &objects, &[]).await;
            store.close().await;
        });
    })
}

/// A store whose index outlives every crash, under a crash while a put syncs, never finds
/// its index ahead of its segments.
fn index_never_ahead(options: Options) -> Option<String> {
    let mut found = None;
    for (seed, options) in (0..).zip(std::iter::repeat_n(options, 8)) {
        found = found.or_else(|| {
            wrong(seed, move |machine| {
                machine.set_faults(disk_with_syncs_of(Duration::from_millis(50)));
                let meta = MemMeta::new();
                let options = options
                    .with_index(Index::new(meta.clone(), PREFIX))
                    .with_index_lag(0);
                let reopen = options.clone();
                machine.run(move |env| async move {
                    let (store, _) = open(&env, options).await;
                    Object::numbered(1, 300).put(&store).await.unwrap();
                    let held = store.clone();
                    tokio::spawn(async move { Object::numbered(2, 3000).put(&held).await });
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    std::mem::forget(store);
                });
                machine.crash();
                machine.run(move |env| async move {
                    let (store, report) = open(&env, reopen).await;
                    assert!(
                        matches!(report.index, IndexOpen::FromMark { .. }),
                        "the index ran ahead of the disk: {:?}",
                        report.index
                    );
                    store.close().await;
                });
            })
        });
    }
    found
}

/// A rebuild over another store's segments answers nothing of the old index.
fn rebuild_answers_nothing_old(options: Options) -> Option<String> {
    wrong(21, move |machine| {
        machine.run(move |env| async move {
            let meta = MemMeta::new();
            let options = options
                .with_index(Index::new(meta.clone(), PREFIX))
                .with_segment_size(800);
            let (ours, theirs) = (nine(0), nine(100));
            let (store, _) = open(&env, options.clone()).await;
            put_all(&store, &ours).await;
            store.close().await;
            for number in 1..=3 {
                let bytes = other_store_segment(&env, &theirs, number).await;
                write_file(&env, segment_path(number), bytes).await.unwrap();
            }
            let (store, _) = open(&env, options.clone()).await;
            check(&store, &theirs, &ours).await;
            store.close().await;
            let (store, _) = open(&env, options).await;
            check(&store, &theirs, &ours).await;
            store.close().await;
        });
    })
}

/// An index whose rebuild was cut short answers nothing of the old one.
fn unfinished_answers_nothing_old(options: Options) -> Option<String> {
    wrong(22, move |machine| {
        machine.run(move |env| async move {
            let meta = MemMeta::new();
            let small = Options::default()
                .with_index(Index::new(meta.clone(), PREFIX))
                .with_segment_size(800);
            let (ours, theirs) = (nine(0), nine(100));
            made(&env, &meta, &ours).await;
            for number in 1..=3 {
                let bytes = other_store_segment(&env, &theirs, number).await;
                write_file(&env, segment_path(number), bytes).await.unwrap();
            }
            let failing = Options::default()
                .with_segment_size(800)
                .with_index(Index::new(Failing::after(&meta, 1), PREFIX));
            let (store, _) = open(&env, failing).await;
            store.close().await;
            let _ = small;
            let reading = options
                .with_index(Index::new(meta.clone(), PREFIX))
                .with_segment_size(800);
            let (store, _) = open_reading(&env, reading).await;
            check(&store, &theirs, &ours).await;
            store.close().await;
        });
    })
}

/// A store whose segment was cut shorter than its index answers nothing it lost.
fn shorter_answers_nothing_lost(options: Options) -> Option<String> {
    wrong(23, move |machine| {
        machine.run(move |env| async move {
            let meta = MemMeta::new();
            let options = options
                .with_index(Index::new(meta.clone(), PREFIX))
                .with_segment_size(800);
            let ours = nine(0);
            let (store, _) = open(&env, options.clone()).await;
            put_all(&store, &ours).await;
            store.close().await;
            let fs = env.fs().clone();
            env.blocking(move || {
                let file = fs.open(&segment_path(3), &OpenOptions::read_write())?;
                file.set_len(16 + 202)?;
                file.sync_data()
            })
            .await
            .unwrap();
            let (store, _) = open(&env, options).await;
            check(&store, &ours[..7], &ours[7..]).await;
            store.close().await;
        });
    })
}

/// A store opened for reading writes nothing to its index.
fn reader_writes_nothing(options: Options) -> Option<String> {
    wrong(24, move |machine| {
        machine.run(move |env| async move {
            let meta = MemMeta::new();
            let options = options.with_index(Index::new(meta.clone(), PREFIX));
            let (store, _) = open(&env, options.clone()).await;
            put_all(&store, &[Object::numbered(1, 100)]).await;
            store.close().await;
            let before = meta.get(b"x").await.unwrap().revision;
            let (reader, _) = open_reading(&env, options).await;
            reader.close().await;
            let after = meta.get(b"x").await.unwrap().revision;
            assert_eq!(before, after, "the reader wrote to the index");
        });
    })
}

/// A put is answered in the time of its sync, not of the index's write.
fn put_does_not_wait(options: Options) -> Option<String> {
    wrong(25, move |machine| {
        machine.set_faults(disk_with_syncs_of(Duration::from_millis(5)));
        machine.run(move |env| async move {
            let slow = Slow {
                inner: MemMeta::new(),
                delay: Duration::from_secs(1),
            };
            let options = options
                .with_index(Index::new(slow, PREFIX))
                .with_index_lag(0);
            let (store, _) = open(&env, options).await;
            let start = Instant::now();
            for n in 0..10 {
                Object::numbered(n, 100).put(&store).await.unwrap();
            }
            let took = start.elapsed();
            assert!(took < Duration::from_millis(200), "ten puts took {took:?}");
            store.close().await;
        });
    })
}

#[test]
fn the_deliberate_bugs_of_the_index_are_caught() {
    caught(Bug::EntriesBeforeDurable, index_never_ahead);
    caught(Bug::MarkPastUnindexed, objects_after_a_close);
    caught(Bug::TrustPastMark, unfinished_answers_nothing_old);
    caught(Bug::RebuildWithoutClear, rebuild_answers_nothing_old);
    caught(Bug::TrustShorterSegment, shorter_answers_nothing_lost);
    caught(Bug::ReaderWrites, reader_writes_nothing);
    caught(Bug::PutWaitsForIndex, put_does_not_wait);
}

#[test]
fn the_checks_of_the_deliberate_bugs_pass_without_them() {
    let checks: [(&str, BugCheck); 7] = [
        ("index_never_ahead", index_never_ahead),
        ("objects_after_a_close", objects_after_a_close),
        (
            "unfinished_answers_nothing_old",
            unfinished_answers_nothing_old,
        ),
        ("rebuild_answers_nothing_old", rebuild_answers_nothing_old),
        ("shorter_answers_nothing_lost", shorter_answers_nothing_lost),
        ("reader_writes_nothing", reader_writes_nothing),
        ("put_does_not_wait", put_does_not_wait),
    ];
    for (name, check) in checks {
        assert_eq!(check(Options::default()), None, "{name}");
    }
}
