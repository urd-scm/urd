//! The contract on the stores of this crate: `MemObjects` keeps every promise.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use urd_store::MemObjects;
use urd_store::contract::{self, Promise};

#[tokio::test]
async fn the_store_in_memory_keeps_every_promise() {
    contract::check(async || MemObjects::new()).await.unwrap();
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
