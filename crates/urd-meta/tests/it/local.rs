//! The store on disk: its file, what survives a close, a power cut or a disk error, grouped
//! commits, and that dropping it touches no file.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use support::{everything, in_sim, remove_tree, runtime, scratch_dir};
use urd_env::sim::{CrashMode, DirSync, DiskFaults, EventKind, Sim, SimBuilder, SimEnv, Trace};
use urd_env::{Env, File as _, Fs, OpenOptions, RealEnv};
use urd_meta::{
    Cond, InvalidTxn, KeyRange, LOCAL_FILE, LocalMeta, LocalOptions, MetaBackend, MetaError,
    Outcome, Txn, Write, append_key,
};

const HOST: &str = "store";

fn dir() -> PathBuf {
    PathBuf::from("/data")
}

fn file() -> PathBuf {
    dir().join(LOCAL_FILE)
}

async fn open<E: Env>(env: &E) -> Result<LocalMeta<E>, MetaError> {
    LocalMeta::open(env.clone(), &dir(), LocalOptions::default()).await
}

fn put(key: &[u8], value: &[u8]) -> Txn {
    Txn::new(Vec::new(), vec![Write::Put(key.to_vec(), value.to_vec())])
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn io_error(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

/// The keys of the store, as numbers: the tests below write `u64` keys.
async fn numbers<M: MetaBackend>(meta: &M) -> Result<Vec<u64>, MetaError> {
    let all = everything(meta).await?;
    Ok(all
        .value
        .iter()
        .filter_map(|(key, _)| Some(u64::from_be_bytes(key.as_slice().try_into().ok()?)))
        .collect())
}

/// The disk events on the store's file in `events`.
fn file_events(trace: &Trace, from: usize, to: usize) -> Vec<String> {
    trace.events()[from..to]
        .iter()
        .filter(|event| event.kind == EventKind::Disk && event.detail.contains(LOCAL_FILE))
        .map(ToString::to_string)
        .collect()
}

#[test]
fn a_new_store_is_empty_at_revision_zero_in_one_file() {
    let names = in_sim(1, |env| async move {
        let meta = open(&env).await.map_err(text)?;
        let all = everything(&meta).await.map_err(text)?;
        if all.revision != 0 || !all.value.is_empty() {
            return Err(format!("a new store holds {all:?}"));
        }
        meta.close().await.map_err(text)?;
        let entries = env.fs().read_dir(&dir()).map_err(text)?;
        Ok(entries
            .into_iter()
            .map(|entry| entry.name.to_string_lossy().into_owned())
            .collect::<Vec<_>>())
    })
    .unwrap();
    assert_eq!(names, [LOCAL_FILE]);
}

#[test]
fn the_state_survives_closing_and_opening_again() {
    in_sim(2, |env| async move {
        let meta = open(&env).await.map_err(text)?;
        meta.txn(put(b"k", b"v")).await.map_err(text)?;
        let log = Txn::new(
            vec![Cond::VersionEq(b"k".to_vec(), 1)],
            vec![Write::Append {
                prefix: b"log/".to_vec(),
                value: b"x".to_vec(),
            }],
        );
        meta.txn(log).await.map_err(text)?;
        let before = everything(&meta).await.map_err(text)?;
        meta.close().await.map_err(text)?;

        let meta = open(&env).await.map_err(text)?;
        let after = everything(&meta).await.map_err(text)?;
        if after != before {
            return Err(format!("before {before:?}, after {after:?}"));
        }
        let next = meta.txn(put(b"j", b"")).await.map_err(text)?;
        if next != (Outcome::Committed { revision: 3 }) {
            return Err(format!("the revision went on as {next:?}"));
        }
        meta.close().await.map_err(text)
    })
    .unwrap();
}

#[test]
fn transactions_apply_in_the_order_they_are_submitted() {
    let answers = in_sim(3, |env| async move {
        let meta = open(&env).await.map_err(text)?;
        let claim = |value: &[u8]| {
            Txn::new(
                vec![Cond::Absent(b"k".to_vec())],
                vec![Write::Put(b"k".to_vec(), value.to_vec())],
            )
        };
        // Both are submitted before either is awaited, and the second is awaited first.
        let first = meta.txn(claim(b"1"));
        let second = meta.txn(claim(b"2"));
        let second = second.await.map_err(text)?;
        let first = first.await.map_err(text)?;
        let value = meta.get(b"k").await.map_err(text)?.value.unwrap().value;
        meta.close().await.map_err(text)?;
        Ok((first, second, value))
    })
    .unwrap();
    assert_eq!(
        answers,
        (
            Outcome::Committed { revision: 1 },
            Outcome::Conflict { failed: vec![0] },
            b"1".to_vec()
        )
    );
}

/// How many times the store's file was synced in a run that commits `count` transactions,
/// all submitted at once or one after the other.
fn syncs(count: u64, at_once: bool) -> usize {
    let mut sim = Sim::new(4);
    sim.client("test", move |env| async move {
        let meta = open(&env).await.map_err(io_error)?;
        if at_once {
            let pending: Vec<_> = (0..count)
                .map(|i| meta.txn(put(&i.to_be_bytes(), b"")))
                .collect();
            for answer in pending {
                answer.await.map_err(io_error)?;
            }
        } else {
            for i in 0..count {
                meta.txn(put(&i.to_be_bytes(), b""))
                    .await
                    .map_err(io_error)?;
            }
        }
        meta.close().await.map_err(io_error)
    })
    .unwrap();
    sim.run().unwrap();
    sim.trace()
        .events()
        .iter()
        .filter(|event| {
            event
                .detail
                .starts_with(&format!("sync {}", file().display()))
        })
        .count()
}

#[test]
fn transactions_that_wait_together_share_one_commit() {
    // Opening and closing sync the file a few times too.
    let one_by_one = syncs(100, false);
    let together = syncs(100, true);
    assert!(one_by_one >= 100, "{one_by_one} syncs for 100 commits");
    assert!(
        together * 4 < one_by_one,
        "{together} syncs together, {one_by_one} one by one"
    );
}

/// Makes the directory `path`: an event to find in the trace.
fn mark<E: Env>(env: &E, path: &str) -> io::Result<()> {
    env.fs().create_dir_all(Path::new(path))
}

/// How many times the store's file was synced between the events `from` and `to`.
fn file_syncs(trace: &Trace, from: usize, to: usize) -> usize {
    let sync = format!("sync {} ->", file().display());
    trace.events()[from..to]
        .iter()
        .filter(|event| event.detail.starts_with(&sync))
        .count()
}

#[test]
fn a_commit_syncs_the_file_twice() {
    // Once with the new pages and a header that names them, once with the header that makes
    // them the commit.
    let mut sim = Sim::new(12);
    sim.client("test", |env| async move {
        let meta = open(&env).await.map_err(io_error)?;
        mark(&env, "/before")?;
        meta.txn(put(b"k", b"v")).await.map_err(io_error)?;
        mark(&env, "/after")?;
        meta.close().await.map_err(io_error)
    })
    .unwrap();
    sim.run().unwrap();
    let trace = sim.trace();
    let before = find(&trace, 0, |e| e.starts_with("create_dir_all /before "));
    let after = find(&trace, before, |e| e.starts_with("create_dir_all /after "));
    assert_eq!(
        file_syncs(&trace, before, after),
        2,
        "{:#?}",
        file_events(&trace, before, after)
    );
}

#[test]
fn a_transaction_found_invalid_at_its_commit_fails_alone_in_its_group() {
    const COUNT: usize = 5;
    let answers = Rc::new(RefCell::new(None));
    let out = answers.clone();
    let mut sim = Sim::new(13);
    sim.client("test", move |env| async move {
        let options = LocalOptions {
            max_group_txns: COUNT,
            ..LocalOptions::default()
        };
        let meta = LocalMeta::open(env.clone(), &dir(), options)
            .await
            .map_err(io_error)?;
        // It commits second, at revision 2: its append's key is the key it puts.
        let invalid = Txn::new(
            Vec::new(),
            vec![
                Write::Append {
                    prefix: b"log/".to_vec(),
                    value: b"x".to_vec(),
                },
                Write::Put(append_key(b"log/", 2), b"y".to_vec()),
            ],
        );
        let append = Txn::new(
            Vec::new(),
            vec![Write::Append {
                prefix: b"log/".to_vec(),
                value: b"z".to_vec(),
            }],
        );
        mark(&env, "/before")?;
        // All submitted before the first await: the committer takes them as one group.
        let pending = [
            meta.txn(put(b"a", b"")),
            meta.txn(invalid),
            meta.txn(put(b"b", b"")),
            meta.txn(append),
            meta.txn(put(b"c", b"")),
        ];
        let mut got = Vec::new();
        for answer in pending {
            got.push(answer.await);
        }
        mark(&env, "/after")?;
        // The store goes on.
        let next = meta.txn(put(b"d", b"")).await;
        mark(&env, "/next")?;
        let all = everything(&meta).await;
        *out.borrow_mut() = Some((got, next, all));
        meta.close().await.map_err(io_error)
    })
    .unwrap();
    sim.run().unwrap();

    let (got, next, all) = answers.borrow_mut().take().unwrap();
    assert_eq!(got.len(), COUNT);
    assert!(
        matches!(
            got.as_slice(),
            [
                Ok(Outcome::Committed { revision: 1 }),
                Err(MetaError::Invalid(InvalidTxn::KeyWrittenTwice {
                    first: 0,
                    second: 1
                })),
                Ok(Outcome::Committed { revision: 2 }),
                Ok(Outcome::Committed { revision: 3 }),
                Ok(Outcome::Committed { revision: 4 }),
            ]
        ),
        "{got:?}"
    );
    assert!(
        matches!(next, Ok(Outcome::Committed { revision: 5 })),
        "{next:?}"
    );
    let keys: Vec<Vec<u8>> = all.unwrap().value.into_iter().map(|(key, _)| key).collect();
    let expected = [
        b"a".to_vec(),
        b"b".to_vec(),
        b"c".to_vec(),
        b"d".to_vec(),
        append_key(b"log/", 3),
    ];
    assert_eq!(keys, expected);
    // The five shared one commit: as many syncs as the one after them.
    let trace = sim.trace();
    let before = find(&trace, 0, |e| e.starts_with("create_dir_all /before "));
    let after = find(&trace, before, |e| e.starts_with("create_dir_all /after "));
    let then = find(&trace, after, |e| e.starts_with("create_dir_all /next "));
    let (group, one) = (
        file_syncs(&trace, before, after),
        file_syncs(&trace, after, then),
    );
    assert!(
        one > 0 && group == one,
        "{group} syncs for the group, {one} for one"
    );
}

#[test]
fn a_closed_store_refuses_every_call() {
    in_sim(5, |env| async move {
        let meta = open(&env).await.map_err(text)?;
        let other = meta.clone();
        meta.close().await.map_err(text)?;
        let txn = other.txn(put(b"k", b"")).await;
        let get = other.get(b"k").await;
        let scan = other.scan(KeyRange::all(), 1).await;
        if !matches!(txn, Err(MetaError::Closed))
            || !matches!(get, Err(MetaError::Closed))
            || !matches!(scan, Err(MetaError::Closed))
        {
            return Err(format!("{txn:?} {get:?} {scan:?}"));
        }
        // Closing again is harmless.
        other.close().await.map_err(text)
    })
    .unwrap();
}

#[test]
fn a_file_that_is_not_a_store_is_refused() {
    let result = in_sim(6, |env| async move {
        env.fs().create_dir_all(&dir()).map_err(text)?;
        let garbage = env
            .fs()
            .open(&file(), &OpenOptions::create())
            .map_err(text)?;
        garbage.write_all_at(&[0xA5; 10_000], 0).map_err(text)?;
        drop(garbage);
        match open(&env).await {
            Ok(_) => Err("a file of garbage opened as a store".to_owned()),
            Err(error) => Ok(error),
        }
    })
    .unwrap();
    assert!(matches!(result, MetaError::Corrupt(_)), "{result:?}");
}

// ----- hosts that crash -----

/// What each boot of a host saw: the numbers in the store when it opened, or why it couldn't.
type Boots = Rc<RefCell<Vec<Result<Vec<u64>, String>>>>;

/// A host that, at each boot, opens the store, records what it holds, and then commits the
/// numbers after the largest one it found, one at a time, recording the numbers answered.
fn counting_host(sim: &mut Sim<'_>, boots: &Boots, answered: &Rc<RefCell<Vec<u64>>>) {
    let (boots, answered) = (boots.clone(), answered.clone());
    sim.host(HOST, move |env| {
        let (boots, answered) = (boots.clone(), answered.clone());
        async move {
            let meta = match open(&env).await {
                Ok(meta) => meta,
                Err(error) => {
                    boots.borrow_mut().push(Err(error.to_string()));
                    return Err(io_error(error));
                }
            };
            let found = numbers(&meta).await.map_err(io_error)?;
            let mut next = found.iter().max().map_or(0, |n| n + 1);
            boots.borrow_mut().push(Ok(found));
            loop {
                let txn = Txn::new(
                    vec![Cond::Absent(next.to_be_bytes().to_vec())],
                    vec![Write::Put(next.to_be_bytes().to_vec(), vec![7; 700])],
                );
                match meta.txn(txn).await {
                    Ok(Outcome::Committed { .. }) => answered.borrow_mut().push(next),
                    Ok(conflict) => return Err(io_error(format!("{conflict:?}"))),
                    Err(error) => return Err(io_error(error)),
                }
                next += 1;
            }
        }
    })
    .unwrap();
}

/// Restarts the host, and returns what its new boot found, once it has.
fn reboot(sim: &mut Sim<'_>, boots: &Boots) -> Result<Vec<u64>, String> {
    let before = boots.borrow().len();
    sim.restart(HOST).unwrap();
    let deadline = sim.elapsed() + Duration::from_secs(5);
    while boots.borrow().len() == before {
        assert!(sim.elapsed() < deadline, "the store never opened again");
        sim.step().unwrap();
    }
    boots.borrow().last().unwrap().clone()
}

/// Checks that a boot found every number answered before it, and no number after the one
/// in flight.
fn check_boot(found: &Result<Vec<u64>, String>, answered: &[u64], context: &str) {
    let found = match found {
        Ok(found) => found,
        Err(why) => panic!("{context}: the store didn't open: {why}"),
    };
    for number in answered {
        assert!(found.contains(number), "{context}: lost {number}");
    }
    let limit = answered.last().map_or(0, |n| n + 1);
    assert!(
        found.iter().all(|n| *n <= limit),
        "{context}: found {found:?}, after {answered:?}"
    );
}

#[test]
fn a_power_cut_keeps_every_answered_commit() {
    for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
        for seed in 0..6 {
            let mut sim = SimBuilder::new(seed).build();
            let boots = Boots::default();
            let answered = Rc::new(RefCell::new(Vec::new()));
            counting_host(&mut sim, &boots, &answered);
            let faults = DiskFaults {
                crash_mode: mode,
                ..DiskFaults::default()
            };
            sim.set_disk_faults(HOST, faults).unwrap();
            let mut rng = sim.rng("cuts");
            for cut in 1..4 {
                sim.run_for(Duration::from_micros(rng.below(20_000) + 1))
                    .unwrap();
                sim.crash(HOST).unwrap();
                let before = answered.borrow().clone();
                let found = reboot(&mut sim, &boots);
                check_boot(
                    &found,
                    &before,
                    &format!("{mode:?}, seed {seed}, cut {cut}"),
                );
            }
        }
    }
}

#[test]
fn a_read_never_answers_with_a_commit_that_is_not_yet_durable() {
    // A task reads `k` every millisecond. At 20 ms another commits a new value, and its sync
    // takes 50 ms: until it returns, a power cut can undo the commit, so no read may show it.
    let seen = Rc::new(RefCell::new(Vec::new()));
    let mut sim = Sim::new(12);
    let log = seen.clone();
    sim.host(HOST, move |env| {
        let log = log.clone();
        async move {
            let meta = open(&env).await.map_err(io_error)?;
            meta.txn(put(b"k", b"old")).await.map_err(io_error)?;
            let writer = meta.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                let _ = writer.txn(put(b"k", b"new")).await;
            });
            loop {
                let read = meta.get(b"k").await.map_err(io_error)?;
                log.borrow_mut().push(read.value.map(|entry| entry.value));
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    })
    .unwrap();
    sim.run_for(Duration::from_millis(10)).unwrap();
    let slow_syncs = DiskFaults {
        min_sync_latency: Duration::from_millis(50),
        max_sync_latency: Duration::from_millis(50),
        ..DiskFaults::default()
    };
    sim.set_disk_faults(HOST, slow_syncs).unwrap();
    sim.run_for(Duration::from_millis(40)).unwrap();
    sim.crash(HOST).unwrap();
    let seen = seen.borrow();
    assert!(seen.len() >= 10, "{seen:?}");
    assert!(
        seen.iter()
            .all(|value| value.as_deref() == Some(&b"old"[..])),
        "{seen:?}"
    );
}

#[test]
fn a_disk_error_poisons_the_store_until_it_is_opened_again() {
    let results = Rc::new(RefCell::new(Vec::new()));
    let mut sim = Sim::new(7);
    let log = results.clone();
    sim.host(HOST, move |env| {
        let log = log.clone();
        async move {
            let meta = open(&env).await.map_err(io_error)?;
            for i in 0_u64.. {
                let result = meta.txn(put(&i.to_be_bytes(), b"")).await;
                let failed = result.is_err();
                log.borrow_mut().push(format!("txn {i}: {result:?}"));
                if failed {
                    break;
                }
            }
            let get = meta.get(b"k").await;
            let scan = meta.scan(KeyRange::all(), 9).await;
            let txn = meta.txn(put(b"k", b"")).await;
            log.borrow_mut()
                .push(format!("then: {get:?} {scan:?} {txn:?}"));
            std::future::pending().await
        }
    })
    .unwrap();
    sim.run_for(Duration::from_millis(20)).unwrap();
    let failing = DiskFaults {
        write_error: 1.0,
        ..DiskFaults::default()
    };
    sim.set_disk_faults(HOST, failing).unwrap();
    sim.run_for(Duration::from_millis(20)).unwrap();
    let results = results.borrow();
    let (last, first_error) = (results.len() - 1, results.len() - 2);
    assert!(
        results[first_error].contains("Err(Io("),
        "{}",
        results[first_error]
    );
    assert_eq!(
        results[last],
        "then: Err(Poisoned) Err(Poisoned) Err(Poisoned)"
    );
}

#[test]
fn a_store_stopped_by_a_disk_error_or_a_full_disk_opens_again_whole() {
    for (seed, faults) in [
        (
            8,
            DiskFaults {
                write_error: 0.2,
                ..DiskFaults::default()
            },
        ),
        (
            9,
            DiskFaults {
                sync_error: 0.3,
                ..DiskFaults::default()
            },
        ),
        (
            10,
            DiskFaults {
                // The room left: added to what the store holds when the disk fills.
                capacity: Some(64 << 10),
                ..DiskFaults::default()
            },
        ),
    ] {
        let mut sim = Sim::new(seed);
        let boots = Boots::default();
        let answered = Rc::new(RefCell::new(Vec::new()));
        counting_host(&mut sim, &boots, &answered);
        sim.run_for(Duration::from_millis(30)).unwrap();
        let mut faults = faults;
        if let Some(room) = faults.capacity {
            let held = sim.read_file(HOST, &file()).unwrap().map_or(0, |f| f.len());
            faults.capacity = Some(u64::try_from(held).unwrap() + room);
        }
        sim.set_disk_faults(HOST, faults.clone()).unwrap();
        sim.run_for(Duration::from_millis(300)).unwrap();
        assert!(
            !sim.is_running(HOST).unwrap(),
            "{faults:?} never stopped the store"
        );
        sim.set_disk_faults(HOST, DiskFaults::default()).unwrap();
        let before = answered.borrow().clone();
        let found = reboot(&mut sim, &boots);
        check_boot(&found, &before, &format!("{faults:?}"));
    }
}

/// Where the store is made in the tests of a power cut while it is made: several directories
/// deep, none of them there before.
fn deep_dir() -> PathBuf {
    PathBuf::from("/srv/urd/meta")
}

/// What a boot of a host that makes a store in [`deep_dir`] saw.
#[derive(Clone, Debug, Default)]
struct Making {
    /// Whether the store's file was there before the opening.
    there: bool,
    /// What the opening found, once it returned: the numbers in the store.
    found: Option<Result<Vec<u64>, String>>,
    /// Whether the commit of the number 0, after the first opening, was answered.
    answered: bool,
}

/// What each boot saw, when a host opens a store in [`deep_dir`] and commits the number 0 at
/// its first boot, and the power is cut after `steps` steps, under `dir_sync` and `mode`.
fn cut_while_making(dir_sync: DirSync, mode: CrashMode, seed: u64, steps: u64) -> Vec<Making> {
    let mut sim = SimBuilder::new(seed).dir_sync(dir_sync).build();
    let boots: Rc<RefCell<Vec<Making>>> = Rc::default();
    let record = boots.clone();
    sim.host(HOST, move |env: SimEnv| {
        let record = record.clone();
        async move {
            let first = record.borrow().is_empty();
            let there = env.fs().metadata(&deep_dir().join(LOCAL_FILE)).is_ok();
            record.borrow_mut().push(Making {
                there,
                ..Making::default()
            });
            let set = |found| record.borrow_mut().last_mut().unwrap().found = Some(found);
            let meta =
                match LocalMeta::open(env.clone(), &deep_dir(), LocalOptions::default()).await {
                    Ok(meta) => meta,
                    Err(error) => {
                        set(Err(error.to_string()));
                        return std::future::pending().await;
                    }
                };
            set(numbers(&meta).await.map_err(text));
            if first {
                let answer = meta.txn(put(&0_u64.to_be_bytes(), b"v")).await;
                if matches!(answer, Ok(Outcome::Committed { .. })) {
                    record.borrow_mut().last_mut().unwrap().answered = true;
                }
            }
            std::future::pending().await
        }
    })
    .unwrap();
    // Every operation lasts a step (1 ms) or more, so a step ends between any two operations
    // of a blocking work: a cut after each step cuts every work between each pair of its
    // operations.
    let faults = DiskFaults {
        crash_mode: mode,
        min_latency: Duration::from_millis(1),
        max_latency: Duration::from_millis(1),
        min_sync_latency: Duration::from_millis(1),
        max_sync_latency: Duration::from_millis(2),
        ..DiskFaults::default()
    };
    sim.set_disk_faults(HOST, faults).unwrap();
    for _ in 0..steps {
        sim.step().unwrap();
    }
    sim.crash(HOST).unwrap();
    sim.restart(HOST).unwrap();
    let deadline = sim.elapsed() + Duration::from_secs(5);
    while boots.borrow().len() < 2 || boots.borrow()[1].found.is_none() {
        assert!(sim.elapsed() < deadline, "the store never opened again");
        sim.step().unwrap();
    }
    boots.take()
}

#[test]
fn creating_a_store_survives_a_power_cut_at_any_moment() {
    // Each directory made for the store is an entry of its parent, which a disk whose
    // directories sync on their own keeps only once the parent is synced. A cut at every
    // step of the first boot, until one comes after its commit was answered: a store whose
    // opening returned is there after the cut, with what it answered.
    let (mut opening, mut opened, mut committed) = (0, 0, 0);
    for dir_sync in [DirSync::Journal, DirSync::Own] {
        for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
            for seed in 0..2 {
                for steps in 1.. {
                    let boots = cut_while_making(dir_sync, mode, seed, steps);
                    let context =
                        format!("{dir_sync:?}, {mode:?}, seed {seed}, cut after {steps} steps");
                    let (first, second) = (&boots[0], &boots[1]);
                    let found = match &second.found {
                        Some(Ok(found)) => found,
                        other => panic!("{context}: the store didn't open again: {other:?}"),
                    };
                    assert!(
                        found.is_empty() || found == &[0],
                        "{context}: found {found:?}"
                    );
                    if first.found.is_some() {
                        assert!(second.there, "{context}: the store made is gone: {boots:?}");
                    }
                    if first.answered {
                        assert_eq!(found, &[0], "{context}: the answered commit is lost");
                        committed += 1;
                        break;
                    }
                    if first.found.is_some() {
                        opened += 1;
                    } else {
                        opening += 1;
                    }
                    assert!(steps < 1000, "{context}: the first commit never came");
                }
            }
        }
    }
    println!(
        "cuts while the store opened: {opening}, after it opened: {opened}, after its first \
         commit: {committed}"
    );
    assert!(opening > 0 && opened > 0 && committed > 0);
}

/// The directories synced between the events `from` and `to`.
fn dir_syncs(trace: &Trace, from: usize, to: usize) -> Vec<String> {
    trace.events()[from..to]
        .iter()
        .filter_map(|event| event.detail.strip_prefix("sync_dir "))
        .map(|synced| synced.split(" ->").next().unwrap().to_owned())
        .collect()
}

/// The directories synced while a store is made in `path`, in a simulation in which `premade`
/// existed, durably: before the rename that puts it in place, and after, to the end of its
/// opening.
fn syncs_of_a_new_store(
    premade: Option<&'static str>,
    path: &'static str,
) -> (Vec<String>, Vec<String>) {
    let mut sim = Sim::new(14);
    sim.client("test", move |env| async move {
        if let Some(premade) = premade {
            mark(&env, premade)?;
            env.fs().sync_dir(Path::new("/"))?;
        }
        mark(&env, "/opening")?;
        let meta = LocalMeta::open(env.clone(), Path::new(path), LocalOptions::default())
            .await
            .map_err(io_error)?;
        mark(&env, "/opened")?;
        meta.close().await.map_err(io_error)
    })
    .unwrap();
    sim.run().unwrap();
    let trace = sim.trace();
    let opening = find(&trace, 0, |e| e.starts_with("create_dir_all /opening "));
    let rename = find(&trace, opening, |e| e.starts_with("rename "));
    let opened = find(&trace, rename, |e| e.starts_with("create_dir_all /opened "));
    (
        dir_syncs(&trace, opening, rename),
        dir_syncs(&trace, rename, opened),
    )
}

#[test]
fn making_a_store_syncs_the_new_entries_before_the_rename_and_its_directory_after() {
    // A directory is an entry of its parent, durable once the parent is synced: the store's
    // own directory, whoever made it, and each directory made for it, not those that were
    // there. All before the store has its name: a store under its name has a durable entry.
    let cases: [(Option<&str>, &str, &[&str]); 4] = [
        (None, "/data", &["/"]),
        (None, "/a/b/c", &["/", "/a", "/a/b"]),
        (Some("/a"), "/a/b", &["/a"]),
        // The store's directory is there, empty.
        (Some("/a"), "/a", &["/"]),
    ];
    for (premade, path, parents) in cases {
        let (mut before, after) = syncs_of_a_new_store(premade, path);
        let context = format!(
            "a store made in {path}, over {premade:?}: synced {before:?} before the rename, \
             {after:?} after"
        );
        before.sort();
        assert_eq!(before, parents, "{context}");
        assert_eq!(after, [path], "{context}");
    }
}

#[test]
fn a_store_made_after_an_attempt_that_failed_syncs_its_entry_all_the_same() {
    // The first attempt makes the directory, then finds the disk full at the new file. The
    // next finds the directory there, made by another.
    let first = Rc::new(RefCell::new(None));
    let record = first.clone();
    let mut sim = Sim::new(16);
    sim.client(HOST, move |env| async move {
        let failed = open(&env).await.err().map(text);
        *record.borrow_mut() = Some(failed);
        // Time for the disk to be emptied.
        tokio::time::sleep(Duration::from_millis(10)).await;
        mark(&env, "/opening")?;
        let meta = open(&env).await.map_err(io_error)?;
        mark(&env, "/opened")?;
        meta.close().await.map_err(io_error)
    })
    .unwrap();
    let full = DiskFaults {
        capacity: Some(0),
        ..DiskFaults::default()
    };
    sim.set_disk_faults(HOST, full).unwrap();
    while first.borrow().is_none() {
        sim.step().unwrap();
    }
    sim.set_disk_faults(HOST, DiskFaults::default()).unwrap();
    sim.run().unwrap();

    let failed = first.borrow_mut().take().unwrap();
    assert!(failed.is_some(), "the first attempt made a store");
    let trace = sim.trace();
    let made = find(&trace, 0, |e| e.starts_with("create_dir_all /data -> ok"));
    let opening = find(&trace, made, |e| e.starts_with("create_dir_all /opening "));
    let rename = find(&trace, 0, |e| e.starts_with("rename "));
    assert!(opening < rename, "the first attempt renamed its store");
    let opened = find(&trace, rename, |e| e.starts_with("create_dir_all /opened "));
    let (before, after) = (
        dir_syncs(&trace, opening, rename),
        dir_syncs(&trace, rename, opened),
    );
    assert_eq!(
        (before, after),
        (vec!["/".to_owned()], vec!["/data".to_owned()]),
        "{failed:?}"
    );
}

#[test]
fn opening_a_store_that_exists_syncs_no_directory() {
    let mut sim = Sim::new(15);
    sim.client("test", |env| async move {
        open(&env)
            .await
            .map_err(io_error)?
            .close()
            .await
            .map_err(io_error)?;
        mark(&env, "/opening")?;
        let meta = open(&env).await.map_err(io_error)?;
        mark(&env, "/opened")?;
        meta.close().await.map_err(io_error)
    })
    .unwrap();
    sim.run().unwrap();
    let trace = sim.trace();
    let opening = find(&trace, 0, |e| e.starts_with("create_dir_all /opening "));
    let opened = find(&trace, opening, |e| {
        e.starts_with("create_dir_all /opened ")
    });
    assert_eq!(dir_syncs(&trace, opening, opened), Vec::<String>::new());
}

#[test]
fn a_store_made_in_new_directories_keeps_its_first_answer_after_a_power_cut() {
    for path in ["/data", "/a/b/c"] {
        for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
            for seed in 0..8 {
                // What each boot did: found the key, or committed it.
                let boots = Rc::new(RefCell::new(Vec::<Result<&str, String>>::new()));
                let record = boots.clone();
                let mut sim = Sim::new(seed);
                sim.host(HOST, move |env: SimEnv| {
                    let record = record.clone();
                    async move {
                        let did = async {
                            let options = LocalOptions::default();
                            let meta = LocalMeta::open(env, Path::new(path), options).await?;
                            if meta.get(b"k").await?.value.is_some() {
                                return Ok("found");
                            }
                            meta.txn(put(b"k", b"v")).await?;
                            Ok("committed")
                        };
                        let did = did.await.map_err(|error: MetaError| error.to_string());
                        record.borrow_mut().push(did);
                        std::future::pending().await
                    }
                })
                .unwrap();
                let faults = DiskFaults {
                    crash_mode: mode,
                    ..DiskFaults::default()
                };
                sim.set_disk_faults(HOST, faults).unwrap();
                let context = format!("{path}, {mode:?}, seed {seed}");
                for boot in 0..2 {
                    let deadline = sim.elapsed() + Duration::from_secs(5);
                    while boots.borrow().len() == boot {
                        assert!(sim.elapsed() < deadline, "{context}: boot {boot} hangs");
                        sim.step().unwrap();
                    }
                    if boot == 0 {
                        sim.crash(HOST).unwrap();
                        sim.restart(HOST).unwrap();
                    }
                }
                assert_eq!(*boots.borrow(), [Ok("committed"), Ok("found")], "{context}");
            }
        }
    }
}

async fn open_reading<E: Env>(env: &E) -> Result<Option<LocalMeta<E>>, MetaError> {
    LocalMeta::open_reading(env.clone(), &dir(), LocalOptions::default()).await
}

/// The events of `trace` between `from` and `to` that change the disk or wait on it.
fn writes(trace: &Trace, from: usize, to: usize) -> Vec<String> {
    trace.events()[from..to]
        .iter()
        .filter(|event| event.kind == EventKind::Disk)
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
            .any(|word| event.detail.starts_with(word))
        })
        .map(ToString::to_string)
        .collect()
}

#[test]
fn a_store_closed_cleanly_opens_for_reading_without_a_write_or_a_sync() {
    let mut sim = Sim::new(21);
    sim.client("test", |env| async move {
        let meta = open(&env).await.map_err(io_error)?;
        meta.txn(put(b"k", b"v")).await.map_err(io_error)?;
        let before = everything(&meta).await.map_err(io_error)?;
        meta.close().await.map_err(io_error)?;
        mark(&env, "/before")?;
        let reader = open_reading(&env)
            .await
            .map_err(io_error)?
            .ok_or_else(|| io_error("a store closed cleanly opens for reading"))?;
        let read = everything(&reader).await.map_err(io_error)?;
        if read != before {
            return Err(io_error(format!("before {before:?}, read {read:?}")));
        }
        match reader.txn(put(b"j", b"")).await {
            Err(MetaError::ReadOnly) => {}
            other => return Err(io_error(format!("a write answered {other:?}"))),
        }
        reader.close().await.map_err(io_error)?;
        mark(&env, "/after")?;
        // Reading left the store as it was: it opens for writing, and goes on.
        let meta = open(&env).await.map_err(io_error)?;
        let next = meta.txn(put(b"j", b"")).await.map_err(io_error)?;
        if next != (Outcome::Committed { revision: 2 }) {
            return Err(io_error(format!("the revision went on as {next:?}")));
        }
        meta.close().await.map_err(io_error)
    })
    .unwrap();
    sim.run().unwrap();
    let trace = sim.trace();
    let before = find(&trace, 0, |e| e.starts_with("create_dir_all /before "));
    let after = find(&trace, before, |e| e.starts_with("create_dir_all /after "));
    assert!(
        !file_events(&trace, before, after).is_empty(),
        "the store was not read"
    );
    assert_eq!(writes(&trace, before, after), Vec::<String>::new());
}

#[test]
fn a_store_left_by_a_crash_needs_the_open_that_repairs_it() {
    in_sim(22, |env| async move {
        let meta = open(&env).await.map_err(text)?;
        meta.txn(put(b"k", b"v")).await.map_err(text)?;
        // Dropped without a close, as a crash would leave it.
        drop(meta);
        if open_reading(&env).await.map_err(text)?.is_some() {
            return Err("a store left by a crash opened for reading".to_owned());
        }
        let meta = open(&env).await.map_err(text)?;
        let found = meta.get(b"k").await.map_err(text)?.value;
        if found.map(|entry| entry.value) != Some(b"v".to_vec()) {
            return Err("the repair lost the answered commit".to_owned());
        }
        meta.close().await.map_err(text)?;
        let reader = open_reading(&env)
            .await
            .map_err(text)?
            .ok_or("a store repaired and closed opens for reading")?;
        let found = reader.get(b"k").await.map_err(text)?.value;
        reader.close().await.map_err(text)?;
        if found.map(|entry| entry.value) != Some(b"v".to_vec()) {
            return Err("reading lost the answered commit".to_owned());
        }
        Ok(())
    })
    .unwrap();
}

/// A write refused by a store open for reading only says that it was not applied, and
/// leaves the store as it was: it reads on, and refuses the next write the same way.
#[test]
fn a_write_refused_for_reading_only_was_not_applied_and_the_store_reads_on() {
    in_sim(24, |env| async move {
        let meta = open(&env).await.map_err(text)?;
        meta.txn(put(b"k", b"v")).await.map_err(text)?;
        meta.close().await.map_err(text)?;
        let reader = open_reading(&env)
            .await
            .map_err(text)?
            .ok_or("a store closed cleanly opens for reading")?;
        for _ in 0..2 {
            match reader.txn(put(b"j", b"")).await {
                Err(error @ MetaError::ReadOnly) if error.not_applied() => {}
                other => return Err(format!("a write answered {other:?}")),
            }
            let found = reader.get(b"k").await.map_err(text)?.value;
            if found.map(|entry| entry.value) != Some(b"v".to_vec()) {
                return Err("the store stopped reading after a refused write".to_owned());
            }
        }
        reader.close().await.map_err(text)
    })
    .unwrap();
}

#[test]
fn a_store_that_is_missing_does_not_open_for_reading() {
    in_sim(23, |env| async move {
        if open_reading(&env).await.map_err(text)?.is_some() {
            return Err("a missing store opened for reading".to_owned());
        }
        // Nor is anything made for it.
        if env.fs().metadata(&dir()).is_ok() {
            return Err("reading made the store's directory".to_owned());
        }
        Ok(())
    })
    .unwrap();
}

/// The index of the first event at or after `from` that `is_it` picks.
fn find(trace: &Trace, from: usize, is_it: impl Fn(&str) -> bool) -> usize {
    trace.events()[from..]
        .iter()
        .position(|event| is_it(&event.detail))
        .map(|at| from + at)
        .unwrap()
}

#[test]
fn dropping_or_losing_a_store_touches_no_file() {
    // Boot 0 drops its store between two marks; boot 1 holds it when the process restarts;
    // boot 2 holds it when the power fails.
    let boots = Rc::new(RefCell::new(0_u64));
    let mut sim = Sim::new(11);
    let count = boots.clone();
    sim.host(HOST, move |env| {
        let count = count.clone();
        async move {
            let boot = *count.borrow();
            *count.borrow_mut() += 1;
            let meta = open(&env).await.map_err(io_error)?;
            meta.txn(put(&boot.to_be_bytes(), b""))
                .await
                .map_err(io_error)?;
            if boot == 0 {
                env.fs()
                    .create_dir_all(Path::new("/before"))
                    .map_err(io_error)?;
                drop(meta);
                tokio::time::sleep(Duration::from_millis(5)).await;
                env.fs()
                    .create_dir_all(Path::new("/after"))
                    .map_err(io_error)?;
                std::future::pending().await
            } else {
                let _held = meta;
                std::future::pending().await
            }
        }
    })
    .unwrap();
    sim.run_for(Duration::from_millis(30)).unwrap();
    let trace = sim.trace();
    let before = find(&trace, 0, |e| e.starts_with("create_dir_all /before "));
    let after = find(&trace, before, |e| e.starts_with("create_dir_all /after "));
    assert_eq!(
        file_events(&trace, before, after),
        Vec::<String>::new(),
        "drop"
    );

    sim.restart(HOST).unwrap();
    sim.run_for(Duration::from_millis(30)).unwrap();
    for (lose, booted) in [("restart", 2), ("crash", 3)] {
        // The boot to lose holds its store.
        assert_eq!(*boots.borrow(), booted);
        assert!(sim.is_running(HOST).unwrap());
        let from = sim.trace().len();
        if lose == "restart" {
            sim.restart(HOST).unwrap();
        } else {
            sim.crash(HOST).unwrap();
        }
        let trace = sim.trace();
        let end = find(&trace, from, |e| {
            e.starts_with("boot ") || e.starts_with("power loss")
        });
        assert_eq!(
            file_events(&trace, from, end),
            Vec::<String>::new(),
            "{lose}"
        );
        sim.run_for(Duration::from_millis(30)).unwrap();
    }
}

// ----- the real disk -----

#[test]
fn concurrent_increments_on_a_real_disk_lose_nothing() {
    const TASKS: u64 = 4;
    const EACH: u64 = 8;
    let env = RealEnv::new();
    let scratch = scratch_dir(&env);
    let dir = scratch.join("store");
    let counter = runtime().block_on(async {
        let meta = LocalMeta::open(env.clone(), &dir, LocalOptions::default())
            .await
            .unwrap();
        meta.txn(put(b"n", &0_u64.to_be_bytes())).await.unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..TASKS {
            let meta = meta.clone();
            tasks.spawn(async move {
                let mut done = 0;
                while done < EACH {
                    let seen = meta.get(b"n").await.unwrap().value.unwrap();
                    let n = u64::from_be_bytes(seen.value.try_into().unwrap());
                    let increment = Txn::new(
                        vec![Cond::VersionEq(b"n".to_vec(), seen.version)],
                        vec![Write::Put(b"n".to_vec(), (n + 1).to_be_bytes().to_vec())],
                    );
                    if let Outcome::Committed { .. } = meta.txn(increment).await.unwrap() {
                        done += 1;
                    }
                }
            });
        }
        while let Some(done) = tasks.join_next().await {
            done.unwrap();
        }
        meta.close().await.unwrap();
        let meta = LocalMeta::open(env.clone(), &dir, LocalOptions::default())
            .await
            .unwrap();
        let entry = meta.get(b"n").await.unwrap().value.unwrap();
        meta.close().await.unwrap();
        (
            u64::from_be_bytes(entry.value.try_into().unwrap()),
            entry.version,
        )
    });
    remove_tree(&env, &scratch);
    // Every increment is a commit, after the first put at revision 1.
    assert_eq!(counter, (TASKS * EACH, TASKS * EACH + 1));
}
