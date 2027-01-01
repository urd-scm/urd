//! A land out of a workspace's bubble cut by a power loss, as in `bubble_crash`, over a store
//! of objects kept on three store nodes, each object and record on all three and
//! acknowledged once on two: the nodes, and the repository's metadata, on the one host, so
//! that a cut loses what each node had not synced. After the cut, the checks run with one
//! node down, a different one as the point of the cut moves, as if it were lost with its
//! disk; it comes back before the workspaces are dropped, which needs every node.
//!
//! Whatever the moment, no ref names, and no record a reader finds names, an object the
//! store lacks: the promotion writes a land's objects on two nodes before any of its
//! records. A deliberate bug of the store, which answers a write before any copy is
//! durable, is caught so.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use crate::bubble_crash::{
    HOST, Scan, Shape, Shared, check_then_sweep, cut_everywhere_in, land_all, main_ref, prepare,
};

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use urd_engine::{Engine, RepoApi};
use urd_env::sim::{Sim, SimBuilder, SimEnv};
use urd_local::{Local, Options};
use urd_meta::{KeyRange, MetaBackend};
use urd_replica::{
    BoardTransport, Bug, Config, FixedMap, Map, Member, NodeId, ReplicatedObjects, RepoKey,
    StoreNode, StoreService, Switchboard,
};
use urd_store::ObjectBackend;

/// The store nodes.
const NODES: u64 = 3;

fn node(n: u64) -> NodeId {
    NodeId::new(n).unwrap()
}

fn repo() -> RepoKey {
    RepoKey::from_bytes([0x17; 16])
}

type Store = ReplicatedObjects<BoardTransport, FixedMap>;

/// The store nodes on the host's disk, each answering on a new switchboard, and the store
/// over them.
async fn cluster(env: &SimEnv) -> (Switchboard, Vec<StoreNode<SimEnv>>, Store) {
    let board = Switchboard::new();
    let (mut nodes, mut members) = (Vec::new(), Vec::new());
    for n in 1..=NODES {
        let root = PathBuf::from(format!("/nodes/n{n}"));
        let store = StoreNode::open(env.clone(), node(n), &root, Options::default())
            .await
            .unwrap();
        tokio::spawn(urd_replica::serve(
            board.attach(node(n)),
            StoreService::new(store.clone()),
        ));
        members.push(Member::store(node(n), 1, format!("d{n}")));
        nodes.push(store);
    }
    let map = FixedMap::new(Map::new(1, members).unwrap());
    let store = ReplicatedObjects::new(repo(), board.transport(node(100)), map, Config::default());
    (board, nodes, store)
}

/// The records of the store nodes, as a reader of the store finds them.
struct Nodes {
    nodes: Vec<StoreNode<SimEnv>>,
    store: Store,
}

impl Scan for Nodes {
    async fn records_under(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
        let prefix = [urd_local::RECORD_PREFIX, prefix].concat();
        let mut keys = BTreeSet::new();
        for node in &self.nodes {
            let Some(local) = node
                .repository(&repo(), false)
                .await
                .map_err(|e| e.to_string())?
            else {
                continue;
            };
            let found = local.meta().scan(KeyRange::prefix(&prefix), 10_000).await;
            let found = found.map_err(|e| e.to_string())?.value;
            keys.extend(
                found
                    .into_iter()
                    .map(|(key, _)| key[urd_local::RECORD_PREFIX.len()..].to_vec()),
            );
        }
        // What a reader finds: a record on the node that is down alone is not found.
        let keys: Vec<Vec<u8>> = keys.into_iter().collect();
        let mut records = Vec::new();
        for chunk in keys.chunks(1024) {
            let values = self.store.records(chunk).await.map_err(|e| e.to_string())?;
            for (key, value) in chunk.iter().zip(values) {
                if let Some(value) = value {
                    records.push(([urd_local::RECORD_PREFIX, key].concat(), value));
                }
            }
        }
        Ok(records)
    }
}

/// The simulation of a land of `shape` over three store nodes, the repository's metadata
/// in a repository of its own; after the power loss, the node `down` is down until the
/// workspaces are dropped. The store has the deliberate bug `bug`, if any, in the land
/// alone.
fn simulation(shared: &Arc<Shared>, shape: Shape, down: NodeId, bug: Option<Bug>) -> Sim<'static> {
    let mut sim = SimBuilder::new(17)
        .duration(Duration::from_hours(1))
        .build();
    let host = Arc::clone(shared);
    sim.host(HOST, move |env| {
        let shared = Arc::clone(&host);
        async move {
            let dir = Path::new("/meta");
            if shared.boots.fetch_add(1, Ordering::SeqCst) == 0 {
                let (_board, _nodes, store) = cluster(&env).await;
                let meta = Local::init(env.clone(), dir, Options::default())
                    .await
                    .unwrap();
                let (engine, _) = Engine::init(env.clone(), store.clone(), meta.meta().clone())
                    .await
                    .unwrap();
                let landing = prepare(&engine, shape).await;
                let head = engine.reference(&main_ref()).await.unwrap().unwrap().head;
                *shared.before.lock().unwrap() = Some(head);
                shared.landing.lock().unwrap().clone_from(&landing);
                shared.phase.store(1, Ordering::SeqCst);
                while shared.go.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let engine = match bug {
                    Some(bug) => {
                        let buggy = store.with_bug(bug);
                        Engine::open(env.clone(), buggy, meta.meta().clone())
                            .await
                            .unwrap()
                    }
                    None => engine,
                };
                land_all(&engine, &landing).await.unwrap();
                shared.phase.store(2, Ordering::SeqCst);
            } else {
                let verdict = check_after_cut(&env, &shared, dir, down).await;
                *shared.verdict.lock().unwrap() = Some(verdict);
            }
            std::future::pending::<std::io::Result<()>>().await
        }
    })
    .unwrap();
    sim
}

/// The checks after the power loss, with the node `down` down until the workspaces are
/// dropped.
async fn check_after_cut(
    env: &SimEnv,
    shared: &Shared,
    dir: &Path,
    down: NodeId,
) -> Result<bool, String> {
    let (board, nodes, store) = cluster(env).await;
    board.detach(down);
    let meta = Local::open(env.clone(), dir, Options::default())
        .await
        .unwrap();
    let engine = Engine::open(env.clone(), store.clone(), meta.meta().clone())
        .await
        .map_err(|e| e.to_string())?
        .with_trash_days(0);
    let before = shared.before.lock().unwrap().unwrap();
    let landing = shared.landing.lock().unwrap().clone();
    let back = nodes.iter().find(|n| n.id() == down).unwrap().clone();
    let bring_back = || {
        tokio::spawn(urd_replica::serve(
            board.attach(down),
            StoreService::new(back),
        ));
    };
    let scan = Nodes {
        nodes,
        store: store.clone(),
    };
    let verdict = check_then_sweep(&engine, (&store, &scan), before, &landing, bring_back).await;
    meta.close().await.unwrap();
    verdict
}

/// Cuts the land of `shape` at moments spread over it, with each node down in turn after
/// the cut: the first violation found, if any.
fn cut_everywhere(shape: Shape, bug: Option<Bug>) -> Result<(), String> {
    let label = format!("{shape:?} over {NODES} store nodes");
    cut_everywhere_in(&label, |shared, point| {
        let down = node(1 + u64::try_from(point).unwrap() % NODES);
        simulation(shared, shape, down, bug)
    })
}

#[test]
fn a_land_as_it_is_over_store_nodes_cut_at_any_moment_leaves_no_ref_lacking() {
    cut_everywhere(Shape::AsItIs, None).unwrap();
}

#[test]
fn a_round_of_lands_over_store_nodes_cut_at_any_moment_leaves_no_ref_lacking() {
    cut_everywhere(Shape::Round, None).unwrap();
}

#[test]
fn a_write_answered_before_its_copies_are_durable_is_caught() {
    let found = cut_everywhere(Shape::Round, Some(Bug::PutAnswersEarly));
    let why = found.expect_err("the bug went unseen");
    assert!(
        why.contains("lacks") || why.contains("but not the content"),
        "{why}"
    );
    println!("{why}");
}
