//! A repository opened to defer durability: its puts, records and transactions answer once
//! applied, and a barrier makes them durable in order, the segment synced first, then the
//! index's entries and everything held back in one commit of the metadata store. A close is
//! a barrier first. A put that comes during a barrier waits for it.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use support::{Machine, Object, mark, repo};
use urd_env::sim::{CrashMode, DiskFaults, SimEnv};
use urd_local::{BarrierDoing, Bug, Local, Options};
use urd_meta::{MetaBackend, Txn, Write};
use urd_store::{ObjectBackend, Stored};

/// The options of a repository that defers durability to its barriers.
fn deferred() -> Options {
    Options::default().with_defer(true)
}

async fn init(env: &SimEnv) -> Local<SimEnv> {
    Local::init(env.clone(), &repo(), deferred()).await.unwrap()
}

async fn open(env: &SimEnv) -> Local<SimEnv> {
    Local::open(env.clone(), &repo(), deferred()).await.unwrap()
}

/// Gives the disk of `machine` the faults `faults`.
fn set_faults(machine: &mut Machine, faults: DiskFaults) {
    machine.sim.set_disk_faults(support::HOST, faults).unwrap();
}

/// The disk events between the marks `from` and `to`.
fn between(machine: &Machine, from: &str, to: &str) -> Vec<String> {
    let events = machine.disk_events(0);
    let at = |name: &str| support::find(&events, 0, &format!("create_dir_all {name} ")).unwrap();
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

fn segment_sync(number: u64) -> String {
    let segment = repo()
        .join("objects")
        .join(urd_segstore::segment::file_name(number));
    format!("sync {}", segment.display())
}

fn objects_dir_sync() -> String {
    format!("sync_dir {}", repo().join("objects").display())
}

fn meta_sync() -> String {
    let file = repo().join("meta").join(urd_meta::LOCAL_FILE);
    format!("sync {}", file.display())
}

/// The bytes read of segments in `events`, but frame headers: what an opening scanned.
fn frame_bytes_read(events: &[String]) -> u64 {
    events
        .iter()
        .filter(|event| event.starts_with("read ") && event.contains(".seg @"))
        .map(|event| {
            let len = event.split(" +").nth(1).unwrap();
            len.split_whitespace()
                .next()
                .unwrap()
                .parse::<u64>()
                .unwrap()
        })
        .filter(|&len| len > urd_types::frame::HEADER_LEN as u64)
        .sum()
}

fn key(n: u64) -> Vec<u8> {
    format!("k/{n}").into_bytes()
}

/// Puts `objects`, sets a record for each that names it, and moves a key of the metadata
/// store, all held back.
async fn write(local: &Local<SimEnv>, objects: &[Object], first: u64) {
    for (n, object) in (first..).zip(objects) {
        local
            .put(object.ty, object.id, object.bytes.clone())
            .await
            .unwrap();
        local
            .set_record(key(n), object.id.as_bytes().to_vec())
            .await
            .unwrap();
    }
    let txn = Txn::new(
        Vec::new(),
        vec![Write::Put(b"head".to_vec(), first.to_be_bytes().to_vec())],
    );
    local.meta().txn(txn).await.unwrap();
}

/// What the repository holds of `objects`, written by [`write`] from `first`: for each,
/// whether the object is there whole, and whether its record is, which then names it.
async fn found(local: &Local<SimEnv>, objects: &[Object], first: u64) -> Vec<(bool, bool)> {
    let mut found = Vec::new();
    for (n, object) in (first..).zip(objects) {
        let stored = local.get(object.id).await.unwrap();
        let whole = Stored {
            ty: object.ty,
            bytes: object.bytes.clone(),
        };
        assert!(
            stored.is_none() || stored.as_ref() == Some(&whole),
            "other bytes"
        );
        let record = local.record(&key(n)).await.unwrap();
        if let Some(record) = &record {
            assert_eq!(record, object.id.as_bytes(), "a record of other bytes");
            assert!(
                stored.is_some(),
                "a record names object {n}, which is not there"
            );
        }
        found.push((stored.is_some(), record.is_some()));
    }
    found
}

#[test]
fn the_activity_counts_the_barriers_and_the_puts_of_the_store_of_objects() {
    let objects: Vec<Object> = (0..4).map(|n| Object::numbered(n, 400)).collect();
    let mut machine = Machine::new(4);
    machine.run(move |env| async move {
        let local = init(&env).await;
        write(&local, &objects, 0).await;
        let written = local.activity();
        assert_eq!((written.puts_at_gate, written.puts_in), (0, 0), "{written}");
        assert_eq!(written.objects.puts_answered, 4, "{written}");
        assert_eq!(written.barrier, BarrierDoing::None, "{written}");
        local.barrier().await.unwrap();
        local.barrier().await.unwrap();
        let synced = local.activity();
        assert_eq!(
            (synced.barriers_asked, synced.barriers_answered),
            (2, 2),
            "{synced}"
        );
        assert_eq!(synced.barrier, BarrierDoing::None, "{synced}");
        assert_eq!(
            (synced.objects.syncs_asked, synced.objects.syncs_answered),
            (2, 2),
            "{synced}"
        );
        assert_eq!(
            (synced.meta.barriers_asked, synced.meta.barriers_answered),
            (2, 2),
            "{synced}"
        );
        assert_eq!(
            synced.meta.txns_submitted, synced.meta.txns_answered,
            "{synced}"
        );
        local.close().await.unwrap();
    });
}

#[test]
fn a_barrier_syncs_the_segment_then_commits_the_metadata_once_and_nothing_before() {
    let objects: Vec<Object> = (0..4).map(|n| Object::numbered(n, 400)).collect();
    let mut machine = Machine::new(1);
    let all = objects.clone();
    machine.run(move |env| async move {
        let local = init(&env).await;
        mark(&env, "/held");
        write(&local, &all, 0).await;
        mark(&env, "/barrier");
        local.barrier().await.unwrap();
        mark(&env, "/again");
        // Nothing held back: nothing to sync.
        local.barrier().await.unwrap();
        mark(&env, "/done");
    });
    // Held back: nothing synced, of the metadata store above all.
    assert_eq!(
        syncs(&between(&machine, "/held", "/barrier")),
        Vec::<String>::new()
    );
    // The segment this session made, and its directory; then one commit of two phases of
    // the metadata store, which holds the index's entries for the segment's frames.
    assert_eq!(
        syncs(&between(&machine, "/barrier", "/again")),
        [
            segment_sync(1),
            objects_dir_sync(),
            meta_sync(),
            meta_sync()
        ]
    );
    assert_eq!(
        syncs(&between(&machine, "/again", "/done")),
        Vec::<String>::new()
    );

    // The power goes: everything is there, and the opening reads no frame, as the index's
    // entries were in the barrier's commit.
    machine.crash();
    let all = objects.clone();
    machine.run(move |env| async move {
        mark(&env, "/open");
        let local = open(&env).await;
        mark(&env, "/opened");
        assert_eq!(found(&local, &all, 0).await, [(true, true); 4]);
    });
    assert_eq!(frame_bytes_read(&between(&machine, "/open", "/opened")), 0);
}

#[test]
fn a_power_cut_keeps_the_last_barrier_whole_and_no_record_without_its_object() {
    let first: Vec<Object> = (0..4).map(|n| Object::numbered(n, 400)).collect();
    let second: Vec<Object> = (4..8).map(|n| Object::numbered(n, 400)).collect();
    for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
        for seed in 0..4 {
            let mut machine = Machine::new(seed);
            let (one, two) = (first.clone(), second.clone());
            // Held open, the second batch held back, until the power goes.
            let _held = machine.run(move |env| async move {
                let local = init(&env).await;
                write(&local, &one, 0).await;
                local.barrier().await.unwrap();
                write(&local, &two, 4).await;
                local
            });
            set_faults(
                &mut machine,
                DiskFaults {
                    crash_mode: mode,
                    ..DiskFaults::default()
                },
            );
            machine.crash();
            let (one, two) = (first.clone(), second.clone());
            machine.run(move |env| async move {
                let local = open(&env).await;
                assert_eq!(found(&local, &one, 0).await, [(true, true); 4]);
                // The records of the second batch went with the metadata: none is there.
                let later = found(&local, &two, 4).await;
                assert!(
                    later.iter().all(|&(_, record)| !record),
                    "{mode:?}: {later:?}"
                );
                local.close().await.unwrap();
            });
        }
    }
}

#[test]
fn a_close_with_writes_held_back_makes_them_durable() {
    let objects: Vec<Object> = (0..4).map(|n| Object::numbered(n, 400)).collect();
    let mut machine = Machine::new(2);
    let all = objects.clone();
    machine.run(move |env| async move {
        let local = init(&env).await;
        write(&local, &all, 0).await;
        local.close().await.unwrap();
    });
    machine.crash();
    let all = objects.clone();
    machine.run(move |env| async move {
        let local = open(&env).await;
        assert_eq!(found(&local, &all, 0).await, [(true, true); 4]);
    });
}

#[test]
fn a_close_that_can_not_make_its_writes_durable_says_so_and_keeps_the_last_barrier() {
    let first: Vec<Object> = (0..3).map(|n| Object::numbered(n, 400)).collect();
    let second: Vec<Object> = (3..6).map(|n| Object::numbered(n, 400)).collect();
    for seed in 0..4 {
        let mut machine = Machine::new(seed);
        let (one, two) = (first.clone(), second.clone());
        let local = machine.run(move |env| async move {
            let local = init(&env).await;
            write(&local, &one, 0).await;
            local.barrier().await.unwrap();
            write(&local, &two, 3).await;
            local
        });
        set_faults(
            &mut machine,
            DiskFaults {
                sync_error: 1.0,
                ..DiskFaults::default()
            },
        );
        let closing = local.clone();
        let closed = machine.run(move |_env| async move { closing.close().await });
        assert!(
            closed.is_err(),
            "seed {seed}: the close answered {closed:?}"
        );
        drop(local);
        set_faults(&mut machine, DiskFaults::default());
        machine.crash();
        let (one, two) = (first.clone(), second.clone());
        machine.run(move |env| async move {
            let local = open(&env).await;
            assert_eq!(found(&local, &one, 0).await, [(true, true); 3]);
            // All of the second batch's records, or none, and never one without its object.
            let later = found(&local, &two, 3).await;
            let records: Vec<bool> = later.iter().map(|&(_, record)| record).collect();
            assert!(
                records == [true; 3] || records == [false; 3],
                "seed {seed}: {later:?}"
            );
        });
    }
}

#[test]
fn a_put_that_comes_during_a_barrier_is_answered_after_it() {
    assert_eq!(
        answers_of_a_put_during_a_barrier(deferred()),
        ["barrier", "put"]
    );
}

#[test]
fn the_check_of_the_gate_catches_puts_that_pass_a_barrier() {
    let passing = deferred().with_bug(Bug::PutsPassBarrier);
    assert_eq!(
        answers_of_a_put_during_a_barrier(passing),
        ["put", "barrier"]
    );
}

/// The order of the answers to a barrier, slow to sync, and to a put sent while it runs,
/// in a repository opened with `options`.
fn answers_of_a_put_during_a_barrier(options: Options) -> Vec<&'static str> {
    let mut machine = Machine::with_faults(
        3,
        DiskFaults {
            min_sync_latency: Duration::from_millis(5),
            max_sync_latency: Duration::from_millis(5),
            ..DiskFaults::default()
        },
    );
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let log = order.clone();
    machine.run(move |env| async move {
        let local = Local::init(env.clone(), &repo(), options).await.unwrap();
        let first = Object::numbered(1, 400);
        local
            .put(first.ty, first.id, first.bytes.clone())
            .await
            .unwrap();
        let barrier = {
            let (local, log) = (local.clone(), log.clone());
            tokio::spawn(async move {
                local.barrier().await.unwrap();
                log.lock().unwrap().push("barrier");
            })
        };
        // The barrier is under way, syncing the segment.
        tokio::time::sleep(Duration::from_millis(2)).await;
        let second = Object::numbered(2, 400);
        local
            .put(second.ty, second.id, second.bytes.clone())
            .await
            .unwrap();
        log.lock().unwrap().push("put");
        barrier.await.unwrap();
        local.close().await.unwrap();
    });
    order.lock().unwrap().clone()
}

#[test]
fn a_repository_that_does_not_defer_answers_a_barrier_with_no_sync() {
    let mut machine = Machine::new(4);
    machine.run(move |env| async move {
        let local = support::init(&env).await.unwrap();
        let object = Object::numbered(1, 400);
        local
            .put(object.ty, object.id, object.bytes.clone())
            .await
            .unwrap();
        mark(&env, "/barrier");
        local.barrier().await.unwrap();
        mark(&env, "/done");
        local.close().await.unwrap();
    });
    assert_eq!(
        syncs(&between(&machine, "/barrier", "/done")),
        Vec::<String>::new()
    );
}
