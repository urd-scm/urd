//! What the tests share: objects, a simulated machine that runs a test in its one host, and
//! a cluster of store nodes in that host, reached through a switchboard.

#![allow(dead_code, reason = "each test uses a part of the support")]

use std::cell::RefCell;
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use urd_env::sim::{SimBuilder, SimEnv};
use urd_local::Options;
use urd_replica::digest::Secret;
use urd_replica::{
    BoardTransport, Config, Cut, Entropy, FixedMap, Key, Map, Member, NodeId, ReplicatedObjects,
    RepoKey, StoreNode, StoreService, Switchboard,
};
use urd_store::Namespace;
use urd_types::Hash;
use urd_types::frame::{self, Codec, Frame};
use urd_types::object::ObjectType;

/// An object: its type, bytes and id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Object {
    pub(crate) ty: ObjectType,
    pub(crate) bytes: Vec<u8>,
    pub(crate) id: Hash,
}

impl Object {
    /// Object number `n`, of `len` bytes that depend on `n`.
    pub(crate) fn numbered(n: u64, len: usize) -> Self {
        let mut x = n.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let bytes: Vec<u8> = (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes()[0]
            })
            .collect();
        let ty = ObjectType::Content;
        Self {
            ty,
            id: ty.hash(&bytes),
            bytes,
        }
    }

    /// Its frame, whole, not compressed.
    pub(crate) fn frame(&self) -> Arc<[u8]> {
        let frame = Frame {
            id: self.id,
            tag: self.ty.tag(),
            codec: Codec::None,
            raw_len: u32::try_from(self.bytes.len()).unwrap(),
            payload: &self.bytes,
        };
        let mut out = Vec::new();
        frame::encode(&frame, &mut out).unwrap();
        out.into()
    }
}

/// The settings of anti-entropy of the tests: the same secret on every node, rounds every
/// five seconds, and no scrubber unless a test runs it.
pub(crate) fn entropy() -> Entropy {
    Entropy {
        every: Duration::from_secs(5),
        timeout: Duration::from_secs(5),
        scrub: false,
        ..Entropy::new(Secret::from_bytes([9; 32]))
    }
}

/// Runs `test` in the one host of a simulated machine, and returns what it returns.
pub(crate) fn in_sim<T, F, Fut>(seed: u64, test: F) -> T
where
    T: 'static,
    F: FnOnce(SimEnv) -> Fut + 'static,
    Fut: Future<Output = T> + 'static,
{
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_hours(24))
        .build();
    let out: Rc<RefCell<Option<T>>> = Rc::default();
    let test = Rc::new(RefCell::new(Some(test)));
    let kept = out.clone();
    sim.client("test", move |env| {
        let (test, kept) = (test.clone(), kept.clone());
        async move {
            let test = test.borrow_mut().take().unwrap();
            let answer = test(env).await;
            *kept.borrow_mut() = Some(answer);
            Ok(())
        }
    })
    .unwrap();
    sim.run().unwrap();
    out.borrow_mut().take().unwrap()
}

/// Waits for the work a call left running to end: the copies of a write after its answer,
/// and the repairs of a read.
pub(crate) async fn settle() {
    tokio::time::sleep(Duration::from_secs(1)).await;
}

/// The repository of the tests.
pub(crate) fn repo() -> RepoKey {
    RepoKey::from_bytes([0x42; 16])
}

/// The number of node `n`.
pub(crate) fn node(n: u64) -> NodeId {
    NodeId::new(n).unwrap()
}

/// The number the tests call from, as a node that holds nothing.
pub(crate) fn caller() -> NodeId {
    node(1000)
}

/// Store nodes in the one host of a simulation, each in a folder of its own, reached
/// through a switchboard.
pub(crate) struct Cluster {
    pub(crate) env: SimEnv,
    pub(crate) board: Switchboard,
    pub(crate) nodes: Vec<StoreNode<SimEnv>>,
    pub(crate) map: FixedMap,
}

impl Cluster {
    /// `count` store nodes, numbered from 1, node `i` in the failure domain `d{i % domains}`.
    pub(crate) async fn start(env: &SimEnv, count: u64, domains: u64) -> Self {
        Self::start_in(env, "/nodes", count, domains, None).await
    }

    /// `count` store nodes, as [`Cluster::start`] makes them, in folders under `top`, each
    /// running anti-entropy with `entropy` if given (its rounds run when a test calls them).
    pub(crate) async fn start_in(
        env: &SimEnv,
        top: &str,
        count: u64,
        domains: u64,
        entropy: Option<Entropy>,
    ) -> Self {
        let board = Switchboard::new();
        let members = (1..=count)
            .map(|n| Member::store(node(n), 100, format!("d{}", n % domains)))
            .collect();
        let map = FixedMap::new(Map::new(1, members).unwrap());
        let mut nodes = Vec::new();
        for n in 1..=count {
            let root = PathBuf::from(format!("{top}/n{n}"));
            let store = StoreNode::open(env.clone(), node(n), &root, Options::default())
                .await
                .unwrap();
            let store = match &entropy {
                Some(config) => {
                    store.with_entropy(map.clone(), board.transport(node(n)), config.clone())
                }
                None => store,
            };
            nodes.push(store);
        }
        let cluster = Self {
            env: env.clone(),
            board,
            nodes,
            map,
        };
        for n in 1..=count {
            cluster.up(node(n));
        }
        cluster
    }

    /// The store node numbered `id`.
    pub(crate) fn node(&self, id: NodeId) -> &StoreNode<SimEnv> {
        self.nodes.iter().find(|n| n.id() == id).unwrap()
    }

    /// Puts `node` in place of the node of the same number, and brings it up.
    pub(crate) fn replace(&mut self, node: StoreNode<SimEnv>) {
        let id = node.id();
        self.board.detach(id);
        let at = self.nodes.iter().position(|n| n.id() == id).unwrap();
        self.nodes[at] = node;
        self.up(id);
    }

    /// The store of the repository of the tests over the cluster, with `config`.
    pub(crate) fn store(&self, config: Config) -> ReplicatedObjects<BoardTransport, FixedMap> {
        self.store_of(repo(), config)
    }

    /// The store of the repository `repo` over the cluster, with `config`.
    pub(crate) fn store_of(
        &self,
        repo: RepoKey,
        config: Config,
    ) -> ReplicatedObjects<BoardTransport, FixedMap> {
        ReplicatedObjects::new(
            repo,
            self.board.transport(caller()),
            self.map.clone(),
            config,
        )
    }

    /// Takes node `id` down: calls to it fail at once.
    pub(crate) fn down(&self, id: NodeId) {
        self.board.detach(id);
    }

    /// Brings node `id` up: it answers calls again.
    pub(crate) fn up(&self, id: NodeId) {
        let line = self.board.attach(id);
        let service = StoreService::new(self.node(id).clone());
        tokio::spawn(urd_replica::serve(line, service));
    }

    /// Makes calls to node `id` go unanswered, as across a network split.
    pub(crate) fn silence(&self, id: NodeId) {
        self.board.cut(caller(), id, Cut::Silent);
    }

    /// The owners and fallbacks of the object `id` of the tests' repository.
    pub(crate) fn placed(
        store: &ReplicatedObjects<BoardTransport, FixedMap>,
        id: Hash,
    ) -> urd_replica::Placed {
        let config = Config::default();
        store
            .placement()
            .place(&repo(), Key::Object(id), config.replicas, config.fallbacks)
    }

    /// The nodes that hold the object `id` in `ns`, asked directly, in their order.
    pub(crate) async fn holders(&self, ns: &Namespace, id: Hash) -> Vec<NodeId> {
        let mut holders = Vec::new();
        for store in &self.nodes {
            if store.has(&repo(), ns, &[id]).await.unwrap()[0] {
                holders.push(store.id());
            }
        }
        holders
    }

    /// The nodes that hold the record `key` committed, asked directly, with its value.
    pub(crate) async fn record_holders(&self, key: &[u8]) -> Vec<(NodeId, Vec<u8>)> {
        let mut holders = Vec::new();
        for store in &self.nodes {
            let held = store.records(&repo(), &[key.to_vec()]).await.unwrap()[0].clone();
            if let Some(held) = held.filter(|held| !held.provisional) {
                holders.push((store.id(), held.value));
            }
        }
        holders
    }

    /// How many hints the nodes hold, in all.
    pub(crate) async fn hints(&self) -> u64 {
        let mut count = 0;
        for store in &self.nodes {
            count += store.hints().await.unwrap().values().sum::<u64>();
        }
        count
    }

    /// Has every node hand its hints back once.
    pub(crate) async fn hand_off(&self) {
        for store in &self.nodes {
            store
                .hand_off(&self.board.transport(store.id()))
                .await
                .unwrap();
        }
    }
}
