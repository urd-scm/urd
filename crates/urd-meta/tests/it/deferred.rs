//! A store that defers durability to a barrier: its transactions are answered once applied,
//! seen by every read after them, and made durable together by a barrier or the close, in
//! one commit of two phases. And what `redb` does under it: a commit held back writes no
//! header and syncs nothing, a durable commit after several held back makes them all
//! durable at once, and the pages a commit held back frees are kept until a durable one.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use support::everything;
use urd_env::sim::{CrashMode, DirSync, DiskFaults, EventKind, Sim, SimBuilder, SimEnv, Trace};
use urd_env::{Env, Fs};
use urd_meta::{
    CommitterDoing, Cond, KeyRange, LOCAL_FILE, LocalMeta, LocalOptions, MetaBackend, MetaError,
    Outcome, Txn, Write,
};

const HOST: &str = "store";

fn dir() -> PathBuf {
    PathBuf::from("/data")
}

fn file() -> PathBuf {
    dir().join(LOCAL_FILE)
}

/// The options of a store that defers durability to a barrier.
fn deferred() -> LocalOptions {
    LocalOptions {
        defer: true,
        ..LocalOptions::default()
    }
}

async fn open<E: Env>(env: &E) -> Result<LocalMeta<E>, MetaError> {
    LocalMeta::open(env.clone(), &dir(), deferred()).await
}

fn put(key: &[u8], value: &[u8]) -> Txn {
    Txn::new(Vec::new(), vec![Write::Put(key.to_vec(), value.to_vec())])
}

/// The transaction that claims the key `n`, if it is free.
fn claim(n: u64) -> Txn {
    let key = n.to_be_bytes().to_vec();
    Txn::new(
        vec![Cond::Absent(key.clone())],
        vec![Write::Put(key, vec![7; 300])],
    )
}

fn io_error(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

/// Makes the directory `path`: an event to find in the trace.
fn mark<E: Env>(env: &E, path: &str) -> io::Result<()> {
    env.fs().create_dir_all(Path::new(path))
}

/// The position of the first event at or after `from` that `is_it`.
fn find(trace: &Trace, from: usize, is_it: impl Fn(&str) -> bool) -> usize {
    let Some(at) = trace.events()[from..]
        .iter()
        .position(|event| is_it(&event.detail))
    else {
        panic!("no such event after {from}");
    };
    from + at
}

/// The position of the mark `path`.
fn marked(trace: &Trace, path: &str) -> usize {
    let start = format!("create_dir_all {path} ");
    find(trace, 0, |event| event.starts_with(&start))
}

/// The disk events on the store's file between the events `from` and `to`.
fn file_events(trace: &Trace, from: usize, to: usize) -> Vec<String> {
    let path = file().display().to_string();
    trace.events()[from..to]
        .iter()
        .filter(|event| event.kind == EventKind::Disk && event.detail.contains(&path))
        .map(|event| event.detail.clone())
        .collect()
}

/// How many times the store's file was synced between the events `from` and `to`.
fn file_syncs(trace: &Trace, from: usize, to: usize) -> usize {
    let sync = format!("sync {} ->", file().display());
    file_events(trace, from, to)
        .iter()
        .filter(|event| event.starts_with(&sync))
        .count()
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

#[test]
fn transactions_held_back_sync_nothing_and_a_barrier_makes_them_durable_in_two_syncs() {
    let mut sim = Sim::new(3);
    sim.client("test", |env| async move {
        let meta = open(&env).await.map_err(io_error)?;
        mark(&env, "/held")?;
        for n in 0..10_u64 {
            let answer = meta.txn(claim(n)).await.map_err(io_error)?;
            if answer != (Outcome::Committed { revision: n + 1 }) {
                return Err(io_error(format!("transaction {n}: {answer:?}")));
            }
        }
        mark(&env, "/barrier")?;
        meta.barrier().await.map_err(io_error)?;
        mark(&env, "/again")?;
        // Nothing is held back any more: nothing to sync.
        meta.barrier().await.map_err(io_error)?;
        mark(&env, "/end")?;
        meta.close().await.map_err(io_error)
    })
    .unwrap();
    sim.run().unwrap();
    let trace = sim.trace();
    let (held, barrier, again, end) = (
        marked(&trace, "/held"),
        marked(&trace, "/barrier"),
        marked(&trace, "/again"),
        marked(&trace, "/end"),
    );
    assert_eq!(
        file_syncs(&trace, held, barrier),
        0,
        "{:#?}",
        file_events(&trace, held, barrier)
    );
    // A commit held back leaves the header alone: it is all at the start of the file.
    let header = format!("write {} @0 ", file().display());
    let headers = file_events(&trace, held, barrier)
        .into_iter()
        .filter(|event| event.starts_with(&header))
        .collect::<Vec<_>>();
    assert_eq!(headers, Vec::<String>::new());
    // Two phases: the pages and a header that names them, synced; then the header that
    // makes them the commit, synced.
    assert_eq!(file_syncs(&trace, barrier, again), 2);
    assert_eq!(file_syncs(&trace, again, end), 0);
}

#[test]
fn the_activity_counts_the_transactions_barriers_and_reads() {
    let mut sim = Sim::new(6);
    sim.client("test", |env| async move {
        let meta = open(&env).await.map_err(io_error)?;
        let start = meta.activity();
        assert_eq!(start.committer, CommitterDoing::Idle, "{start}");
        for n in 0..3_u64 {
            meta.txn(claim(n)).await.map_err(io_error)?;
        }
        meta.get(&0_u64.to_be_bytes()).await.map_err(io_error)?;
        meta.barrier().await.map_err(io_error)?;
        let done = meta.activity();
        assert_eq!((done.txns_submitted, done.txns_answered), (3, 3), "{done}");
        assert_eq!(
            (done.barriers_asked, done.barriers_answered),
            (1, 1),
            "{done}"
        );
        assert_eq!((done.reads_started, done.reads_answered), (1, 1), "{done}");
        assert!(done.groups >= 2, "{done}");
        assert!(done.settled >= 3, "{done}");
        assert_eq!(done.committer, CommitterDoing::Idle, "{done}");
        meta.close().await.map_err(io_error)?;
        let closed = meta.activity();
        assert_eq!(closed.committer, CommitterDoing::Stopped, "{closed}");
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn a_barrier_shares_its_commit_with_the_transactions_that_wait_with_it() {
    let mut sim = Sim::new(4);
    sim.client("test", |env| async move {
        let meta = open(&env).await.map_err(io_error)?;
        mark(&env, "/together")?;
        let pending: Vec<_> = (0..10_u64).map(|n| meta.txn(claim(n))).collect();
        let barrier = meta.barrier();
        for answer in pending {
            answer.await.map_err(io_error)?;
        }
        barrier.await.map_err(io_error)?;
        mark(&env, "/end")?;
        meta.close().await.map_err(io_error)
    })
    .unwrap();
    sim.run().unwrap();
    let trace = sim.trace();
    let (together, end) = (marked(&trace, "/together"), marked(&trace, "/end"));
    assert_eq!(file_syncs(&trace, together, end), 2);
}

#[test]
fn a_transaction_held_back_is_seen_by_the_reads_and_the_conditions_after_it() {
    let mut sim = Sim::new(5);
    sim.client("test", |env| async move {
        let meta = open(&env).await.map_err(io_error)?;
        let first = meta.txn(put(b"k", b"one")).await.map_err(io_error)?;
        let read = meta.get(b"k").await.map_err(io_error)?;
        let entry = read
            .value
            .clone()
            .ok_or_else(|| io_error("k is not seen"))?;
        if first != (Outcome::Committed { revision: 1 })
            || read.revision != 1
            || entry.value != b"one"
            || entry.version != 1
        {
            return Err(io_error(format!("{first:?}, then {read:?}")));
        }
        // Its version is a condition that holds, and absence one that fails.
        let taken = meta
            .txn(Txn::new(
                vec![Cond::Absent(b"k".to_vec())],
                vec![Write::Put(b"k".to_vec(), b"two".to_vec())],
            ))
            .await
            .map_err(io_error)?;
        let moved = meta
            .txn(Txn::new(
                vec![Cond::VersionEq(b"k".to_vec(), 1)],
                vec![Write::Put(b"k".to_vec(), b"two".to_vec())],
            ))
            .await
            .map_err(io_error)?;
        let scan = meta.scan(KeyRange::all(), 10).await.map_err(io_error)?;
        if taken != (Outcome::Conflict { failed: vec![0] })
            || moved != (Outcome::Committed { revision: 2 })
            || scan.revision != 2
            || scan.value.len() != 1
            || scan.value[0].1.value != b"two"
        {
            return Err(io_error(format!("{taken:?}, {moved:?}, {scan:?}")));
        }
        meta.close().await.map_err(io_error)
    })
    .unwrap();
    sim.run().unwrap();
}

/// What each boot found in the store: its keys as numbers, or why it did not open.
type Boots = Rc<RefCell<Vec<Result<Vec<u64>, String>>>>;

/// A host that opens the store at each boot, records what it holds, and runs the script
/// `work` with it, once the test says go.
struct Host {
    sim: Sim<'static>,
    boots: Boots,
    /// What the first boot's script reached: each step it finished.
    reached: Rc<Cell<u64>>,
}

impl Host {
    /// A host whose first boot runs `work` on the store it opened, noting each step it
    /// finishes in `reached`; the later boots only open the store and record it.
    fn new<F, Fut>(seed: u64, dir_sync: DirSync, work: F) -> Self
    where
        F: Fn(LocalMeta<SimEnv>, Rc<Cell<u64>>, SimEnv) -> Fut + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        let mut sim = SimBuilder::new(seed)
            .dir_sync(dir_sync)
            .duration(Duration::from_secs(600))
            .build();
        let boots = Boots::default();
        let reached = Rc::new(Cell::new(0));
        let work = Rc::new(work);
        let (booted, step) = (boots.clone(), reached.clone());
        sim.host(HOST, move |env| {
            let (booted, step, work) = (booted.clone(), step.clone(), work.clone());
            async move {
                let first = booted.borrow().is_empty();
                let meta = match open(&env).await {
                    Ok(meta) => meta,
                    Err(error) => {
                        booted.borrow_mut().push(Err(error.to_string()));
                        return Err(io_error(error));
                    }
                };
                let found = numbers(&meta).await.map_err(|e| e.to_string());
                booted.borrow_mut().push(found);
                if first {
                    work(meta, step, env).await;
                }
                std::future::pending().await
            }
        })
        .unwrap();
        Self {
            sim,
            boots,
            reached,
        }
    }

    /// Steps until the first boot's script has finished `step`.
    fn until(&mut self, step: u64) {
        let deadline = self.sim.elapsed() + Duration::from_secs(60);
        while self.reached.get() < step {
            assert!(self.sim.elapsed() < deadline, "step {step} never reached");
            self.sim.step().unwrap();
        }
    }

    /// Cuts the power in `mode`, boots again, and returns what the store holds then.
    fn power_cut(&mut self, mode: CrashMode) -> Vec<u64> {
        self.sim
            .set_disk_faults(
                HOST,
                DiskFaults {
                    crash_mode: mode,
                    ..DiskFaults::default()
                },
            )
            .unwrap();
        self.sim.crash(HOST).unwrap();
        self.boot_again()
    }

    /// Restarts the process, boots again, and returns what the store holds then.
    fn restart(&mut self) -> Vec<u64> {
        self.sim.restart(HOST).unwrap();
        self.boot_again()
    }

    fn boot_again(&mut self) -> Vec<u64> {
        let before = self.boots.borrow().len();
        self.sim.restart(HOST).unwrap();
        let deadline = self.sim.elapsed() + Duration::from_secs(60);
        while self.boots.borrow().len() == before {
            assert!(
                self.sim.elapsed() < deadline,
                "the store never opened again"
            );
            self.sim.step().unwrap();
        }
        self.boots.borrow().last().unwrap().clone().unwrap()
    }
}

/// Commits the claims of `numbers`, one after the other.
async fn claims(meta: &LocalMeta<SimEnv>, numbers: std::ops::Range<u64>) {
    for n in numbers {
        let answer = meta.txn(claim(n)).await.unwrap();
        assert!(matches!(answer, Outcome::Committed { .. }), "{answer:?}");
    }
}

#[test]
fn a_power_cut_loses_every_transaction_held_back_and_none_that_a_barrier_made_durable() {
    for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
        for seed in 0..4 {
            let mut host = Host::new(seed, DirSync::Journal, |meta, step, _env| async move {
                claims(&meta, 0..5).await;
                meta.barrier().await.unwrap();
                step.set(1);
                claims(&meta, 5..10).await;
                step.set(2);
            });
            host.until(2);
            let found = host.power_cut(mode);
            assert_eq!(found, (0..5).collect::<Vec<_>>(), "{mode:?}, seed {seed}");
        }
    }
}

#[test]
fn a_restart_finds_the_last_barrier_whatever_was_written_since() {
    // Held back, and many: the commits that `redb` holds back may write pages to the file,
    // which a restart keeps. Never a header: the store opens at the last barrier.
    let mut host = Host::new(2, DirSync::Journal, |meta, step, _env| async move {
        claims(&meta, 0..5).await;
        meta.barrier().await.unwrap();
        step.set(1);
        for n in 5..3000_u64 {
            meta.txn(put(&n.to_be_bytes(), &[9; 2000])).await.unwrap();
        }
        step.set(2);
    });
    host.until(2);
    assert_eq!(host.restart(), (0..5).collect::<Vec<_>>());
}

/// The first boot claims 0 to 4, makes them durable, claims 5 to 9, then makes a barrier
/// whose syncs are slow; the power goes after `steps` steps of it, and the boot after
/// returns what it found. `None` if the barrier returned before.
fn cut_during_a_barrier(
    seed: u64,
    dir_sync: DirSync,
    mode: CrashMode,
    steps: u64,
) -> Option<Vec<u64>> {
    let mut host = Host::new(seed, dir_sync, |meta, step, _env| async move {
        claims(&meta, 0..5).await;
        meta.barrier().await.unwrap();
        claims(&meta, 5..10).await;
        step.set(1);
        meta.barrier().await.unwrap();
        step.set(2);
    });
    host.until(1);
    let slow = DiskFaults {
        crash_mode: mode,
        min_latency: Duration::from_millis(1),
        max_latency: Duration::from_millis(3),
        min_sync_latency: Duration::from_millis(2),
        max_sync_latency: Duration::from_millis(6),
        ..DiskFaults::default()
    };
    host.sim.set_disk_faults(HOST, slow).unwrap();
    for _ in 0..steps {
        host.sim.step().unwrap();
        if host.reached.get() == 2 {
            return None;
        }
    }
    Some(host.power_cut(mode))
}

#[test]
fn a_power_cut_during_a_barrier_keeps_all_it_holds_back_or_none() {
    let (none, all) = ((0..5).collect::<Vec<u64>>(), (0..10).collect::<Vec<u64>>());
    for (dir_sync, mode, seed) in [
        (DirSync::Journal, CrashMode::Prefix, 1),
        (DirSync::Own, CrashMode::AnySubset, 2),
    ] {
        let (mut before, mut after) = (0, 0);
        for steps in 0.. {
            let Some(found) = cut_during_a_barrier(seed, dir_sync, mode, steps) else {
                break;
            };
            if found == none {
                before += 1;
            } else if found == all {
                after += 1;
            } else {
                panic!("{mode:?}, cut after {steps} steps: a part, {found:?}");
            }
        }
        assert!(
            before > 0 && after > 0,
            "{mode:?}: {before} none, {after} all"
        );
    }
}

#[test]
fn a_barrier_that_fails_poisons_the_store_and_the_next_open_finds_one_barrier_whole() {
    for seed in 0..4 {
        let failed: Rc<RefCell<Vec<String>>> = Rc::default();
        let log = failed.clone();
        let mut host = Host::new(seed, DirSync::Journal, move |meta, step, _env| {
            let log = log.clone();
            async move {
                claims(&meta, 0..5).await;
                meta.barrier().await.unwrap();
                claims(&meta, 5..10).await;
                step.set(1);
                // The test makes every sync fail now.
                while step.get() < 2 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let barrier = meta.barrier().await;
                let txn = meta.txn(claim(10)).await;
                let get = meta.get(b"k").await;
                let closed = meta.close().await;
                log.borrow_mut()
                    .push(format!("{barrier:?} {txn:?} {get:?} {closed:?}"));
                step.set(3);
            }
        });
        host.until(1);
        let failing = DiskFaults {
            sync_error: 1.0,
            ..DiskFaults::default()
        };
        host.sim.set_disk_faults(HOST, failing).unwrap();
        host.reached.set(2);
        host.until(3);
        let said = failed.borrow()[0].clone();
        assert!(
            said.starts_with("Err(Io(")
                && said.contains("Err(Poisoned) Err(Poisoned) Err(Poisoned)"),
            "seed {seed}: {said}"
        );
        host.sim
            .set_disk_faults(HOST, DiskFaults::default())
            .unwrap();
        let found = host.power_cut(CrashMode::Prefix);
        assert!(
            found == (0..5).collect::<Vec<_>>() || found == (0..10).collect::<Vec<_>>(),
            "seed {seed}: {found:?}"
        );
    }
}

#[test]
fn a_close_with_transactions_held_back_makes_them_durable_or_fails() {
    // A close that ends well: the power may go at once, nothing is lost.
    let mut host = Host::new(1, DirSync::Own, |meta, step, _env| async move {
        claims(&meta, 0..5).await;
        meta.close().await.unwrap();
        step.set(1);
    });
    host.until(1);
    assert_eq!(
        host.power_cut(CrashMode::AnySubset),
        (0..5).collect::<Vec<_>>()
    );

    // A close on a disk that fails says so; the store is then all or nothing.
    for seed in 0..4 {
        let closed: Rc<RefCell<Option<Result<(), MetaError>>>> = Rc::default();
        let answer = closed.clone();
        let mut host = Host::new(seed, DirSync::Journal, move |meta, step, _env| {
            let answer = answer.clone();
            async move {
                claims(&meta, 0..5).await;
                step.set(1);
                while step.get() < 2 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                *answer.borrow_mut() = Some(meta.close().await);
                step.set(3);
            }
        });
        host.until(1);
        let failing = DiskFaults {
            sync_error: 1.0,
            ..DiskFaults::default()
        };
        host.sim.set_disk_faults(HOST, failing).unwrap();
        host.reached.set(2);
        host.until(3);
        let answer = closed.borrow_mut().take().unwrap();
        assert!(
            answer.is_err(),
            "seed {seed}: the close answered {answer:?}"
        );
        host.sim
            .set_disk_faults(HOST, DiskFaults::default())
            .unwrap();
        let found = host.power_cut(CrashMode::Prefix);
        assert!(
            found.is_empty() || found == (0..5).collect::<Vec<_>>(),
            "seed {seed}: {found:?}"
        );
    }
}

#[test]
fn a_store_abandoned_drops_what_it_held_back_and_writes_no_more() {
    let said: Rc<RefCell<String>> = Rc::default();
    let log = said.clone();
    let mut host = Host::new(6, DirSync::Journal, move |meta, step, env| {
        let log = log.clone();
        async move {
            claims(&meta, 0..5).await;
            meta.barrier().await.unwrap();
            claims(&meta, 5..10).await;
            mark(&env, "/abandon").unwrap();
            meta.abandon();
            let txn = meta.txn(claim(10)).await;
            let barrier = meta.barrier().await;
            let closed = meta.close().await;
            mark(&env, "/end").unwrap();
            *log.borrow_mut() = format!("{txn:?} {barrier:?} {closed:?}");
            step.set(1);
        }
    });
    host.until(1);
    assert_eq!(*said.borrow(), "Err(Poisoned) Err(Poisoned) Err(Poisoned)");
    let trace = host.sim.trace();
    let (from, to) = (marked(&trace, "/abandon"), marked(&trace, "/end"));
    assert_eq!(file_events(&trace, from, to), Vec::<String>::new());
    assert_eq!(host.restart(), (0..5).collect::<Vec<_>>());
}

/// The lengths of the store's file over `keys` values of 2,000 bytes, in a store that
/// defers if `defer`: for each cycle, the length before its barrier and after it. The first
/// cycle puts the values; each later one replaces each value once, one transaction at a
/// time.
fn cycles(defer: bool, keys: u64, cycles: u64) -> Vec<(u64, u64)> {
    let found: Rc<RefCell<Vec<(u64, u64)>>> = Rc::default();
    let out = found.clone();
    let mut sim = SimBuilder::new(9)
        .duration(Duration::from_hours(10))
        .build();
    sim.client("test", move |env| async move {
        let options = LocalOptions {
            defer,
            ..LocalOptions::default()
        };
        let meta = LocalMeta::open(env.clone(), &dir(), options)
            .await
            .map_err(io_error)?;
        let len = |env: &SimEnv| env.fs().metadata(&file()).map(|found| found.len);
        for cycle in 0..cycles {
            for key in 0..keys {
                let value = (cycle * keys + key).to_be_bytes().repeat(250);
                meta.txn(put(&key.to_be_bytes(), &value))
                    .await
                    .map_err(io_error)?;
            }
            let before = len(&env)?;
            meta.barrier().await.map_err(io_error)?;
            out.borrow_mut().push((before, len(&env)?));
        }
        meta.close().await.map_err(io_error)
    })
    .unwrap();
    sim.run().unwrap();
    found.take()
}

#[test]
fn the_pages_of_the_durable_state_replaced_while_held_back_are_kept_until_a_barrier() {
    // Two hundred values, each replaced once per cycle. A durable commit frees the pages it
    // replaces and the next commit reuses them: the file does not grow. A commit held back
    // can't free the pages of the durable state it replaces, as a power cut goes back to
    // them: the file takes the values again before the barrier.
    let durable = cycles(false, 200, 8);
    let held = cycles(true, 200, 8);
    println!("200 values replaced each cycle: durable {durable:?}, held back {held:?}");
    let made = held[0].1;
    assert!(
        durable
            .iter()
            .all(|&(before, after)| before == made && after == made),
        "durable {durable:?}"
    );
    assert!(held[1].0 > made * 3 / 2, "held back {held:?}");
    // What a barrier frees is reused: after a step of growth, the file stays as it is,
    // however many cycles follow.
    let settled = held[2].1;
    assert!(
        held[2..]
            .iter()
            .all(|&(before, after)| before == settled && after == settled),
        "held back {held:?}"
    );
}

#[test]
fn the_pages_written_and_replaced_while_held_back_are_reused_at_once() {
    // One value replaced four hundred times, held back: only the first replacement frees a
    // page of the durable state; each later one frees a page that only commits held back
    // wrote, which `redb` reuses at once. Before its barrier, the file is as long as in a
    // store that does not defer.
    let replace = |defer| {
        let found: Rc<Cell<u64>> = Rc::default();
        let out = found.clone();
        let mut sim = Sim::new(9);
        sim.client("test", move |env| async move {
            let options = LocalOptions {
                defer,
                ..LocalOptions::default()
            };
            let meta = LocalMeta::open(env.clone(), &dir(), options)
                .await
                .map_err(io_error)?;
            for n in 0..400_u64 {
                meta.txn(put(b"k", &n.to_be_bytes().repeat(250)))
                    .await
                    .map_err(io_error)?;
            }
            out.set(env.fs().metadata(&file())?.len);
            meta.close().await.map_err(io_error)
        })
        .unwrap();
        sim.run().unwrap();
        found.get()
    };
    let (durable, held) = (replace(false), replace(true));
    assert_eq!(held, durable);
}

/// The growth of the file over 10,000 transactions held back, then a barrier: 10,000 values
/// of 2,000 bytes put, then replaced once each, four times, one transaction each, held back
/// or not. A measurement, run by hand: `cargo test --release -p urd-meta --test it --
/// --ignored --nocapture deferred::`.
#[test]
#[ignore = "a measurement, run by hand"]
fn the_growth_of_the_file_over_ten_thousand_transactions_held_back() {
    for defer in [false, true] {
        let lengths = cycles(defer, 10_000, 5);
        println!("defer {defer}: 10,000 values of 2,000 bytes, five rounds: {lengths:?}");
    }
}
