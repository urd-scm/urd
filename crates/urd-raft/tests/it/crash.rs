//! Power cuts at every point of a group's run: between an entry's append and its apply,
//! between the apply and the answer, during snapshots and purges of the log. After each,
//! every answered transaction is in the state exactly once, none is there in part, and the
//! state, its revision and its versions are those of the transactions applied in order.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use urd_env::sim::{CrashMode, DiskFaults, Sim, SimBuilder, SimEnv};
use urd_meta::{Entry, Key, MemMeta, MetaBackend, Read, Txn, Write};
use urd_raft::{GroupOptions, RaftMeta};

use crate::support::everything;

const HOST: &str = "server";
/// The transactions of a run.
const TXNS: u64 = 40;

pub(crate) fn dir() -> PathBuf {
    PathBuf::from("/data/meta")
}

/// Options that snapshot every four entries and keep two entries before a snapshot: the
/// cuts fall during snapshots and purges too.
fn options() -> GroupOptions {
    GroupOptions {
        snapshot_every: 4,
        keep_logs: 2,
        ..GroupOptions::new(5)
    }
}

/// The transaction `n`: it puts the key `n`, sets the counter to `n` and appends to a log,
/// with no condition, so that the state tells how many applied, and whether one applied
/// twice (a second append, a later revision) or in part.
pub(crate) fn txn(n: u64) -> Txn {
    Txn::new(
        Vec::new(),
        vec![
            Write::Put(n.to_be_bytes().to_vec(), vec![7; 300]),
            Write::Put(b"counter".to_vec(), n.to_le_bytes().to_vec()),
            Write::Append {
                prefix: b"log/".to_vec(),
                value: n.to_le_bytes().to_vec(),
            },
        ],
    )
}

/// The state after the transactions `1..=n`, applied to the store in memory.
pub(crate) async fn model(n: u64) -> Read<Vec<(Key, Entry)>> {
    let memory = MemMeta::new();
    for i in 1..=n {
        memory.txn(txn(i)).await.unwrap();
    }
    everything(&memory).await.unwrap()
}

/// The counter in `state`: the last transaction applied.
pub(crate) fn counter(state: &Read<Vec<(Key, Entry)>>) -> u64 {
    state
        .value
        .iter()
        .find(|(key, _)| key == b"counter")
        .map_or(0, |(_, entry)| {
            u64::from_le_bytes(entry.value.as_slice().try_into().unwrap())
        })
}

type Boots = Rc<RefCell<Vec<Result<Read<Vec<(Key, Entry)>>, String>>>>;

/// A server whose first boot runs `work` on its group; every boot records the state it
/// opens with.
struct Host {
    sim: Sim<'static>,
    boots: Boots,
    answered: Rc<Cell<u64>>,
}

impl Host {
    fn new<F, Fut>(seed: u64, work: F) -> Self
    where
        F: Fn(RaftMeta<SimEnv>, Rc<Cell<u64>>) -> Fut + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        let mut sim = SimBuilder::new(seed)
            .duration(Duration::from_secs(3600))
            .build();
        let boots = Boots::default();
        let answered = Rc::new(Cell::new(0));
        let work = Rc::new(work);
        let (booted, reached) = (boots.clone(), answered.clone());
        sim.host(HOST, move |env| {
            let (booted, reached, work) = (booted.clone(), reached.clone(), work.clone());
            async move {
                let first = booted.borrow().is_empty();
                let group = match RaftMeta::open(env, &dir(), options()).await {
                    Ok(group) => group,
                    Err(error) => {
                        booted.borrow_mut().push(Err(error.to_string()));
                        return Err(io::Error::other(error));
                    }
                };
                let all = everything(&group).await.map_err(|e| e.to_string());
                booted.borrow_mut().push(all);
                if first {
                    work(group, reached).await;
                }
                std::future::pending().await
            }
        })
        .unwrap();
        Self {
            sim,
            boots,
            answered,
        }
    }

    fn until(&mut self, answered: u64) {
        let deadline = self.sim.elapsed() + Duration::from_secs(600);
        while self.answered.get() < answered {
            assert!(self.sim.elapsed() < deadline, "{answered} never answered");
            self.sim.step().unwrap();
        }
    }

    /// Cuts the power in `mode`, boots again, and returns what the group holds then.
    fn power_cut(&mut self, mode: CrashMode) -> Read<Vec<(Key, Entry)>> {
        let faults = DiskFaults {
            crash_mode: mode,
            ..DiskFaults::default()
        };
        self.sim.set_disk_faults(HOST, faults).unwrap();
        self.sim.crash(HOST).unwrap();
        let before = self.boots.borrow().len();
        self.sim.restart(HOST).unwrap();
        let deadline = self.sim.elapsed() + Duration::from_secs(600);
        while self.boots.borrow().len() == before {
            assert!(
                self.sim.elapsed() < deadline,
                "the group never opened again"
            );
            self.sim.step().unwrap();
        }
        self.boots.borrow().last().unwrap().clone().unwrap()
    }
}

/// The first boot submits the transactions three at a time, before awaiting any, and
/// counts those answered. The power goes `steps` steps after the first is answered; the
/// next boot finds the transactions `1..=n` for some `n`, whole. Returns `n` and how many
/// were answered before the cut.
fn cut_after(seed: u64, mode: CrashMode, steps: u64) -> (u64, u64) {
    let mut host = Host::new(seed, |group, answered| async move {
        let numbers: Vec<u64> = (1..=TXNS).collect();
        for chunk in numbers.chunks(3) {
            let pending: Vec<_> = chunk.iter().map(|n| group.txn(txn(*n))).collect();
            for (n, answer) in chunk.iter().zip(pending) {
                answer.await.unwrap();
                answered.set(*n);
            }
        }
    });
    host.until(1);
    for _ in 0..steps {
        host.sim.step().unwrap();
    }
    let answered = host.answered.get();
    let found = host.power_cut(mode);
    let n = counter(&found);
    let expected = block_on(model(n));
    assert_eq!(
        found, expected,
        "seed {seed}, {mode:?}, {steps} steps: {n} applied"
    );
    (n, answered)
}

#[test]
fn every_answered_transaction_survives_a_power_cut_once_and_whole() {
    for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
        let mut found = Vec::new();
        for steps in (0..900).step_by(9) {
            let (n, answered) = cut_after(3, mode, steps);
            assert!(
                n >= answered,
                "{mode:?}, {steps} steps: {answered} answered, {n} found"
            );
            assert!(n <= TXNS);
            found.push(n);
        }
        found.dedup();
        assert!(found.len() > 4, "{mode:?}: always {found:?}");
    }
}

/// Runs `future`, which waits on nothing, to its end.
pub(crate) fn block_on<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(future)
}
