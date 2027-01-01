//! The same seed runs a group the same way: the same answers, and the same trace of every
//! event of the simulation (disk, timers, tasks), twice in one process.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::cell::RefCell;
use std::io;
use std::rc::Rc;
use std::time::Duration;

use urd_env::sim::SimBuilder;
use urd_meta::MetaBackend;
use urd_raft::{GroupOptions, RaftMeta};

use crate::crash::{dir, txn};
use crate::support::everything;

/// Runs a group in a simulation of `seed`: transactions in batches, reads, snapshots, a
/// reopening; returns what it answered and the digest of the trace.
fn run(seed: u64) -> (Vec<String>, [u8; 32]) {
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_secs(3600))
        .build();
    let answers: Rc<RefCell<Vec<String>>> = Rc::default();
    let record = answers.clone();
    sim.client("test", move |env| async move {
        let options = GroupOptions {
            snapshot_every: 5,
            keep_logs: 2,
            ..GroupOptions::new(1)
        };
        for round in 0..2_u64 {
            let group = RaftMeta::open(env.clone(), &dir(), options.clone())
                .await
                .map_err(io::Error::other)?;
            for batch in 0..10_u64 {
                let first = round * 100 + batch * 4 + 1;
                let pending: Vec<_> = (first..first + 4).map(|n| group.txn(txn(n))).collect();
                for answer in pending {
                    let answer = format!("{:?}", answer.await);
                    record.borrow_mut().push(answer);
                }
                let read = group.get(b"counter").await;
                record.borrow_mut().push(format!("{read:?}"));
            }
            let all = everything(&group).await;
            record.borrow_mut().push(format!("{all:?}"));
            group.close().await.map_err(io::Error::other)?;
        }
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    let digest = sim.trace().digest();
    (answers.take(), digest)
}

#[test]
fn the_same_seed_runs_a_group_the_same_way_twice() {
    let first = run(17);
    let second = run(17);
    assert_eq!(first.0, second.0);
    assert_eq!(first.1, second.1, "the traces differ");
    assert_ne!(run(18).1, first.1, "another seed should run otherwise");
}

/// Runs a group in a simulation of `seed` with writers and readers at once, so that reads
/// wait for entries committed but not yet applied, many at a time: returns the order in
/// which the reads were answered, and the digest of the trace.
fn readers(seed: u64) -> (Vec<u64>, [u8; 32]) {
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_secs(3600))
        .build();
    let order: Rc<RefCell<Vec<u64>>> = Rc::default();
    let record = order.clone();
    sim.client("test", move |env| async move {
        let group = RaftMeta::open(env, &dir(), GroupOptions::new(1))
            .await
            .map_err(io::Error::other)?;
        let mut tasks = Vec::new();
        for writer in 0..4_u64 {
            let group = group.clone();
            tasks.push(tokio::task::spawn_local(async move {
                for n in 0..30_u64 {
                    group.txn(txn(writer * 100 + n)).await.unwrap();
                }
            }));
        }
        for reader in 0..16_u64 {
            let (group, record) = (group.clone(), record.clone());
            tasks.push(tokio::task::spawn_local(async move {
                for _ in 0..30 {
                    group.get(b"counter").await.unwrap();
                    record.borrow_mut().push(reader);
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        group.close().await.map_err(io::Error::other)?;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    let digest = sim.trace().digest();
    (order.take(), digest)
}

#[test]
fn reads_waiting_together_are_answered_in_the_same_order_twice() {
    let first = readers(5);
    for _ in 0..3 {
        let again = readers(5);
        assert_eq!(first.0, again.0, "the reads were answered in another order");
        assert_eq!(first.1, again.1, "the traces differ");
    }
}
