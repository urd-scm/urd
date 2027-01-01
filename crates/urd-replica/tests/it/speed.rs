//! The times of writes and reads through a store over three store nodes in one process, on
//! the real disk, each write durable on two nodes before it answers: a put of 4 KiB, a
//! batch of 1,000 puts at once, a get of 4 KiB, and a get while one owner answers 50 ms
//! late, which the hedged read goes around. A measurement, run by hand in release:
//!
//! ```text
//! cargo test --release -p urd-replica --test it -- --ignored --nocapture speed::
//! ```
//!
//! The nodes' folders are made under `URD_REPLICA_DIR` if it is set, else under the build's
//! folder for tests (`CARGO_TARGET_TMPDIR`), and removed after the run.
//!
//! The three nodes share one disk here, so a batch writes three copies of each object to it:
//! the run also times the same batch into one local store, and into three at once, the
//! disk's part of it with no calls at all.

#![allow(
    clippy::disallowed_methods,
    reason = "a measurement on the real disk, in a folder the environment may name"
)]

use std::path::PathBuf;
use std::time::Duration;

use tokio::time::Instant;
use urd_env::RealEnv;
use urd_local::{Local, Options};
use urd_replica::{
    BoardTransport, Config, FixedMap, Key, Map, Member, NodeId, ReplicatedObjects, StoreNode,
    StoreService, Switchboard,
};
use urd_store::ObjectBackend;

use crate::support::{Object, repo};

type Store = ReplicatedObjects<BoardTransport, FixedMap>;

/// How many reads, once a node is slow, are counted apart: those before its late answers
/// are noted.
const LEARNING: usize = 60;

fn node(n: u64) -> NodeId {
    NodeId::new(n).unwrap()
}

/// The folder of the run.
fn dir() -> PathBuf {
    std::env::var_os("URD_REPLICA_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("replica-speed"),
        PathBuf::from,
    )
}

/// Three store nodes under `root`, in three domains, and the store over them.
async fn cluster(root: &std::path::Path) -> (Switchboard, Store) {
    let board = Switchboard::new();
    let mut members = Vec::new();
    for n in 1..=3 {
        let at = root.join(format!("n{n}"));
        let store = StoreNode::open(RealEnv::new(), node(n), &at, Options::default())
            .await
            .unwrap();
        tokio::spawn(urd_replica::serve(
            board.attach(node(n)),
            StoreService::new(store),
        ));
        members.push(Member::store(node(n), 1, format!("d{n}")));
    }
    let map = FixedMap::new(Map::new(1, members).unwrap());
    let store = ReplicatedObjects::new(repo(), board.transport(node(100)), map, Config::default());
    (board, store)
}

/// The `q`-th quantile of `times`, sorted.
fn quantile(times: &[Duration], q: f64) -> Duration {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "an index into a short list"
    )]
    let at = ((times.len() as f64 * q).ceil() as usize).clamp(1, times.len()) - 1;
    times[at]
}

/// Puts `objects` one after the other: the time of each, sorted.
async fn puts(store: &Store, objects: &[Object]) -> Vec<Duration> {
    let mut times = Vec::with_capacity(objects.len());
    for object in objects {
        let start = Instant::now();
        store
            .put(object.ty, object.id, object.bytes.clone())
            .await
            .unwrap();
        times.push(start.elapsed());
    }
    times.sort_unstable();
    times
}

/// Gets `objects` one after the other: the time of each, sorted.
async fn gets(store: &Store, objects: &[Object]) -> Vec<Duration> {
    let mut times = Vec::with_capacity(objects.len());
    for object in objects {
        let start = Instant::now();
        let got = store.get(object.id).await.unwrap().unwrap();
        assert_eq!(got.bytes.len(), object.bytes.len());
        times.push(start.elapsed());
    }
    times.sort_unstable();
    times
}

/// The times of a batch of 1,000 puts at once into `store`, three times.
async fn batches(store: &impl ObjectBackend) -> Vec<Duration> {
    let mut times = Vec::new();
    for round in 0..3u64 {
        let objects: Vec<Object> = (0..1000)
            .map(|n| Object::numbered(1_000_000 * (round + 2) + n, 4096))
            .collect();
        let start = Instant::now();
        let all = objects
            .iter()
            .map(|o| store.put(o.ty, o.id, o.bytes.clone()));
        for put in futures_util::future::join_all(all).await {
            put.unwrap();
        }
        times.push(start.elapsed());
    }
    times
}

/// The times of a batch of 1,000 puts at once into each of three local stores on the same
/// disk, all at once, three times: what the nodes' disk work costs, with no calls.
async fn three_locals(root: &std::path::Path) -> Vec<Duration> {
    let mut locals = Vec::new();
    for n in 1..=3 {
        let at = root.join(format!("local-{n}"));
        locals.push(
            Local::init(RealEnv::new(), &at, Options::default())
                .await
                .unwrap(),
        );
    }
    let mut times = Vec::new();
    for round in 0..3u64 {
        let objects: Vec<Object> = (0..1000)
            .map(|n| Object::numbered(1_000_000 * (round + 10) + n, 4096))
            .collect();
        let start = Instant::now();
        let all = locals.iter().flat_map(|local| {
            objects
                .iter()
                .map(|o| local.put(o.ty, o.id, o.bytes.clone()))
        });
        for put in futures_util::future::join_all(all).await {
            put.unwrap();
        }
        times.push(start.elapsed());
    }
    times
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn budgets() {
    let root = dir();
    if root.exists() {
        std::fs::remove_dir_all(&root).unwrap();
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (board, store) = cluster(&root).await;
        let warm: Vec<Object> = (0..100)
            .map(|n| Object::numbered(500_000 + n, 4096))
            .collect();
        puts(&store, &warm).await;
        let objects: Vec<Object> = (0..1000).map(|n| Object::numbered(n, 4096)).collect();
        let put = puts(&store, &objects).await;
        println!(
            "put 4 KiB: p50 {:?}, p99 {:?}",
            quantile(&put, 0.5),
            quantile(&put, 0.99)
        );
        let batch = batches(&store).await;
        println!("1,000 puts at once: {batch:?}");
        let local = Local::init(RealEnv::new(), &root.join("local"), Options::default())
            .await
            .unwrap();
        let alone = batches(&local).await;
        println!("1,000 puts at once into one local store: {alone:?}");
        let three = three_locals(&root).await;
        println!("1,000 puts at once into each of three local stores at once: {three:?}");
        let get = gets(&store, &objects).await;
        println!(
            "get 4 KiB: p50 {:?}, p99 {:?}",
            quantile(&get, 0.5),
            quantile(&get, 0.99)
        );
        // One node slow: the reads it is first for go to the next owner after the hedge.
        let slow = node(1);
        board.slow(slow, Duration::from_millis(50));
        let first: Vec<Object> = objects
            .iter()
            .filter(|o| store.placement().order(&repo(), Key::Object(o.id))[0] == slow)
            .cloned()
            .collect();
        // The first reads, until the owner's late answers are noted, wait for it; the next
        // ones go around it at once.
        let (learning, known) = first.split_at(LEARNING);
        let hedged = gets(&store, learning).await;
        println!(
            "get 4 KiB, first owner 50 ms late, its first {} reads: p50 {:?}, p99 {:?}",
            learning.len(),
            quantile(&hedged, 0.5),
            quantile(&hedged, 0.99)
        );
        let hedged = gets(&store, known).await;
        println!(
            "get 4 KiB, first owner 50 ms late, the next {} reads: p50 {:?}, p99 {:?}",
            known.len(),
            quantile(&hedged, 0.5),
            quantile(&hedged, 0.99)
        );
    });
    drop(runtime);
    std::fs::remove_dir_all(&root).unwrap();
}
