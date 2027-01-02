//! The costs of anti-entropy, in one process, on the real disk: the upkeep of the digests
//! on a batch of 1,000 puts, a round between two nodes in sync over 1,000,000 objects, one
//! with 1,000 of them missing on one side, the memory and disk of the trees, and a node's
//! reads while a round pulls at its full budget. A measurement, run by hand in release:
//!
//! ```text
//! cargo test --release -p urd-replica --test it -- --ignored --nocapture entropy_speed::
//! ```
//!
//! Each figure is the median of 20 runs. The nodes' folders are made under
//! `URD_REPLICA_DIR` if it is set, else under the build's folder for tests
//! (`CARGO_TARGET_TMPDIR`), and removed after the run. `URD_ENTROPY_OBJECTS` sets the
//! objects the two nodes share, 1,000,000 by default.

#![allow(
    clippy::disallowed_methods,
    reason = "a measurement on the real disk, in a folder the environment may name"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;
use urd_env::RealEnv;
use urd_local::Options;
use urd_replica::{
    BoardTransport, Config, Entropy, FixedMap, Map, Member, NodeId, ReplicatedObjects, StoreNode,
    StoreService, Switchboard,
};
use urd_store::{Namespace, ObjectBackend};

use crate::support::{Object, entropy, repo};

type Store = ReplicatedObjects<BoardTransport, FixedMap>;

fn node(n: u64) -> NodeId {
    NodeId::new(n).unwrap()
}

/// The folder of the run.
fn dir() -> PathBuf {
    std::env::var_os("URD_REPLICA_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("entropy-speed"),
        PathBuf::from,
    )
}

/// `a` for each of `b`.
#[allow(clippy::cast_precision_loss, reason = "a ratio to print")]
fn per(a: u64, b: u64) -> f64 {
    a as f64 / b.max(1) as f64
}

/// The median of `values`.
fn median<T: Ord + Copy>(values: &mut [T]) -> T {
    values.sort_unstable();
    values[values.len() / 2]
}

/// The settings of the nodes: no rounds nor scrubber but those the run asks for.
fn config() -> Entropy {
    Entropy {
        scrub: false,
        timeout: Duration::from_secs(60),
        ..entropy()
    }
}

/// `count` store nodes under `root`, each in a domain of its own, running anti-entropy if
/// `with`, and the store over them.
async fn cluster(
    root: &Path,
    count: u64,
    with: bool,
) -> (Switchboard, Vec<StoreNode<RealEnv>>, Store) {
    let board = Switchboard::new();
    let members = (1..=count)
        .map(|n| Member::store(node(n), 1, format!("d{n}")))
        .collect();
    let map = FixedMap::new(Map::new(1, members).unwrap());
    let mut nodes = Vec::new();
    for n in 1..=count {
        let at = root.join(format!("n{n}"));
        let store = StoreNode::open(RealEnv::new(), node(n), &at, Options::default())
            .await
            .unwrap();
        let store = if with {
            store.with_entropy(map.clone(), board.transport(node(n)), config())
        } else {
            store
        };
        tokio::spawn(urd_replica::serve(
            board.attach(node(n)),
            StoreService::new(store.clone()),
        ));
        nodes.push(store);
    }
    let store = ReplicatedObjects::new(repo(), board.transport(node(100)), map, Config::default());
    (board, nodes, store)
}

/// The time of a batch of 1,000 puts of 4 KiB at once into `store`.
async fn batch(store: &Store, first: u64) -> Duration {
    let objects: Vec<Object> = (first..first + 1000)
        .map(|n| Object::numbered(n, 4096))
        .collect();
    let start = Instant::now();
    let all = objects
        .iter()
        .map(|o| store.put(o.ty, o.id, o.bytes.clone()));
    for put in futures_util::future::join_all(all).await {
        put.unwrap();
    }
    start.elapsed()
}

/// The upkeep of the digests: batches of 1,000 puts into three nodes with and without
/// anti-entropy, in turn, and the time a refresh of the trees then takes.
async fn upkeep(root: &Path) {
    let (_, _, without) = cluster(&root.join("without"), 3, false).await;
    let (_, nodes, with) = cluster(&root.join("with"), 3, true).await;
    batch(&without, 10_000_000).await;
    batch(&with, 10_000_000).await;
    nodes[0].round(node(2)).await.unwrap();
    let (mut plain, mut kept, mut refresh) = (Vec::new(), Vec::new(), Vec::new());
    for run in 0..20u64 {
        plain.push(batch(&without, run * 1000).await);
        kept.push(batch(&with, run * 1000).await);
        let start = Instant::now();
        nodes[0].round(node(2)).await.unwrap();
        refresh.push(start.elapsed());
    }
    let (plain, kept) = (median(&mut plain), median(&mut kept));
    println!(
        "1,000 puts of 4 KiB over 3 nodes: {plain:?} without digests, {kept:?} with ({:+.1}%); a round after them, the refreshes of both nodes in it: {:?}",
        (kept.as_secs_f64() / plain.as_secs_f64() - 1.0) * 100.0,
        median(&mut refresh)
    );
}

/// Puts objects `from..to`, of 32 bytes, directly on each of `nodes`, 1,000 at a time.
async fn fill(nodes: &[&StoreNode<RealEnv>], from: u64, to: u64) {
    let ns = Namespace::PUBLIC.clone();
    let mut at = from;
    while at < to {
        let end = (at + 1000).min(to);
        let frames: Vec<Arc<[u8]>> = (at..end).map(|n| Object::numbered(n, 32).frame()).collect();
        for on in nodes {
            let answers = on.put(&repo(), &ns, &frames, None).await.unwrap();
            assert!(answers.iter().all(Result::is_ok));
        }
        at = end;
    }
}

/// Waits until the stores of `nodes` have indexed every object they hold, so that their
/// work in the background does not count in what comes next.
async fn settle(nodes: &[&StoreNode<RealEnv>]) {
    for on in nodes {
        if let Some(local) = on.repository(&repo(), false).await.unwrap() {
            local.index_now(Namespace::PUBLIC).await.unwrap();
        }
    }
}

/// Rounds between two nodes that share `shared` objects: in sync, then with 1,000 missing
/// on one side; the trees' memory and disk.
async fn rounds(root: &Path, shared: u64) {
    let (_, nodes, _) = cluster(root, 2, true).await;
    let (one, two) = (&nodes[0], &nodes[1]);
    let start = Instant::now();
    fill(&[one, two], 0, shared).await;
    settle(&[one, two]).await;
    println!(
        "{shared} objects put on both nodes, and indexed, in {:?}",
        start.elapsed()
    );
    let start = Instant::now();
    let first = one.round(node(2)).await.unwrap();
    println!(
        "the first round, which builds the trees of both nodes by a scan: {:?}, {} bytes exchanged",
        start.elapsed(),
        first.exchanged
    );
    let start = Instant::now();
    let service = StoreService::new(one.clone());
    let audit = service.handle(urd_replica::Request::Audit).await;
    assert!(
        matches!(audit, urd_replica::Response::Audit(ref d) if d.is_empty()),
        "{audit:?}"
    );
    println!(
        "an audit of one node, with a build of its trees by a scan: {:?}",
        start.elapsed()
    );
    let (mut times, mut sent) = (Vec::new(), Vec::new());
    for _ in 0..20 {
        let start = Instant::now();
        let round = one.round(node(2)).await.unwrap();
        times.push(start.elapsed());
        sent.push(round.exchanged);
        assert_eq!(round.sets_differing, 0);
    }
    println!(
        "a round in sync over {shared} objects: {:?}, {} bytes exchanged",
        median(&mut times),
        median(&mut sent)
    );
    let (mut times, mut sent, mut leaves) = (Vec::new(), Vec::new(), Vec::new());
    for run in 0..20u64 {
        let first = 100_000_000 + run * 1000;
        fill(&[two], first, first + 1000).await;
        settle(&[one, two]).await;
        let start = Instant::now();
        let round = one.round(node(2)).await.unwrap();
        times.push(start.elapsed());
        assert_eq!(round.pulled.kept, 1000, "{round:?}");
        sent.push(round.exchanged);
        leaves.push(round.leaves_differing);
    }
    println!(
        "a round with 1,000 of {shared} missing on one side: {:?}, {} bytes exchanged beyond the objects, {} leaves differing",
        median(&mut times),
        median(&mut sent),
        median(&mut leaves)
    );
    let metrics = one.entropy_metrics().unwrap();
    println!(
        "trees in memory: {} bytes for {} leaves that hold something, {:.1} bytes each",
        metrics.tree_bytes,
        metrics.tree_leaves,
        per(metrics.tree_bytes, metrics.tree_leaves)
    );
    one.close().await;
    let local = one.repository(&repo(), false).await.unwrap().unwrap();
    let on_disk = disk_bytes(&local).await;
    println!(
        "trees on disk after a clean close: {on_disk} bytes, {:.1} bytes per leaf",
        per(on_disk, metrics.tree_leaves)
    );
}

/// The bytes of the trees a clean close wrote in `local`.
async fn disk_bytes(local: &urd_local::Local<RealEnv>) -> u64 {
    use urd_meta::{KeyRange, MetaBackend};
    let mut bytes = 0;
    let mut range = KeyRange::prefix(urd_replica::entropy::TREE_PREFIX);
    loop {
        let found = local.meta().scan(range.clone(), 256).await.unwrap().value;
        let Some((last, _)) = found.last() else {
            return bytes;
        };
        bytes += found.iter().map(|(_, e)| e.value.len() as u64).sum::<u64>();
        range = KeyRange::new(std::ops::Bound::Excluded(last.clone()), range.end);
    }
}

/// The 99th percentile of `count` reads of 4 KiB objects of `objects` on `on`, directly.
async fn reads(on: &StoreNode<RealEnv>, objects: &[Object], count: usize) -> Duration {
    let ns = Namespace::PUBLIC.clone();
    let mut times = Vec::with_capacity(count);
    for at in 0..count {
        let object = &objects[(at * 7919) % objects.len()];
        let start = Instant::now();
        let frames = on.get(&repo(), &ns, &[object.id]).await.unwrap();
        times.push(start.elapsed());
        assert!(matches!(frames[0], Ok(Some(_))));
    }
    times.sort_unstable();
    times[count * 99 / 100]
}

/// A node's reads alone, then while a round pulls 8,000 objects of 4 KiB at its full
/// budget: the 99th percentile of each.
async fn reads_under_pulls(root: &Path) {
    let (_, nodes, _) = cluster(root, 2, true).await;
    let (one, two) = (&nodes[0], &nodes[1]);
    let ns = Namespace::PUBLIC.clone();
    let held: Vec<Object> = (0..5000)
        .map(|n| Object::numbered(200_000_000 + n, 4096))
        .collect();
    for chunk in held.chunks(500) {
        let frames: Vec<Arc<[u8]>> = chunk.iter().map(Object::frame).collect();
        one.put(&repo(), &ns, &frames, None).await.unwrap();
        two.put(&repo(), &ns, &frames, None).await.unwrap();
    }
    one.round(node(2)).await.unwrap();
    settle(&[one, two]).await;
    let (mut quiet, mut busy) = (Vec::new(), Vec::new());
    for run in 0..20u64 {
        let missing: Vec<Object> = (0..8000)
            .map(|n| Object::numbered(300_000_000 + run * 10_000 + n, 4096))
            .collect();
        for chunk in missing.chunks(500) {
            let frames: Vec<Arc<[u8]>> = chunk.iter().map(Object::frame).collect();
            two.put(&repo(), &ns, &frames, None).await.unwrap();
        }
        settle(&[one, two]).await;
        quiet.push(reads(one, &held, 2000).await);
        let puller = one.clone();
        let round = tokio::spawn(async move { puller.round(node(2)).await.unwrap() });
        tokio::time::sleep(Duration::from_millis(50)).await;
        busy.push(reads(one, &held, 2000).await);
        let round = round.await.unwrap();
        assert_eq!(round.pulled.kept, 8000);
        settle(&[one, two]).await;
    }
    let (quiet, busy) = (median(&mut quiet), median(&mut busy));
    println!(
        "p99 of a node's reads of 4 KiB: {quiet:?} alone, {busy:?} while a round pulls at its budget ({:+.1}%)",
        (busy.as_secs_f64() / quiet.as_secs_f64() - 1.0) * 100.0
    );
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn entropy_budgets() {
    let root = dir();
    if root.exists() {
        std::fs::remove_dir_all(&root).unwrap();
    }
    let shared = std::env::var("URD_ENTROPY_OBJECTS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(1_000_000);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        upkeep(&root.join("upkeep")).await;
        rounds(&root.join("rounds"), shared).await;
        reads_under_pulls(&root.join("reads")).await;
    });
    drop(runtime);
    std::fs::remove_dir_all(&root).unwrap();
}
