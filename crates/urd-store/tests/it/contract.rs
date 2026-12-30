//! The contract on the stores of this crate: `MemObjects` keeps every promise, and agrees
//! with itself as the model over many seeds, reaching every kind of call and answer.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use urd_store::MemObjects;
use urd_store::contract::{self, Coverage, Outcome, Promise};

/// Seeds and steps of the runs against the model.
const SEEDS: u64 = 200;
const STEPS: usize = 300;

#[tokio::test]
async fn the_store_in_memory_keeps_every_promise() {
    contract::check(async || MemObjects::new()).await.unwrap();
}

#[tokio::test]
async fn the_store_in_memory_agrees_with_the_model_and_reaches_every_outcome() {
    let mut total = Coverage::default();
    for seed in 0..SEEDS {
        let coverage = contract::agrees_with_model(MemObjects::new(), seed, STEPS)
            .await
            .unwrap();
        // Each run reaches every kind of call and answer, not only all runs together.
        assert_eq!(coverage.missing(), [], "seed {seed}: {coverage:?}");
        total.add(&coverage);
    }
    // Each comes thousands of times in all (2,000 at the least when this was written).
    for outcome in Outcome::ALL {
        assert!(total.count(outcome) >= 1000, "{outcome:?}: {total:?}");
    }
}

#[tokio::test]
async fn one_seed_gives_one_run() {
    let first = contract::agrees_with_model(MemObjects::new(), 42, STEPS);
    let second = contract::agrees_with_model(MemObjects::new(), 42, STEPS);
    assert_eq!(first.await.unwrap(), second.await.unwrap());

    let mut runs = Vec::new();
    for seed in 0..5 {
        let coverage = contract::agrees_with_model(MemObjects::new(), seed, STEPS);
        runs.push(coverage.await.unwrap());
    }
    runs.dedup();
    assert_eq!(runs.len(), 5, "seeds drew the same calls");
}

#[tokio::test]
async fn no_steps_is_no_call() {
    let coverage = contract::agrees_with_model(MemObjects::new(), 1, 0).await;
    assert_eq!(coverage.unwrap().missing(), Outcome::ALL);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_contract_runs_in_a_spawned_task() {
    let check = tokio::spawn(async { contract::check(async || MemObjects::new()).await });
    check.await.unwrap().unwrap();
}

#[test]
fn promises_carry_their_numbers() {
    let numbers = [
        (Promise::Durable, 1),
        (Promise::Checked, 2),
        (Promise::PutOnce, 3),
        (Promise::Exact, 4),
        (Promise::Has, 5),
        (Promise::SetOnce, 6),
        (Promise::Record, 7),
        (Promise::Concurrent, 9),
    ];
    for (promise, number) in numbers {
        assert_eq!(promise.number(), number, "{promise:?}");
    }
}
