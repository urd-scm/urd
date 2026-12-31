//! A group of one agrees with the store in memory: random sequences of transactions and
//! reads give the same answers, the same revisions and the same state, in the simulation
//! and on a real disk; reopening the group in the middle changes nothing, and neither do
//! snapshots and purges of the log taken every few entries.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::path::{Path, PathBuf};

use proptest::collection::vec;
use proptest::prelude::*;
use urd_env::{Env, RealEnv};
use urd_meta::MemMeta;
use urd_raft::{GroupOptions, RaftMeta};

use crate::support::{Op, everything, in_sim, op, remove_tree, run_op, runtime, scratch_dir};

async fn open<E: Env>(env: &E, dir: &Path, options: &GroupOptions) -> Result<RaftMeta<E>, String> {
    RaftMeta::open(env.clone(), dir, options.clone())
        .await
        .map_err(|e| format!("open: {e}"))
}

/// Options that snapshot every three entries and keep one entry before a snapshot.
fn snapshotting() -> GroupOptions {
    GroupOptions {
        snapshot_every: 3,
        keep_logs: 1,
        ..GroupOptions::new(7)
    }
}

/// Runs `ops` on both stores, the group in `dir`, and says where they first differ.
async fn agree<E: Env>(
    env: E,
    dir: PathBuf,
    options: GroupOptions,
    ops: Vec<Op>,
) -> Result<(), String> {
    let memory = MemMeta::new();
    let mut group = open(&env, &dir, &options).await?;
    for (i, op) in ops.iter().enumerate() {
        if let Op::Reopen = op {
            group.close().await.map_err(|e| format!("close: {e}"))?;
            group = open(&env, &dir, &options).await?;
            continue;
        }
        let expected = run_op(&memory, op).await?;
        let found = run_op(&group, op).await?;
        if found != expected {
            return Err(format!(
                "operation {i}, {op:?}:\n memory: {expected:?}\n  group: {found:?}"
            ));
        }
    }
    let expected = everything(&memory).await.map_err(|e| e.to_string())?;
    let found = everything(&group).await.map_err(|e| e.to_string())?;
    if found != expected {
        return Err(format!(
            "at the end:\n memory: {expected:?}\n  group: {found:?}"
        ));
    }
    group.close().await.map_err(|e| format!("close: {e}"))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn a_group_agrees_with_the_memory_store_in_the_simulation(
        seed in any::<u64>(),
        ops in vec(op(), 1..30),
    ) {
        let options = GroupOptions::new(7);
        let result = in_sim(seed, move |env| agree(env, PathBuf::from("/data"), options, ops));
        prop_assert_eq!(result, Ok(()));
    }

    #[test]
    fn a_group_that_snapshots_often_agrees_with_the_memory_store(
        seed in any::<u64>(),
        ops in vec(op(), 1..30),
    ) {
        let options = snapshotting();
        let result = in_sim(seed, move |env| agree(env, PathBuf::from("/data"), options, ops));
        prop_assert_eq!(result, Ok(()));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn a_group_agrees_with_the_memory_store_on_a_real_disk(ops in vec(op(), 1..30)) {
        let env = RealEnv::new();
        let dir = scratch_dir(&env);
        let result = runtime().block_on(agree(env.clone(), dir.join("meta"), snapshotting(), ops));
        remove_tree(&env, &dir);
        prop_assert_eq!(result, Ok(()));
    }
}

/// After many transactions, snapshots bound the log: it holds no more than about the
/// entries between two snapshots and those kept before the last; and the group opens
/// again from its snapshot and the entries after it with the same state.
#[test]
fn snapshots_bound_the_log_and_the_group_opens_from_them() {
    let result = in_sim(11, |env| async move {
        let dir = PathBuf::from("/data");
        let options = GroupOptions {
            snapshot_every: 10,
            keep_logs: 5,
            ..GroupOptions::new(3)
        };
        let memory = MemMeta::new();
        let group = open(&env, &dir, &options).await?;
        for n in 0..200_u64 {
            let ops = Op::Batch(vec![urd_meta::Txn::new(
                Vec::new(),
                vec![urd_meta::Write::Put(
                    format!("k{}", n % 17).into_bytes(),
                    n.to_le_bytes().to_vec(),
                )],
            )]);
            assert_eq!(run_op(&group, &ops).await?, run_op(&memory, &ops).await?);
        }
        let (purged, last) = group.log_state().await.map_err(|e| e.to_string())?;
        let (purged, last) = (purged.unwrap_or(0), last.unwrap_or(0));
        assert!(purged > 150, "purged up to {purged}");
        assert!(last - purged <= 16, "the log holds {purged} to {last}");
        group.close().await.map_err(|e| e.to_string())?;
        let again = open(&env, &dir, &options).await?;
        assert!(!again.converted());
        assert_eq!(
            everything(&again).await.unwrap(),
            everything(&memory).await.unwrap()
        );
        again.close().await.map_err(|e| e.to_string())
    });
    assert_eq!(result, Ok(()));
}
