//! Both stores agree: random sequences of transactions and reads give the same answers on the
//! store in memory and on the store on disk, in the simulation and on a real disk. Reopening
//! the disk store in the middle changes nothing.
//!
//! Transactions come in batches, submitted together before any is awaited, so that the disk
//! store groups them into one commit: it must still apply them in the order of submission.
//!
//! And applying is deterministic: the same sequence, applied twice on a disk whose timing
//! differs, gives the same answers and the same state.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod support;

use std::path::{Path, PathBuf};

use proptest::collection::vec;
use proptest::prelude::*;
use support::{Op, everything, in_sim, op, remove_tree, run_op, runtime, scratch_dir};
use urd_env::{Env, RealEnv};
use urd_meta::{LocalMeta, LocalOptions, MemMeta};

async fn open<E: Env>(env: &E, dir: &Path) -> Result<LocalMeta<E>, String> {
    LocalMeta::open(env.clone(), dir, LocalOptions::default())
        .await
        .map_err(|e| format!("open: {e}"))
}

/// Runs `ops` on both stores, the disk one in `dir`, and says where they first differ.
async fn agree<E: Env>(env: E, dir: PathBuf, ops: Vec<Op>) -> Result<(), String> {
    let memory = MemMeta::new();
    let mut disk = open(&env, &dir).await?;
    for (i, op) in ops.iter().enumerate() {
        if let Op::Reopen = op {
            disk.close().await.map_err(|e| format!("close: {e}"))?;
            disk = open(&env, &dir).await?;
            continue;
        }
        let expected = run_op(&memory, op).await?;
        let found = run_op(&disk, op).await?;
        if found != expected {
            return Err(format!(
                "operation {i}, {op:?}:\n memory: {expected:?}\n   disk: {found:?}"
            ));
        }
    }
    let expected = everything(&memory).await.map_err(|e| e.to_string())?;
    let found = everything(&disk).await.map_err(|e| e.to_string())?;
    if found != expected {
        return Err(format!(
            "at the end:\n memory: {expected:?}\n   disk: {found:?}"
        ));
    }
    disk.close().await.map_err(|e| format!("close: {e}"))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn the_disk_store_agrees_with_the_memory_store_in_the_simulation(
        seed in any::<u64>(),
        ops in vec(op(), 1..30),
    ) {
        let result = in_sim(seed, move |env| agree(env, PathBuf::from("/data"), ops));
        prop_assert_eq!(result, Ok(()));
    }
}

/// Runs `ops` on a new disk store in `dir`, and returns every answer, then everything the
/// store holds.
async fn answers<E: Env>(env: E, dir: PathBuf, ops: Vec<Op>) -> Result<Vec<String>, String> {
    let mut disk = open(&env, &dir).await?;
    let mut answers = Vec::new();
    for op in &ops {
        if let Op::Reopen = op {
            disk.close().await.map_err(|e| format!("close: {e}"))?;
            disk = open(&env, &dir).await?;
        }
        answers.extend(run_op(&disk, op).await?);
    }
    let all = everything(&disk).await.map_err(|e| e.to_string())?;
    answers.push(format!("{all:?}"));
    disk.close().await.map_err(|e| format!("close: {e}"))?;
    Ok(answers)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn applying_the_same_sequence_twice_gives_the_same_answers_and_state(
        seeds in (any::<u64>(), any::<u64>()),
        ops in vec(op(), 1..30),
    ) {
        // Two simulations of different seeds: the disk's timing differs, not the outcome.
        let again = ops.clone();
        let first = in_sim(seeds.0, move |env| answers(env, PathBuf::from("/data"), ops));
        let second = in_sim(seeds.1, move |env| answers(env, PathBuf::from("/data"), again));
        prop_assert!(first.is_ok(), "{first:?}");
        prop_assert_eq!(first, second);
    }
}

proptest! {
    // Each case syncs a real disk tens of times, which is slow on some systems.
    #![proptest_config(ProptestConfig::with_cases(6))]

    #[test]
    fn the_disk_store_agrees_with_the_memory_store_on_a_real_disk(ops in vec(op(), 1..20)) {
        let env = RealEnv::new();
        let scratch = scratch_dir(&env);
        let result = runtime().block_on(agree(env.clone(), scratch.join("store"), ops));
        remove_tree(&env, &scratch);
        prop_assert_eq!(result, Ok(()));
    }
}
