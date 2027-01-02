//! The store of objects over the cluster's links, in one process: servers on the loopback,
//! the first of which made the cluster and serves its directory, the others joined with the
//! role `store`, and a node of role `api` that reaches them. The store over them keeps the
//! contract every store keeps; the state of each namespace the directory records reaches
//! every store node, even one that missed the call; and as store nodes join and another
//! drains, every object written before is found all along, then sits on its new owners.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common::Scratch;
use crate::meta::{Served, joined, made, runtime};

use std::cell::Cell;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use urd_env::RealEnv;
use urd_replica::{
    ClusterMap as _, Held, Key, NodeId, Placement, RepoKey, Request, Response, Space, SpaceState,
    Transport as _,
};
use urd_store::contract::{self, Coverage};
use urd_store::{BubbleId, Namespace, ObjectBackend as _, RegionId};
use urd_types::Hash;
use urd_types::object::ObjectType;
use urdd::cluster::{self, Node, Record};
use urdd::store::{LinkTransport, objects_of, space_key};

/// A cluster whose first server serves the directory and repositories, `stores` servers
/// of role `store`, and the node of a client of role `api` that follows the directory.
pub(crate) struct Stores {
    pub(crate) servers: Vec<Served>,
    /// The folder of the first server, then of each store server.
    pub(crate) dirs: Vec<PathBuf>,
    pub(crate) client: Arc<Node<RealEnv>>,
    _follow: tokio::task::JoinHandle<()>,
}

impl Stores {
    /// Starts the first server and `stores` store servers, and the client, once the client
    /// sees every store node in the placement and the cluster's secret.
    pub(crate) async fn start(scratch: &Scratch, stores: usize) -> Self {
        if std::env::var_os("URD_TEST_LOG").is_some() {
            let _ = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .try_init();
        }
        let env = RealEnv::new();
        let a = made(scratch, "a").await;
        cluster::init(&env, &a, "meta,api".parse().unwrap())
            .await
            .unwrap();
        let mut servers = vec![Served::start(&a).await];
        let mut dirs = vec![a.clone()];
        for n in 0..stores {
            let dir = joined(
                scratch,
                (&a, &servers[0].address),
                &format!("s{n}"),
                "store",
            )
            .await;
            servers.push(Served::start(&dir).await);
            dirs.push(dir);
        }
        let client = joined(scratch, (&a, &servers[0].address), "client", "api").await;
        let client = Arc::new(
            Node::open(env, &client, urd_ca::NODE_LIFETIME)
                .await
                .unwrap(),
        );
        let follow = tokio::spawn(urdd::store::follow(Arc::clone(&client)));
        let stores = Self {
            servers,
            dirs,
            client,
            _follow: follow,
        };
        stores
            .placed(|map| map.stores().count() == stores.servers.len() - 1 && map.before.is_empty())
            .await;
        stores
    }

    /// Waits until the map the client follows is as `placed` wants it, and the cluster has
    /// its secret.
    pub(crate) async fn placed(&self, placed: impl Fn(&urd_replica::Map) -> bool) {
        let map = self.client.store_map();
        for _ in 0..1200 {
            if map.secret().is_some() && placed(&map.current()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let now = map.current();
        let moved: Vec<(NodeId, Option<u64>)> = now
            .before
            .iter()
            .flat_map(urd_replica::Map::stores)
            .map(|m| (m.node, map.moved(m.node)))
            .collect();
        panic!("the placement never came: {now:?}, moved {moved:?}");
    }

    /// The transport of the client to the store nodes.
    pub(crate) fn transport(&self) -> LinkTransport<RealEnv> {
        LinkTransport::new(Arc::clone(&self.client), self.client.store_map().clone())
    }

    /// The store nodes of the placement.
    pub(crate) fn nodes(&self) -> Vec<NodeId> {
        self.client
            .store_map()
            .current()
            .stores()
            .map(|member| member.node)
            .collect()
    }
}

/// The number of the node of the folder `dir`.
async fn node_of(dir: &std::path::Path) -> NodeId {
    let node = Node::open(RealEnv::new(), dir, urd_ca::NODE_LIFETIME)
        .await
        .unwrap();
    NodeId::new(node.id().get()).unwrap()
}

#[test]
fn a_store_over_three_store_servers_keeps_the_contract() {
    let coverage = runtime().block_on(async {
        let scratch = Scratch::new();
        let stores = Stores::start(&scratch, 3).await;
        let objects = objects_of(&stores.client);
        let count = Cell::new(0u8);
        let make = async || {
            count.set(count.get() + 1);
            objects([count.get(); 16])
        };
        contract::check(make).await.unwrap();
        contract::check_regions(make).await.unwrap();
        contract::check_bubbles(make).await.unwrap();
        let mut coverage = Coverage::default();
        for seed in [1, 2] {
            let run = contract::agrees_with_model(make().await, seed, 200).await;
            coverage.add(&run.unwrap());
        }
        coverage
    });
    assert_eq!(coverage.missing(), []);
}

/// Whether every node of `nodes` answers `request` with what `wants` accepts, within ten
/// seconds.
async fn everywhere(
    transport: &LinkTransport<RealEnv>,
    nodes: &[NodeId],
    request: impl Fn() -> Request,
    wants: impl Fn(&Response) -> bool,
) -> bool {
    for _ in 0..200 {
        let mut all = true;
        for node in nodes {
            match transport.call(*node, request()).await {
                Ok(answer) if wants(&answer) => {}
                _ => all = false,
            }
        }
        if all {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[test]
fn the_state_of_each_namespace_in_the_directory_reaches_every_store_node() {
    runtime().block_on(async {
        let scratch = Scratch::new();
        let stores = Stores::start(&scratch, 3).await;
        let (transport, nodes) = (stores.transport(), stores.nodes());
        let repo = RepoKey::from_bytes([1; 16]);
        let objects = objects_of(&stores.client)(*repo.as_bytes());
        let (kept, missed) = (BubbleId::from_bytes([5; 16]), BubbleId::from_bytes([6; 16]));
        objects.make_bubble(&kept).await.unwrap();
        let region = RegionId::new("secrets").unwrap();
        let object = b"a secret".to_vec();
        let id = ObjectType::Content.hash(&object);
        objects
            .put_in(&Namespace::Region(region.clone()), ObjectType::Content, id, object)
            .await
            .unwrap();
        let record = |space: Space, state: SpaceState| {
            let client = Arc::clone(&stores.client);
            async move {
                let state = match state {
                    SpaceState::Live => urd_raft::SpaceState::Live,
                    SpaceState::Trashed => urd_raft::SpaceState::Trashed,
                    SpaceState::Removed => urd_raft::SpaceState::Removed,
                };
                client
                    .record(Record::Space(space_key(&repo, &space), state))
                    .await
                    .unwrap();
            }
        };
        // Recorded in the directory alone, as if every store node had missed the call.
        record(Space::Bubble(kept), SpaceState::Trashed).await;
        let trash = || Request::BubblesInTrash { repo };
        let holds = |bubble: BubbleId| {
            move |answer: &Response| matches!(answer, Response::Bubbles(b) if b.contains(&bubble))
        };
        assert!(everywhere(&transport, &nodes, trash, holds(kept)).await, "not trashed");
        record(Space::Bubble(kept), SpaceState::Live).await;
        let lacks = |answer: &Response| matches!(answer, Response::Bubbles(b) if b.is_empty());
        assert!(everywhere(&transport, &nodes, trash, lacks).await, "not restored");
        // A bubble no store node ever made is made on each.
        record(Space::Bubble(missed), SpaceState::Live).await;
        let bytes = || Request::BubbleBytes {
            repo,
            bubble: missed,
        };
        let made = |answer: &Response| matches!(answer, Response::Bytes(_));
        assert!(everywhere(&transport, &nodes, bytes, made).await, "not made");
        record(Space::Region(region.clone()), SpaceState::Removed).await;
        let regions = || Request::RegionsHeld { repo };
        let dropped = |answer: &Response| matches!(answer, Response::Regions(r) if r.is_empty());
        assert!(everywhere(&transport, &nodes, regions, dropped).await, "not dropped");
    });
}

/// The records [`written`] writes: `count` keys, each with its value.
fn records(count: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
    (0..count)
        .map(|n| {
            (
                format!("key {n}").into_bytes(),
                format!("value {n}").into_bytes(),
            )
        })
        .collect()
}

/// Writes `count` objects and `count` records of the repository `repo` through the client:
/// gives the ids of the objects. Records are asked of their owners alone, without
/// fallbacks, so a read that forgets the old owners misses those that moved.
async fn written(stores: &Stores, repo: RepoKey, count: usize) -> Vec<Hash> {
    let objects = objects_of(&stores.client)(*repo.as_bytes());
    let mut ids = Vec::new();
    for n in 0..count {
        let object = format!("object {n}").into_bytes();
        let id = ObjectType::Content.hash(&object);
        objects.put(ObjectType::Content, id, object).await.unwrap();
        ids.push(id);
    }
    objects.set_records(records(count)).await.unwrap();
    ids
}

/// Reads each of `ids` of `repo` again and again until `stop`, through a store of its own:
/// counts the reads that did not find one.
fn reader(
    stores: &Stores,
    repo: RepoKey,
    ids: Vec<Hash>,
    stop: Arc<AtomicBool>,
) -> (tokio::task::JoinHandle<Vec<String>>, Arc<AtomicUsize>) {
    let objects = objects_of(&stores.client)(*repo.as_bytes());
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&reads);
    let task = tokio::spawn(async move {
        let (mut missed, records) = (Vec::new(), records(ids.len()));
        let keys: Vec<Vec<u8>> = records.iter().map(|(key, _)| key.clone()).collect();
        while !stop.load(Ordering::SeqCst) {
            for id in &ids {
                match objects.get(*id).await {
                    Ok(Some(_)) => {}
                    other => missed.push(format!("{id}: {other:?}")),
                }
                counted.fetch_add(1, Ordering::Relaxed);
            }
            match objects.records(&keys).await {
                Ok(values) => {
                    let wrong = records
                        .iter()
                        .zip(values)
                        .filter(|((_, value), read)| read.as_ref() != Some(value));
                    missed.extend(wrong.map(|((key, _), read)| {
                        format!("{}: {read:?}", String::from_utf8_lossy(key))
                    }));
                }
                Err(error) => missed.push(format!("records: {error}")),
            }
        }
        missed
    });
    (task, reads)
}

/// The ids of `ids` of `repo`, and the keys of its records, that one of their owners in
/// the placement does not hold (committed, for a record).
async fn not_on_owners(stores: &Stores, repo: RepoKey, ids: &[Hash]) -> Vec<String> {
    let (transport, map) = (stores.transport(), stores.client.store_map().current());
    let placement = Placement::new(&map);
    let mut wrong = Vec::new();
    for id in ids {
        for owner in placement.place(&repo, Key::Object(*id), 3, 0).owners {
            let request = Request::Has {
                repo,
                ns: Namespace::Public,
                ids: vec![*id],
            };
            match transport.call(owner, request).await {
                Ok(Response::Held(held)) if held == [true] => {}
                other => wrong.push(format!("{id} on {owner}: {other:?}")),
            }
        }
    }
    for (key, value) in records(ids.len()) {
        for owner in placement.place(&repo, Key::Record(&key), 3, 0).owners {
            let keys = vec![key.clone()];
            let held = Some(Held {
                value: value.clone(),
                provisional: false,
            });
            match transport
                .call(owner, Request::GetRecords { repo, keys })
                .await
            {
                Ok(Response::Records(answer)) if answer == [held] => {}
                other => {
                    let key = String::from_utf8_lossy(&key);
                    wrong.push(format!("{key} on {owner}: {other:?}"));
                }
            }
        }
    }
    wrong
}

#[test]
fn every_object_is_found_as_store_nodes_join_and_another_drains() {
    runtime().block_on(async {
        let scratch = Scratch::new();
        let mut stores = Stores::start(&scratch, 3).await;
        let repo = RepoKey::from_bytes([2; 16]);
        let ids = written(&stores, repo, 300).await;
        let stop = Arc::new(AtomicBool::new(false));
        let (reading, reads) = reader(&stores, repo, ids.clone(), Arc::clone(&stop));
        // Three store nodes join: the placement changes, and the nodes move what they hold.
        // Some objects now have only new owners, found on their old ones until moved.
        let a = stores.dirs[0].clone();
        let first = stores.client.store_map().current();
        let mut joining = BTreeSet::new();
        for name in ["s3", "s4", "s5"] {
            let dir = joined(&scratch, (&a, &stores.servers[0].address), name, "store").await;
            stores.servers.push(Served::start(&dir).await);
            joining.insert(node_of(&dir).await);
            stores.dirs.push(dir);
        }
        stores
            .placed(|map| {
                joining
                    .iter()
                    .all(|node| map.stores().any(|m| m.node == *node))
                    && map.before.is_empty()
            })
            .await;
        let now = stores.client.store_map().current();
        let only_new = ids
            .iter()
            .filter(|id| {
                let owners = |map| {
                    Placement::new(map)
                        .place(&repo, Key::Object(**id), 3, 0)
                        .owners
                };
                let before = owners(&first);
                owners(&now).iter().all(|node| !before.contains(node))
            })
            .count();
        assert!(only_new > 0, "no object changed all its owners");
        assert_eq!(
            not_on_owners(&stores, repo, &ids).await,
            Vec::<String>::new()
        );
        // The first store node drains: out of the placement, what it holds moved.
        let drained = node_of(&stores.dirs[1]).await;
        let id = urd_ca::NodeId::new(drained.get()).unwrap();
        cluster::drain_node(&RealEnv::new(), &a, id).await.unwrap();
        stores
            .placed(|map| map.stores().all(|m| m.node != drained) && map.before.is_empty())
            .await;
        assert_eq!(
            not_on_owners(&stores, repo, &ids).await,
            Vec::<String>::new()
        );
        // Removed, it serves no more: every object is still found.
        cluster::remove_node(&RealEnv::new(), &a, id).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        stop.store(true, Ordering::SeqCst);
        let missed = reading.await.unwrap();
        assert!(
            reads.load(Ordering::Relaxed) > ids.len(),
            "the reader read too little"
        );
        assert_eq!(missed, Vec::<String>::new());
        let objects = objects_of(&stores.client)(*repo.as_bytes());
        for id in &ids {
            assert!(objects.get(*id).await.unwrap().is_some(), "{id}");
        }
        let left: BTreeSet<NodeId> = stores.nodes().into_iter().collect();
        assert_eq!(left.len(), 5);
        assert!(!left.contains(&drained));
    });
}
