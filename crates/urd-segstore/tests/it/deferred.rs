//! A store that defers its syncs: a put is answered once its group is written, and a get
//! finds it at once; [`SegStore::sync`] makes durable what was written, the segment and the
//! directory of a segment the session created, and only then does the index take the
//! entries of those frames. A seal syncs first. A power cut loses any of the puts written
//! since the last sync, never one before it, and what it leaves, a range that does not
//! verify followed by frames that do included, opens, keeps every object synced, and takes
//! puts.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use support::{DIR, Machine, Object, segment_path};
use urd_env::sim::{CrashMode, DirSync, DiskFaults, SimEnv};
use urd_env::{Env, File, Fs, OpenOptions};
use urd_meta::{
    Entry as MetaEntry, Key, KeyRange, LocalMeta, LocalOptions, MetaBackend, MetaError, Outcome,
    Read, Txn,
};
use urd_segstore::{
    Bug, Index, IndexerDoing, Options, Put, Recovery, SegStore, StoreError, WriterDoing, segment,
};

/// The directory of the metadata store that holds the index.
const META: &str = "/meta";

/// The options of a store that defers its syncs, with its index in `meta`.
fn deferred(meta: &LocalMeta<SimEnv>) -> Options {
    Options::default()
        .with_index(Index::new(meta.clone(), b"objects/".to_vec()))
        .with_defer(true)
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

/// Leaves a mark in the trace: the making of the directory `path`.
async fn mark(env: &SimEnv, path: &str) {
    let (fs, path) = (env.fs().clone(), Path::new(path).to_path_buf());
    env.blocking(move || fs.create_dir_all(&path))
        .await
        .unwrap();
}

/// The disk events between the marks `from` and `to`.
fn between(machine: &Machine, from: &str, to: &str) -> Vec<String> {
    let events = machine.disk_events(0);
    let at = |name: &str| {
        let start = format!("create_dir_all {name} ");
        events
            .iter()
            .position(|event| event.starts_with(&start))
            .unwrap()
    };
    events[at(from)..at(to)].to_vec()
}

/// The syncs among `events`, of files and of directories, each with what it syncs.
fn syncs(events: &[String]) -> Vec<String> {
    events
        .iter()
        .filter(|event| event.starts_with("sync ") || event.starts_with("sync_dir "))
        .map(|event| event.split(" ->").next().unwrap().to_owned())
        .collect()
}

/// The sync of the segment `number`, as the trace shows it.
fn segment_sync(number: u64) -> String {
    format!("sync {}", segment_path(number).display())
}

/// The sync of the store's directory, as the trace shows it.
fn dir_sync() -> String {
    format!("sync_dir {DIR}")
}

/// Checks that each of `objects` is returned with its bytes or is absent, never other bytes
/// nor damage, and that `contains` agrees; returns those that are there.
async fn present(store: &SegStore<SimEnv>, objects: &[Object]) -> Vec<Object> {
    let mut there = Vec::new();
    for object in objects {
        match store.get(object.id).await {
            Ok(Some(stored)) => {
                assert_eq!(stored, object.stored(), "other bytes");
                there.push(object.clone());
            }
            Ok(None) => {}
            Err(error) => panic!("a get failed: {error}"),
        }
        let contains = store.contains(object.id).await.unwrap();
        assert_eq!(contains, there.last() == Some(object), "contains disagrees");
    }
    there
}

#[test]
fn a_deferred_put_is_answered_with_no_sync_and_a_get_finds_it_at_once() {
    let objects: Vec<Object> = (0..5).map(|n| Object::numbered(n, 300)).collect();
    let mut machine = Machine::new(1, DiskFaults::default());
    let all = objects.clone();
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, _) = open(&env, deferred(&meta)).await;
        mark(&env, "/put").await;
        for object in &all {
            assert_eq!(object.put(&store).await.unwrap(), Put::Stored);
        }
        mark(&env, "/answered").await;
        assert_eq!(present(&store, &all).await, all);
        store.close().await;
        meta.close().await.unwrap();
    });
    assert_eq!(
        syncs(&between(&machine, "/put", "/answered")),
        Vec::<String>::new()
    );
}

#[test]
fn the_activity_counts_the_puts_and_syncs_asked_and_answered() {
    let objects: Vec<Object> = (0..5).map(|n| Object::numbered(n, 300)).collect();
    let mut machine = Machine::new(3, DiskFaults::default());
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, _) = open(&env, deferred(&meta)).await;
        let start = store.activity();
        assert_eq!(start.writer, WriterDoing::Idle, "{start}");
        assert_eq!(start.indexer, IndexerDoing::Idle, "{start}");
        for object in &objects {
            object.put(&store).await.unwrap();
        }
        // An object put again is answered from memory: the writer never sees it.
        objects[0].put(&store).await.unwrap();
        let written = store.activity();
        assert_eq!(
            (written.puts_sent, written.puts_answered),
            (5, 5),
            "{written}"
        );
        assert_eq!((written.syncs_asked, written.syncs_answered), (0, 0));
        store.sync().await.unwrap();
        let synced = store.activity();
        assert_eq!(
            (synced.syncs_asked, synced.syncs_answered),
            (1, 1),
            "{synced}"
        );
        assert!(synced.flushes_asked >= 1, "{synced}");
        assert_eq!(synced.flushes_done, synced.flushes_asked, "{synced}");
        assert_eq!(synced.waiting_for_index, 0, "{synced}");
        assert_eq!(synced.writer, WriterDoing::Idle, "{synced}");
        store.close().await;
        let closed = store.activity();
        assert_eq!(closed.writer, WriterDoing::Stopped, "{closed}");
        assert_eq!(closed.indexer, IndexerDoing::Stopped, "{closed}");
        meta.close().await.unwrap();
    });
}

#[test]
fn a_sync_makes_what_was_written_durable_before_the_index_takes_it() {
    let objects: Vec<Object> = (0..5).map(|n| Object::numbered(n, 300)).collect();
    let mut machine = Machine::new(2, DiskFaults::default());
    let all = objects.clone();
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, _) = open(&env, deferred(&meta)).await;
        for object in &all {
            object.put(&store).await.unwrap();
        }
        mark(&env, "/sync").await;
        store.sync().await.unwrap();
        mark(&env, "/synced").await;
        // A sync with nothing written since syncs nothing.
        store.sync().await.unwrap();
        mark(&env, "/again").await;
    });
    // The segment, which this session made, then its directory; then the index's entries,
    // in the metadata store.
    let events = between(&machine, "/sync", "/synced");
    let synced = syncs(&events);
    assert_eq!(synced[..2], [segment_sync(1), dir_sync()], "{synced:#?}");
    // The file as the metadata store joins it: the separator is the system's.
    let meta_write = format!(
        "write {}",
        Path::new(META).join(urd_meta::LOCAL_FILE).display()
    );
    let first_entry = events
        .iter()
        .position(|event| event.starts_with(&meta_write))
        .unwrap();
    let last_object_sync = events
        .iter()
        .rposition(|event| event.starts_with("sync /store") || event.starts_with("sync_dir /store"))
        .unwrap();
    assert!(last_object_sync < first_entry, "{events:#?}");
    assert_eq!(
        syncs(&between(&machine, "/synced", "/again")),
        Vec::<String>::new()
    );

    // The power goes: everything synced is there, and indexed before the mark.
    machine.crash();
    let all = objects.clone();
    let report = machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, report) = open(&env, deferred(&meta)).await;
        assert_eq!(present(&store, &all).await, all);
        report
    });
    assert_eq!(report.scanned, 0, "{report:?}");
}

#[test]
fn a_power_cut_loses_any_put_written_since_the_last_sync_and_none_before() {
    let synced: Vec<Object> = (0..6).map(|n| Object::numbered(n, 400)).collect();
    let after: Vec<Object> = (6..12).map(|n| Object::numbered(n, 400)).collect();
    for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
        for seed in 0..6 {
            let mut machine = Machine::new(seed, DiskFaults::default());
            let (first, then) = (synced.clone(), after.clone());
            machine.run(move |env| async move {
                let meta = local_meta(&env).await;
                let (store, _) = open(&env, deferred(&meta)).await;
                for object in &first {
                    object.put(&store).await.unwrap();
                }
                store.sync().await.unwrap();
                // One at a time: a group each, so that a crash may keep any of them.
                for object in &then {
                    object.put(&store).await.unwrap();
                }
            });
            machine.set_faults(DiskFaults {
                crash_mode: mode,
                ..DiskFaults::default()
            });
            machine.crash();
            let (first, then) = (synced.clone(), after.clone());
            let new = Object::numbered(100, 400);
            let later = new.clone();
            machine.run(move |env| async move {
                let meta = local_meta(&env).await;
                let (store, _) = open(&env, deferred(&meta)).await;
                assert_eq!(
                    present(&store, &first).await,
                    first,
                    "{mode:?}, seed {seed}"
                );
                present(&store, &then).await;
                // It takes puts, and makes them durable.
                assert_eq!(later.put(&store).await.unwrap(), Put::Stored);
                store.sync().await.unwrap();
            });
            machine.crash();
            let (first, new) = (synced.clone(), vec![new]);
            machine.run(move |env| async move {
                let meta = local_meta(&env).await;
                let (store, _) = open(&env, deferred(&meta)).await;
                assert_eq!(
                    present(&store, &first).await,
                    first,
                    "{mode:?}, seed {seed}"
                );
                assert_eq!(present(&store, &new).await, new, "{mode:?}, seed {seed}");
            });
        }
    }
}

#[test]
fn a_range_never_synced_before_frames_that_verify_opens_keeps_the_synced_and_takes_puts() {
    let (a, b, c, d) = (
        Object::numbered(1, 300),
        Object::numbered(2, 300),
        Object::numbered(3, 300),
        Object::numbered(4, 300),
    );
    let mut machine = Machine::new(3, DiskFaults::default());
    let (first, second, third) = (a.clone(), b.clone(), c.clone());
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, _) = open(&env, deferred(&meta)).await;
        first.put(&store).await.unwrap();
        store.sync().await.unwrap();
        second.put(&store).await.unwrap();
        third.put(&store).await.unwrap();
    });
    // What a power cut may leave: the write of `b` never reached the disk, the later one of
    // `c` did. Made by hand, from a restart that keeps every write.
    machine.restart();
    let at = (segment::HEADER_LEN + a.frame().len()) as u64;
    let len = b.frame().len();
    machine.run(move |env| async move {
        let fs = env.fs().clone();
        env.blocking(move || {
            let file = fs.open(&segment_path(1), &OpenOptions::read_write())?;
            file.write_all_at(&vec![0; len], at)?;
            file.sync_data()
        })
        .await
        .unwrap();
    });
    let (kept, lost, later, new) = (a.clone(), b.clone(), c.clone(), d.clone());
    let report = machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, report) = open(&env, deferred(&meta)).await;
        let all = [kept.clone(), lost, later.clone()];
        assert_eq!(present(&store, &all).await, [kept, later]);
        assert_eq!(new.put(&store).await.unwrap(), Put::Stored);
        store.sync().await.unwrap();
        report
    });
    // The range is reported, and the segment sealed as it is: the put went to a new one.
    assert_eq!(report.damaged.len(), 1, "{report:?}");
    assert_eq!(report.active, None, "{report:?}");
    machine.crash();
    let all = vec![a.clone(), c.clone(), d.clone()];
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, report) = open(&env, deferred(&meta)).await;
        assert_eq!(present(&store, &all).await, all);
        assert_eq!(report.active, Some(2), "{report:?}");
    });
}

#[test]
fn a_seal_syncs_first_and_a_new_segment_waits_for_the_sync_call() {
    // Segments of two frames: the third put seals the first segment.
    let objects: Vec<Object> = (0..4).map(|n| Object::numbered(n, 500)).collect();
    let size = (segment::HEADER_LEN + 2 * objects[0].frame().len()) as u64;
    let mut machine = Machine::new(4, DiskFaults::default());
    let all = objects.clone();
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let options = deferred(&meta).with_segment_size(size);
        let (store, _) = open(&env, options).await;
        mark(&env, "/put").await;
        for object in &all[..3] {
            object.put(&store).await.unwrap();
        }
        mark(&env, "/sealed").await;
        all[3].put(&store).await.unwrap();
        mark(&env, "/sync").await;
        store.sync().await.unwrap();
        mark(&env, "/synced").await;
        store.close().await;
        meta.close().await.unwrap();
    });
    let events = between(&machine, "/put", "/sealed");
    let made = format!("open {} ", segment_path(2).display());
    let second = events
        .iter()
        .position(|event| event.starts_with(&made))
        .unwrap();
    // Before the second segment is made, the first is synced, and its directory, which
    // this session made; after it, nothing of the second is synced.
    assert_eq!(
        syncs(&events[..second]),
        [segment_sync(1), dir_sync()],
        "{events:#?}"
    );
    let objects_syncs = |events: &[String]| {
        syncs(events)
            .into_iter()
            .filter(|sync| sync.contains(DIR))
            .collect::<Vec<_>>()
    };
    assert_eq!(objects_syncs(&events[second..]), Vec::<String>::new());
    assert_eq!(
        objects_syncs(&between(&machine, "/sealed", "/sync")),
        Vec::<String>::new()
    );
    // The sync call syncs the new segment, and its directory.
    assert_eq!(
        objects_syncs(&between(&machine, "/sync", "/synced")),
        [segment_sync(2), dir_sync()]
    );
}

#[test]
fn the_end_of_a_sealed_segment_is_recorded_only_once_the_next_one_is_durable() {
    // Segments of two frames of 500 bytes and room for a small one, an index whose store
    // makes each entry durable at once, and a disk where each directory syncs on its own:
    // the index's syncs do not make the entry of a new segment durable. The third put seals
    // the first segment and starts a second, which is not durable yet; the power goes. The
    // first segment is the last again, and takes a small put: the index must not hold a
    // record of its end from before.
    let mut objects: Vec<Object> = (0..3).map(|n| Object::numbered(n, 500)).collect();
    objects.push(Object::numbered(3, 20));
    let size =
        (segment::HEADER_LEN + 2 * objects[0].frame().len() + 2 * objects[3].frame().len()) as u64;
    let mut machine = Machine::with_dir_sync(8, DiskFaults::default(), DirSync::Own);
    let first = objects[..3].to_vec();
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, _) = open(&env, deferred(&meta).with_segment_size(size)).await;
        for object in &first {
            object.put(&store).await.unwrap();
        }
        // Held open until the power goes.
        std::mem::forget((store, meta));
    });
    machine.crash();
    let fourth = objects[3].clone();
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, report) = open(&env, deferred(&meta).with_segment_size(size)).await;
        assert_eq!(report.active, Some(1), "{report:?}");
        fourth.put(&store).await.unwrap();
        store.sync().await.unwrap();
        std::mem::forget((store, meta));
    });
    machine.crash();
    let report = machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        open(&env, deferred(&meta).with_segment_size(size)).await.1
    });
    assert!(
        matches!(report.index, urd_segstore::IndexOpen::FromMark { .. }),
        "{report:?}"
    );
}

/// The first boot puts six objects and syncs, then puts six more, syncs every other one,
/// with the syncs of the disk slow; the power goes after `steps` steps of that.
fn cut_while_syncing(seed: u64, mode: CrashMode, steps: u64) -> Option<Vec<Object>> {
    let objects: Vec<Object> = (0..12).map(|n| Object::numbered(n, 700)).collect();
    let mut machine = Machine::new(seed, DiskFaults::default());
    let small = (segment::HEADER_LEN + 3 * objects[0].frame().len()) as u64;
    let all = objects.clone();
    let done = Arc::new(AtomicBool::new(false));
    let finished = done.clone();
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, _) = open(&env, deferred(&meta).with_segment_size(small)).await;
        for object in &all[..6] {
            object.put(&store).await.unwrap();
        }
        store.sync().await.unwrap();
        tokio::spawn(async move {
            for (i, object) in all[6..].iter().enumerate() {
                object.put(&store).await.unwrap();
                if i % 2 == 1 {
                    store.sync().await.unwrap();
                }
            }
            finished.store(true, Ordering::SeqCst);
            drop(meta);
        });
    });
    machine.set_faults(DiskFaults {
        crash_mode: mode,
        min_latency: Duration::from_millis(1),
        max_latency: Duration::from_millis(2),
        min_sync_latency: Duration::from_millis(2),
        max_sync_latency: Duration::from_millis(5),
        ..DiskFaults::default()
    });
    for _ in 0..steps {
        machine.sim.step().unwrap();
        if done.load(Ordering::SeqCst) {
            return None;
        }
    }
    machine.crash();
    machine.set_faults(DiskFaults::default());
    Some(machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, _) = open(&env, deferred(&meta).with_segment_size(small)).await;
        // Every object the index or the scan finds is returned whole: no entry names a
        // frame that the power cut lost.
        present(&store, &objects).await
    }))
}

#[test]
fn after_a_power_cut_at_any_moment_every_object_found_is_whole() {
    for (mode, seed) in [(CrashMode::Prefix, 5), (CrashMode::AnySubset, 6)] {
        let first: Vec<Object> = (0..6).map(|n| Object::numbered(n, 700)).collect();
        let mut cuts = 0;
        for steps in 0.. {
            let Some(there) = cut_while_syncing(seed, mode, steps) else {
                break;
            };
            // What was synced before the cuts is always there.
            assert_eq!(there[..6], first[..], "{mode:?}, cut after {steps} steps");
            cuts += 1;
        }
        assert!(cuts > 10, "{mode:?}: {cuts} cuts");
    }
}

#[test]
fn a_sync_on_a_disk_that_fails_poisons_the_store() {
    let mut machine = Machine::new(7, DiskFaults::default());
    let failed = machine.run(|env| async move {
        let meta = local_meta(&env).await;
        let (store, _) = open(&env, deferred(&meta)).await;
        Object::numbered(1, 300).put(&store).await.unwrap();
        store
    });
    machine.set_faults(DiskFaults {
        sync_error: 1.0,
        ..DiskFaults::default()
    });
    let said = machine.run(move |_env| async move {
        let sync = failed.sync().await;
        let put = Object::numbered(2, 300).put(&failed).await;
        format!(
            "{} {}",
            matches!(sync, Err(StoreError::Io(_))),
            matches!(put, Err(StoreError::Poisoned(_)))
        )
    });
    assert_eq!(said, "true true");
}

/// A close of a store that defers makes durable what was written since the last sync: a
/// power cut after the close keeps every object put before it, in both crash modes.
#[test]
fn a_close_makes_durable_what_was_written_since_the_last_sync() {
    let objects: Vec<Object> = (0..8).map(|n| Object::numbered(n, 400)).collect();
    for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
        for seed in 0..6 {
            let mut machine = Machine::new(seed, DiskFaults::default());
            let all = objects.clone();
            machine.run(move |env| async move {
                let meta = local_meta(&env).await;
                let (store, _) = open(&env, deferred(&meta)).await;
                for object in &all {
                    object.put(&store).await.unwrap();
                }
                store.close().await;
                meta.close().await.unwrap();
            });
            machine.set_faults(DiskFaults {
                crash_mode: mode,
                ..DiskFaults::default()
            });
            machine.crash();
            let all = objects.clone();
            machine.run(move |env| async move {
                let meta = local_meta(&env).await;
                let (store, _) = open(&env, deferred(&meta)).await;
                assert_eq!(present(&store, &all).await, all, "{mode:?}, seed {seed}");
            });
        }
    }
}

/// With an index that is due at once, and a slow disk, a sync still writes no entry of the
/// index before the segment and its directory are synced: the frames reach the index only
/// once durable, whatever the bound on the frames that wait.
#[test]
fn a_sync_with_the_index_due_at_once_writes_no_entry_before_the_segment_is_synced() {
    let objects: Vec<Object> = (0..5).map(|n| Object::numbered(n, 300)).collect();
    let mut machine = Machine::new(
        7,
        DiskFaults {
            min_sync_latency: Duration::from_millis(5),
            max_sync_latency: Duration::from_millis(5),
            ..DiskFaults::default()
        },
    );
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, _) = open(&env, deferred(&meta).with_index_lag(1)).await;
        for object in &objects {
            object.put(&store).await.unwrap();
        }
        mark(&env, "/sync").await;
        store.sync().await.unwrap();
        mark(&env, "/synced").await;
    });
    let events = between(&machine, "/sync", "/synced");
    let meta_write = format!(
        "write {}",
        Path::new(META).join(urd_meta::LOCAL_FILE).display()
    );
    let first_entry = events
        .iter()
        .position(|event| event.starts_with(&meta_write))
        .unwrap();
    let last_object_sync = events
        .iter()
        .rposition(|event| event.starts_with("sync /store") || event.starts_with("sync_dir /store"))
        .unwrap();
    assert!(last_object_sync < first_entry, "{events:#?}");
}

/// An index's store whose transactions never end, as a log that syncs the objects before
/// its entries waits on that sync: reads pass through.
#[derive(Clone)]
struct Stuck(LocalMeta<SimEnv>);

impl MetaBackend for Stuck {
    fn txn(&self, _txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        std::future::pending()
    }

    fn get(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Read<Option<MetaEntry>>, MetaError>> + Send {
        self.0.get(key)
    }

    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, MetaEntry)>>, MetaError>> + Send {
        self.0.scan(range, limit)
    }
}

#[test]
fn a_sync_of_the_segments_makes_the_puts_durable_without_waiting_for_the_index() {
    let objects: Vec<Object> = (0..8).map(|n| Object::numbered(n, 400)).collect();
    for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
        let mut machine = Machine::new(5, DiskFaults::default());
        let written = objects.clone();
        machine.run(move |env| async move {
            let meta = local_meta(&env).await;
            let options = Options::default()
                .with_index(Index::new(Stuck(meta), b"objects/".to_vec()))
                .with_defer(true)
                .with_index_lag(1);
            let (store, _) = open(&env, options).await;
            for object in &written {
                object.put(&store).await.unwrap();
            }
            store.sync_segments().await.unwrap();
            // A whole sync waits for the index, which never takes the entries.
            let whole = tokio::time::timeout(Duration::from_secs(30), store.sync()).await;
            assert!(whole.is_err(), "a whole sync returned with the index stuck");
        });
        machine.set_faults(DiskFaults {
            crash_mode: mode,
            ..DiskFaults::default()
        });
        machine.crash();
        let synced = objects.clone();
        machine.run(move |env| async move {
            let meta = local_meta(&env).await;
            let (store, _) = open(&env, deferred(&meta)).await;
            assert_eq!(present(&store, &synced).await, synced, "{mode:?}");
        });
    }
}

/// The syncs of the store's files and directory among `events`.
fn store_syncs(events: &[String]) -> Vec<String> {
    syncs(events)
        .into_iter()
        .filter(|sync| sync.starts_with("sync /store") || sync.starts_with("sync_dir /store"))
        .collect()
}

/// A store started ahead of its first put, as a workspace's bubble is when the workspace is
/// made, makes its first segment durable with the directory's entry then: the first sync
/// after a put syncs the segment alone, as does one after the store is opened again; and
/// a power cut right after the start leaves a store that opens and takes puts.
#[test]
fn a_store_started_ahead_makes_its_first_segment_durable_and_a_later_sync_syncs_no_directory() {
    let objects: Vec<Object> = (0..6).map(|n| Object::numbered(n, 300)).collect();
    let mut machine = Machine::new(8, DiskFaults::default());
    let (first, second) = (objects[..3].to_vec(), objects[3..].to_vec());
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, _) = open(&env, deferred(&meta)).await;
        mark(&env, "/start").await;
        store.start().await.unwrap();
        mark(&env, "/started").await;
        store.start().await.unwrap();
        mark(&env, "/again").await;
        for object in &first {
            object.put(&store).await.unwrap();
        }
        store.sync().await.unwrap();
        mark(&env, "/synced").await;
        store.close().await;
        let (store, _) = open(&env, deferred(&meta)).await;
        mark(&env, "/opened").await;
        for object in &second {
            object.put(&store).await.unwrap();
        }
        store.sync().await.unwrap();
        mark(&env, "/synced-again").await;
        store.close().await;
        meta.close().await.unwrap();
    });
    let started = store_syncs(&between(&machine, "/start", "/started"));
    assert_eq!(started, [segment_sync(1), dir_sync()]);
    assert_eq!(
        store_syncs(&between(&machine, "/started", "/again")),
        Vec::<String>::new()
    );
    assert_eq!(
        store_syncs(&between(&machine, "/again", "/synced")),
        [segment_sync(1)]
    );
    let again = store_syncs(&between(&machine, "/opened", "/synced-again"));
    assert_eq!(again, [segment_sync(1)]);

    // Started, then the power goes: the store opens with its segment, and takes puts.
    let mut machine = Machine::new(9, DiskFaults::default());
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, _) = open(&env, deferred(&meta)).await;
        store.start().await.unwrap();
    });
    machine.crash();
    let all = objects.clone();
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, _) = open(&env, deferred(&meta)).await;
        for object in &all {
            object.put(&store).await.unwrap();
        }
        store.sync().await.unwrap();
        assert_eq!(present(&store, &all).await, all);
    });
}

/// A store opened where it holds no segment syncs no directory of its own: nothing in it
/// has an entry to make durable. Started and never written, it opens again after a power
/// cut syncing nothing at all, as after a clean close: its index says the segment is
/// durable with its entry.
#[test]
fn a_store_with_no_segment_syncs_no_directory_and_one_started_opens_again_syncing_nothing() {
    let mut machine = Machine::new(10, DiskFaults::default());
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        mark(&env, "/open").await;
        let (store, _) = open(&env, deferred(&meta)).await;
        mark(&env, "/opened").await;
        store.start().await.unwrap();
        // Held open when the power goes.
        std::mem::forget((store, meta));
    });
    let opened = store_syncs(&between(&machine, "/open", "/opened"));
    assert_eq!(opened, Vec::<String>::new());
    machine.crash();
    let report = machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        mark(&env, "/again").await;
        let (store, report) = open(&env, deferred(&meta)).await;
        mark(&env, "/opened-again").await;
        store.close().await;
        meta.close().await.unwrap();
        report
    });
    assert!(
        matches!(report.index, urd_segstore::IndexOpen::FromMark { .. }),
        "{report:?}"
    );
    let again = syncs(&between(&machine, "/again", "/opened-again"));
    assert_eq!(again, Vec::<String>::new());
}

/// The first boot opens a store and starts it, on a disk whose directories sync each on
/// its own, with `bug`; its process stops after `steps` steps of the start. The second puts
/// objects and syncs them, and the power goes. Gives whether the third finds every one, or
/// `None` once the start finishes within `steps`.
fn stopped_while_starting(seed: u64, steps: u64, bug: Bug) -> Option<bool> {
    let objects: Vec<Object> = (0..4).map(|n| Object::numbered(n, 300)).collect();
    let options = move |meta: &LocalMeta<SimEnv>| deferred(meta).with_bug(bug);
    let mut machine = Machine::with_dir_sync(seed, DiskFaults::default(), DirSync::Own);
    let done = Arc::new(AtomicBool::new(false));
    let finished = done.clone();
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, _) = open(&env, options(&meta)).await;
        tokio::spawn(async move {
            store.start().await.unwrap();
            finished.store(true, Ordering::SeqCst);
            std::mem::forget((store, meta));
        });
    });
    machine.set_faults(DiskFaults {
        min_latency: Duration::from_millis(1),
        max_latency: Duration::from_millis(2),
        min_sync_latency: Duration::from_millis(2),
        max_sync_latency: Duration::from_millis(5),
        ..DiskFaults::default()
    });
    for _ in 0..steps {
        machine.sim.step().unwrap();
        if done.load(Ordering::SeqCst) {
            return None;
        }
    }
    machine.restart();
    machine.set_faults(DiskFaults::default());
    let put = objects.clone();
    machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, _) = open(&env, options(&meta)).await;
        for object in &put {
            object.put(&store).await.unwrap();
        }
        store.sync().await.unwrap();
        std::mem::forget((store, meta));
    });
    machine.crash();
    Some(machine.run(move |env| async move {
        let meta = local_meta(&env).await;
        let (store, _) = open(&env, options(&meta)).await;
        present(&store, &objects).await == objects
    }))
}

/// Whether some stop of the process while a store starts, for seeds and moments spread
/// over the start, loses an object synced after it, with `bug`.
fn a_stop_while_starting_loses_some(bug: Bug) -> bool {
    let mut stops = 0;
    for seed in 20..30 {
        for steps in 0.. {
            match stopped_while_starting(seed, steps, bug) {
                None => break,
                Some(false) => return true,
                Some(true) => stops += 1,
            }
        }
    }
    assert!(stops > 20, "{stops} stops");
    false
}

/// The index says a segment was started only once it is durable with its directory's
/// entry: an opening after a process stopped in the start, which trusts it and syncs no
/// directory, loses no object synced into that segment after, when the power goes.
#[test]
fn a_started_segment_is_in_the_index_only_once_durable_with_its_entry() {
    assert!(!a_stop_while_starting_loses_some(Bug::None));
}

#[test]
fn a_started_segment_said_durable_before_its_sync_is_caught() {
    assert!(a_stop_while_starting_loses_some(Bug::StartedBeforeSync));
}
