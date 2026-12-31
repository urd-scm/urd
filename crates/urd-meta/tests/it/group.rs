//! The store as the state of a replicated group: transactions applied from a log, each
//! batch with the group's own record of what it applied (the last entry, the membership),
//! written in the same commit as the batch's writes; a picture of the durable state with
//! that record, to stream; and an install that replaces the whole state in one durable
//! commit.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use support::{everything, in_sim};
use urd_env::Env;
use urd_env::sim::{CrashMode, DiskFaults, Sim, SimBuilder, SimEnv};
use urd_meta::{
    Cond, Entry, GroupState, InvalidTxn, Key, LocalMeta, LocalOptions, MemMeta, MetaBackend,
    MetaError, Outcome, Read, Txn, Write,
};

const HOST: &str = "store";

fn dir() -> PathBuf {
    PathBuf::from("/data")
}

fn options(defer: bool) -> LocalOptions {
    LocalOptions {
        defer,
        ..LocalOptions::default()
    }
}

async fn open<E: Env>(env: &E, defer: bool) -> Result<LocalMeta<E>, String> {
    LocalMeta::open(env.clone(), &dir(), options(defer))
        .await
        .map_err(|e| format!("open: {e}"))
}

fn put(key: &[u8], value: &[u8]) -> Txn {
    Txn::new(Vec::new(), vec![Write::Put(key.to_vec(), value.to_vec())])
}

/// The group's record after the entry `n`: its number, and a membership that changes now
/// and then, so that the two move apart.
fn state(n: u64) -> GroupState {
    GroupState {
        applied: Some(n.to_be_bytes().to_vec()),
        membership: Some(format!("members of {}", n / 3).into_bytes()),
    }
}

/// The entry `n` of the log: a transaction that claims the key `n` and moves a counter,
/// or, every fifth, an entry with no transaction.
fn logged(n: u64) -> Option<Txn> {
    (n % 5 != 4).then(|| {
        Txn::new(
            vec![Cond::Absent(n.to_be_bytes().to_vec())],
            vec![
                Write::Put(n.to_be_bytes().to_vec(), vec![7; 200]),
                Write::Put(b"counter".to_vec(), n.to_be_bytes().to_vec()),
            ],
        )
    })
}

/// The number the record `state` names.
fn applied(state: &GroupState) -> u64 {
    state
        .applied
        .as_deref()
        .map_or(0, |bytes| u64::from_be_bytes(bytes.try_into().unwrap()))
}

/// The state after the entries `1..=n`, applied to the store in memory.
async fn model(n: u64) -> Read<Vec<(Key, Entry)>> {
    let memory = MemMeta::new();
    for i in 1..=n {
        if let Some(txn) = logged(i) {
            memory.txn(txn).await.unwrap();
        }
    }
    everything(&memory).await.unwrap()
}

#[test]
fn logged_transactions_answer_as_plain_ones_and_record_the_group_state() {
    let result = in_sim(1, |env| async move {
        let meta = open(&env, false).await?;
        let memory = MemMeta::new();
        assert_eq!(meta.group_state().await.unwrap(), GroupState::default());
        let txns = vec![
            Some(put(b"a", b"1")),
            None,
            Some(Txn::new(
                vec![Cond::VersionEq(b"a".to_vec(), 1)],
                vec![Write::Put(b"a".to_vec(), b"2".to_vec())],
            )),
            Some(Txn::new(vec![Cond::Absent(b"a".to_vec())], Vec::new())),
        ];
        let answers = meta.apply_logged(txns.clone(), state(4)).await.unwrap();
        let mut expected = Vec::new();
        for txn in txns {
            expected.push(match txn {
                Some(txn) => Some(memory.txn(txn).await.unwrap()),
                None => None,
            });
        }
        let answers: Vec<_> = answers.into_iter().map(|a| a.map(Result::unwrap)).collect();
        assert_eq!(answers, expected);
        assert_eq!(meta.group_state().await.unwrap(), state(4));
        assert_eq!(
            everything(&meta).await.unwrap(),
            everything(&memory).await.unwrap()
        );
        meta.close().await.unwrap();
        let again = open(&env, false).await?;
        assert_eq!(again.group_state().await.unwrap(), state(4));
        assert_eq!(
            everything(&again).await.unwrap(),
            everything(&memory).await.unwrap()
        );
        again.close().await.map_err(|e| e.to_string())
    });
    assert_eq!(result, Ok(()));
}

#[test]
fn an_entry_without_a_transaction_moves_the_group_state_and_no_revision() {
    let result = in_sim(2, |env| async move {
        let meta = open(&env, false).await?;
        meta.apply_logged(vec![Some(put(b"a", b"1"))], state(1))
            .await
            .unwrap();
        let answers = meta.apply_logged(vec![None, None], state(3)).await.unwrap();
        assert!(answers.iter().all(Option::is_none), "{answers:?}");
        assert_eq!(everything(&meta).await.unwrap().revision, 1);
        assert_eq!(meta.group_state().await.unwrap(), state(3));
        meta.close().await.unwrap();
        let again = open(&env, false).await?;
        assert_eq!(again.group_state().await.unwrap(), state(3));
        again.close().await.map_err(|e| e.to_string())
    });
    assert_eq!(result, Ok(()));
}

#[test]
fn an_invalid_logged_transaction_is_answered_so_and_the_others_apply() {
    let result = in_sim(3, |env| async move {
        let meta = open(&env, false).await?;
        let twice = Txn::new(
            Vec::new(),
            vec![
                Write::Put(b"k".to_vec(), Vec::new()),
                Write::Delete(b"k".to_vec()),
            ],
        );
        let answers = meta
            .apply_logged(vec![Some(twice), Some(put(b"a", b"1"))], state(2))
            .await
            .unwrap();
        assert!(
            matches!(
                answers[0],
                Some(Err(MetaError::Invalid(InvalidTxn::KeyWrittenTwice { .. })))
            ),
            "{answers:?}"
        );
        assert!(
            matches!(answers[1], Some(Ok(Outcome::Committed { revision: 1 }))),
            "{answers:?}"
        );
        assert_eq!(meta.group_state().await.unwrap(), state(2));
        meta.close().await.map_err(|e| e.to_string())
    });
    assert_eq!(result, Ok(()));
}

/// What each boot found: the group's record and the state, or why it did not open.
type Boots = Rc<RefCell<Vec<Result<(GroupState, Read<Vec<(Key, Entry)>>), String>>>>;

/// A host whose first boot runs `work` on the store, noting each step it finishes; every
/// boot first records what the store holds.
struct Host {
    sim: Sim<'static>,
    boots: Boots,
    reached: Rc<Cell<u64>>,
}

impl Host {
    fn new<F, Fut>(seed: u64, defer: bool, work: F) -> Self
    where
        F: Fn(LocalMeta<SimEnv>, Rc<Cell<u64>>) -> Fut + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        let mut sim = SimBuilder::new(seed)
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
                let meta = match open(&env, defer).await {
                    Ok(meta) => meta,
                    Err(error) => {
                        booted.borrow_mut().push(Err(error.clone()));
                        return Err(io::Error::other(error));
                    }
                };
                let state = meta.group_state().await.map_err(|e| e.to_string());
                let all = everything(&meta).await.map_err(|e| e.to_string());
                booted
                    .borrow_mut()
                    .push(state.and_then(|state| Ok((state, all?))));
                if first {
                    work(meta, step).await;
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

    fn until(&mut self, step: u64) {
        let deadline = self.sim.elapsed() + Duration::from_secs(60);
        while self.reached.get() < step {
            assert!(self.sim.elapsed() < deadline, "step {step} never reached");
            self.sim.step().unwrap();
        }
    }

    /// Cuts the power in `mode`, boots again, and returns what the store holds then.
    fn power_cut(&mut self, mode: CrashMode) -> (GroupState, Read<Vec<(Key, Entry)>>) {
        let faults = DiskFaults {
            crash_mode: mode,
            ..DiskFaults::default()
        };
        self.sim.set_disk_faults(HOST, faults).unwrap();
        self.sim.crash(HOST).unwrap();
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

/// The first boot applies the entries 1 to 30 one batch at a time, each batch with its
/// record; in a store that defers, a barrier after the tenth and the twentieth. The power
/// goes `steps` steps after the boot; the next boot finds the record of some entry `n`, and
/// the state must be the entries 1 to `n`, whole. Returns `n`, the batches answered, and
/// those the last barrier that returned covered (all answered, in a store that does not
/// defer).
fn cut_after(seed: u64, defer: bool, mode: CrashMode, steps: u64) -> (u64, u64, u64) {
    let covered = Rc::new(Cell::new(0));
    let barriers = covered.clone();
    let mut host = Host::new(seed, defer, move |meta, step| {
        let barriers = barriers.clone();
        async move {
            for n in 1..=30_u64 {
                meta.apply_logged(vec![logged(n)], state(n)).await.unwrap();
                step.set(n);
                if !defer {
                    barriers.set(n);
                } else if n % 10 == 0 {
                    meta.barrier().await.unwrap();
                    barriers.set(n);
                }
            }
        }
    });
    host.until(1);
    for _ in 0..steps {
        host.sim.step().unwrap();
    }
    let (answered, covered) = (host.reached.get(), covered.get());
    let (found, all) = host.power_cut(mode);
    let n = applied(&found);
    let expected = futures_block_on(model(n));
    assert_eq!(
        all, expected,
        "seed {seed}, {mode:?}, {steps} steps: entry {n}"
    );
    assert_eq!(
        found,
        if n == 0 {
            GroupState::default()
        } else {
            state(n)
        }
    );
    (n, answered, covered)
}

/// Runs `future`, which waits on nothing, to its end.
fn futures_block_on<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(future)
}

#[test]
fn a_power_cut_keeps_the_writes_of_a_batch_and_its_record_together() {
    for (defer, mode) in [
        (false, CrashMode::AnySubset),
        (true, CrashMode::Prefix),
        (true, CrashMode::AnySubset),
    ] {
        let mut found = Vec::new();
        // Held back, a batch takes no time of the disk: the cuts come closer.
        let (every, last) = if defer { (1, 250) } else { (7, 600) };
        for steps in (0..last).step_by(every) {
            let (n, answered, covered) = cut_after(5, defer, mode, steps);
            assert!(n >= covered, "{mode:?}: {covered} covered, {n} found");
            assert!(
                n <= answered + 1,
                "{mode:?}: {answered} answered, {n} found"
            );
            found.push(n);
        }
        found.dedup();
        assert!(found.len() > 2, "defer {defer}, {mode:?}: always {found:?}");
    }
}

#[test]
fn a_picture_is_the_durable_state_and_its_record() {
    let mut host = Host::new(7, true, |meta, step| async move {
        for n in 1..=12_u64 {
            meta.apply_logged(vec![logged(n)], state(n)).await.unwrap();
        }
        let picture = meta.picture().await.unwrap();
        assert_eq!(picture.state(), &state(12));
        let mut seen = Vec::new();
        picture
            .for_each(|key, entry| {
                seen.push((key.to_vec(), entry));
                Ok::<_, MetaError>(())
            })
            .unwrap();
        let scanned = everything(&meta).await.unwrap();
        assert_eq!(picture.revision(), scanned.revision);
        assert_eq!(seen, scanned.value);
        drop(picture);
        step.set(1);
        // Held back after the picture, and lost to the cut below.
        meta.apply_logged(vec![logged(13)], state(13))
            .await
            .unwrap();
        step.set(2);
    });
    host.until(2);
    let (found, all) = host.power_cut(CrashMode::AnySubset);
    assert_eq!(found, state(12));
    assert_eq!(all, futures_block_on(model(12)));
}

/// The entries an install brings: keys `i/0` to `i/{n-1}`, at versions up to 40.
fn installed(n: u64) -> Vec<(Key, Entry)> {
    (0..n)
        .map(|i| {
            let entry = Entry {
                value: vec![u8::try_from(i % 250).unwrap(); 100],
                version: 1 + i % 40,
            };
            (format!("i/{i:04}").into_bytes(), entry)
        })
        .collect()
}

#[test]
fn an_install_replaces_the_whole_state_in_one_durable_commit() {
    for defer in [false, true] {
        let result = in_sim(8, move |env| async move {
            let meta = open(&env, defer).await?;
            for n in 1..=6_u64 {
                meta.apply_logged(vec![logged(n)], state(n)).await.unwrap();
            }
            let entries = installed(300);
            let feed = entries.clone();
            meta.install(
                40,
                state(99),
                Box::new(move |sink| feed.into_iter().try_for_each(|(k, e)| sink(k, e))),
            )
            .await
            .unwrap();
            let all = everything(&meta).await.unwrap();
            assert_eq!(
                all,
                Read {
                    revision: 40,
                    value: entries.clone()
                }
            );
            assert_eq!(meta.group_state().await.unwrap(), state(99));
            // The revision goes on from the installed one.
            let next = meta.apply_logged(vec![Some(put(b"z", b""))], state(100));
            let next = next.await.unwrap();
            assert!(
                matches!(next[..], [Some(Ok(Outcome::Committed { revision: 41 }))]),
                "{next:?}"
            );
            // Durable at once: a store dropped without a close finds it.
            drop(meta);
            let again = open(&env, defer).await?;
            let found = everything(&again).await.unwrap();
            assert!(found.revision >= 40, "{}", found.revision);
            assert_eq!(found.value[..300], entries[..]);
            again.close().await.map_err(|e| e.to_string())
        });
        assert_eq!(result, Ok(()), "defer: {defer}");
    }
}

#[test]
fn an_install_of_entries_out_of_order_or_past_the_revision_changes_nothing() {
    let result = in_sim(9, |env| async move {
        let meta = open(&env, false).await?;
        meta.apply_logged(vec![logged(1)], state(1)).await.unwrap();
        let before = everything(&meta).await.unwrap();
        let mut unordered = installed(3);
        unordered.swap(0, 2);
        let mut late = installed(3);
        late[1].1.version = 41;
        for bad in [unordered, late] {
            let refused = meta
                .install(
                    40,
                    state(9),
                    Box::new(move |sink| bad.into_iter().try_for_each(|(k, e)| sink(k, e))),
                )
                .await;
            assert!(matches!(refused, Err(MetaError::Corrupt(_))), "{refused:?}");
            assert_eq!(everything(&meta).await.unwrap(), before);
            assert_eq!(meta.group_state().await.unwrap(), state(1));
        }
        meta.close().await.map_err(|e| e.to_string())
    });
    assert_eq!(result, Ok(()));
}
