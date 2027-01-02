//! The metadata of repositories served by the meta nodes of a cluster, in one process:
//! servers on the loopback, the first of which made the cluster and the others joined it,
//! and a node of role `api` that reaches them through [`RemoteMeta`]. The client agrees
//! with the store in memory, as the store's own tests check it, over one node and over
//! three, its own writes read back from every replica; a forwarded write whose reply does
//! not decode has an unknown outcome; and the repositories a server holds are in its
//! directory as they are made, renamed and purged.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;
use crate::support::{Op, everything, op, run_op};

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::Scratch;
use proptest::collection::vec;
use proptest::test_runner::{Config as Cases, TestCaseError, TestRunner};
use tokio::sync::oneshot;
use urd_ca::Roles;
use urd_env::{Env as _, Listener as _, Net as _, RealEnv};
use urd_meta::{MemMeta, MetaBackend as _, Outcome, Txn, Write};
use urd_raft::links::Reply;
use urd_raft::{GroupId, Inbound, LinkError, Links, Member, MetaNode, NodeInfo, NodeOptions, Peer};
use urdd::cluster::{self, Node, RaftLinks};
use urdd::config::Cluster;
use urdd::meta::{RemoteMeta, pb};
use urdd::{Config, Options, ServeError, Server, folder};

/// A runtime of its own, whose servers serve between the test's calls.
pub(crate) fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
}

/// A data folder `name` in `scratch` that serves a cluster, on ports the system picks.
pub(crate) async fn made(scratch: &Scratch, name: &str) -> PathBuf {
    let dir = scratch.dir.join(name);
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        admin: "127.0.0.1:0".parse().unwrap(),
        cluster: Cluster {
            listen: Some("127.0.0.1:0".parse().unwrap()),
            ..Cluster::default()
        },
        ..Config::default()
    };
    folder::init(&RealEnv::new(), &dir, &config).await.unwrap();
    dir
}

/// A folder `name` in `scratch` joined to the cluster of the folder `a`, whose node serves
/// at `address`, with the roles `roles`.
pub(crate) async fn joined(
    scratch: &Scratch,
    (a, address): (&Path, &str),
    name: &str,
    roles: &str,
) -> PathBuf {
    let env = RealEnv::new();
    let token = cluster::join_token(&env, a, roles.parse().unwrap(), Duration::from_hours(1))
        .await
        .unwrap();
    let dir = made(scratch, name).await;
    cluster::join(&env, &dir, address, &token, Roles::NONE)
        .await
        .unwrap();
    dir
}

/// A server of a data folder, its cluster served on the loopback, until it is stopped or
/// dropped.
pub(crate) struct Served {
    /// The address it serves its cluster on.
    pub(crate) address: String,
    stop: Option<oneshot::Sender<()>>,
    _task: tokio::task::JoinHandle<Result<(), ServeError>>,
}

impl Served {
    pub(crate) async fn start(dir: &Path) -> Self {
        let env = RealEnv::new();
        let server = Server::open(env.clone(), dir, Options::default())
            .await
            .unwrap();
        let listener = env.net().bind(0).await.unwrap();
        let admin = env.net().bind(0).await.unwrap();
        let cluster = env.net().bind(0).await.unwrap();
        let address = format!("127.0.0.1:{}", cluster.local_port().unwrap());
        let (stop, stopped) = oneshot::channel::<()>();
        let task =
            tokio::spawn(
                server.run_with_cluster(listener, admin, Some(cluster), async move {
                    drop(stopped.await);
                }),
            );
        Self {
            address,
            stop: Some(stop),
            _task: task,
        }
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.send(()).ok();
        }
    }
}

/// A cluster of `meta` servers with every role, the first of which made it, and the node of
/// a client of role `api`, once every server is a voter of the directory.
pub(crate) async fn cluster_of(
    scratch: &Scratch,
    meta: usize,
) -> (Vec<Served>, Arc<Node<RealEnv>>) {
    let env = RealEnv::new();
    let a = made(scratch, "a").await;
    cluster::init(&env, &a, Roles::all()).await.unwrap();
    let mut servers = vec![Served::start(&a).await];
    let address = servers[0].address.clone();
    for n in 1..meta {
        let dir = joined(scratch, (&a, &address), &format!("m{n}"), "meta").await;
        servers.push(Served::start(&dir).await);
    }
    let client = joined(scratch, (&a, &address), "client", "api").await;
    let client = Arc::new(
        Node::open(env, &client, urd_ca::NODE_LIFETIME)
            .await
            .unwrap(),
    );
    settled(&client, &address, 0, meta).await;
    (servers, client)
}

/// The status of the group `group` as the node at `address` sees it, if it answers.
pub(crate) async fn status_at(
    client: &Node<RealEnv>,
    address: &str,
    group: u64,
) -> Option<pb::GroupStatus> {
    let (connection, config) = client.connection(address, None).ok()?;
    let request = pb::StatusRequest {
        groups: vec![group],
        ..Default::default()
    };
    let answer = pb::MetaClient::new(connection, config)
        .status(request)
        .await
        .ok()?
        .into_owned();
    answer
        .groups
        .into_iter()
        .find(|status| status.group == group)
}

/// Waits until the node at `address` sees the group `group` led, with `voters` voters and
/// no learner.
pub(crate) async fn settled(client: &Node<RealEnv>, address: &str, group: u64, voters: usize) {
    let mut last = None;
    for _ in 0..600 {
        if let Some(status) = status_at(client, address, group).await {
            if !status.leader.is_empty()
                && status.voters.len() == voters
                && status.learners.is_empty()
            {
                return;
            }
            last = Some(status);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the group {group} never settled with {voters} voters: {last:?}");
}

/// The group of a new repository `name`, made through the node at `seeds`, once it is led
/// with `voters` voters.
pub(crate) async fn group_made(
    client: &Node<RealEnv>,
    seeds: &[String],
    name: &str,
    voters: usize,
) -> u64 {
    let group = RemoteMeta::group_of(client, seeds, name.as_bytes(), true)
        .await
        .unwrap()
        .unwrap();
    settled(client, &seeds[0], group, voters).await;
    group
}

/// Runs `ops` on the store in memory and on a client of the group `group`, a new client at
/// each reopening, and says where they first differ.
async fn agree(
    client: Arc<Node<RealEnv>>,
    seeds: Vec<String>,
    group: u64,
    ops: Vec<Op>,
) -> Result<(), String> {
    let memory = MemMeta::new();
    let connect = || RemoteMeta::connect(Arc::clone(&client), &seeds, group);
    let mut remote = connect().await.map_err(|e| format!("connect: {e}"))?;
    for (i, op) in ops.iter().enumerate() {
        if let Op::Reopen = op {
            remote = connect().await.map_err(|e| format!("connect: {e}"))?;
            continue;
        }
        let expected = run_op(&memory, op).await?;
        let found = run_op(&remote, op).await?;
        if found != expected {
            return Err(format!(
                "operation {i}, {op:?}:\n memory: {expected:?}\n remote: {found:?}"
            ));
        }
    }
    let expected = everything(&memory).await.map_err(|e| e.to_string())?;
    let found = everything(&remote).await.map_err(|e| e.to_string())?;
    if found != expected {
        return Err(format!(
            "at the end:\n memory: {expected:?}\n remote: {found:?}"
        ));
    }
    Ok(())
}

/// The contract of the store, through a client of a cluster of `meta` meta nodes: each
/// case on a group of its own.
fn the_contract_holds_over(meta: usize, cases: u32) {
    let scratch = Scratch::new();
    let runtime = runtime();
    let (servers, client) = runtime.block_on(cluster_of(&scratch, meta));
    let seeds: Vec<String> = servers
        .iter()
        .map(|served| served.address.clone())
        .collect();
    let made = std::cell::Cell::new(0_u32);
    let mut runner = TestRunner::new(Cases {
        cases,
        failure_persistence: None,
        ..Cases::default()
    });
    runner
        .run(&vec(op(), 1..30), |ops| {
            made.set(made.get() + 1);
            let name = format!("repository-{}", made.get());
            let result = runtime.block_on(async {
                let group = group_made(&client, &seeds, &name, meta).await;
                agree(Arc::clone(&client), seeds.clone(), group, ops).await
            });
            result.map_err(TestCaseError::fail)
        })
        .unwrap();
    drop(servers);
}

#[test]
fn a_client_of_one_meta_node_agrees_with_the_memory_store() {
    the_contract_holds_over(1, 8);
}

#[test]
fn a_client_of_three_meta_nodes_agrees_with_the_memory_store() {
    the_contract_holds_over(3, 8);
}

#[test]
fn a_scan_after_a_write_sees_it_on_every_replica() {
    let scratch = Scratch::new();
    let runtime = runtime();
    runtime.block_on(async {
        let (servers, client) = cluster_of(&scratch, 3).await;
        let seeds: Vec<String> = servers
            .iter()
            .map(|served| served.address.clone())
            .collect();
        let group = group_made(&client, &seeds, "scanned", 3).await;
        let remote = RemoteMeta::connect(Arc::clone(&client), &seeds, group)
            .await
            .unwrap();
        // Each scan goes to the next replica: three in a row see every write before them.
        for n in 0..12_u64 {
            let key = format!("k{n:02}").into_bytes();
            remote
                .txn(Txn::new(
                    Vec::new(),
                    vec![Write::Put(key, n.to_le_bytes().to_vec())],
                ))
                .await
                .unwrap();
            let read = remote
                .scan(urd_meta::KeyRange::all(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(
                read.value.len(),
                usize::try_from(n).unwrap() + 1,
                "after write {n}"
            );
        }
    });
}

#[test]
fn a_watch_gives_its_range_then_each_change_of_it() {
    let scratch = Scratch::new();
    let runtime = runtime();
    runtime.block_on(async {
        let (servers, client) = cluster_of(&scratch, 3).await;
        let seeds: Vec<String> = servers
            .iter()
            .map(|served| served.address.clone())
            .collect();
        let group = group_made(&client, &seeds, "watched", 3).await;
        let remote = RemoteMeta::connect(Arc::clone(&client), &seeds, group)
            .await
            .unwrap();
        let put = |key: &str, value: &str| {
            Txn::new(
                Vec::new(),
                vec![Write::Put(
                    key.as_bytes().to_vec(),
                    value.as_bytes().to_vec(),
                )],
            )
        };
        remote.txn(put("w/a", "1")).await.unwrap();
        let Outcome::Committed { revision } = remote.txn(put("x", "outside")).await.unwrap() else {
            panic!("a put with no condition commits");
        };
        // On a follower: the replica it watches is its own, which may not have applied the
        // puts yet, unless the watch asks for their revision.
        let status = status_at(&client, &seeds[0], group).await.unwrap();
        let on = servers
            .iter()
            .find(|served| {
                status
                    .nodes
                    .iter()
                    .any(|n| n.address == served.address && n.node != status.leader)
            })
            .unwrap();
        let (connection, config) = client.connection(&on.address, None).unwrap();
        let request = pb::WatchRequest {
            group,
            range: Some(pb::Range {
                start: Some(pb::Bound {
                    key: b"w/".to_vec(),
                    inclusive: true,
                    ..Default::default()
                })
                .into(),
                end: Some(pb::Bound {
                    key: b"w0".to_vec(),
                    inclusive: false,
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            })
            .into(),
            min_revision: revision,
            ..Default::default()
        };
        let mut stream = pb::MetaClient::new(connection, config)
            .watch(request)
            .await
            .unwrap();
        let mut next = async || -> pb::WatchResponse {
            tokio::time::timeout(Duration::from_secs(10), stream.message())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .to_owned_message()
        };
        let keys = |part: &pb::WatchResponse| -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
            part.changes
                .iter()
                .map(|change| {
                    (
                        change.key.clone(),
                        change.entry.as_option().map(|e| e.value.clone()),
                    )
                })
                .collect()
        };
        let first = next().await;
        assert_eq!(keys(&first), vec![(b"w/a".to_vec(), Some(b"1".to_vec()))]);
        remote.txn(put("x", "still outside")).await.unwrap();
        remote.txn(put("w/b", "2")).await.unwrap();
        let second = next().await;
        assert!(second.revision > first.revision);
        assert_eq!(keys(&second), vec![(b"w/b".to_vec(), Some(b"2".to_vec()))]);
        remote
            .txn(Txn::new(Vec::new(), vec![Write::Delete(b"w/a".to_vec())]))
            .await
            .unwrap();
        let third = next().await;
        assert_eq!(keys(&third), vec![(b"w/a".to_vec(), None)]);
    });
}

/// Links that corrupt every reply this node gives while `corrupt` is set.
struct Corrupting {
    links: RaftLinks<RealEnv>,
    corrupt: Arc<AtomicBool>,
}

impl Links for Corrupting {
    fn call(
        &self,
        to: u64,
        addr: &str,
        group: GroupId,
        request: Vec<u8>,
        timeout: Duration,
    ) -> Reply {
        self.links.call(to, addr, group, request, timeout)
    }

    fn serve(&self, inbound: Arc<dyn Inbound>) {
        self.links.serve(Arc::new(CorruptingInbound {
            inbound,
            corrupt: Arc::clone(&self.corrupt),
        }));
    }
}

struct CorruptingInbound {
    inbound: Arc<dyn Inbound>,
    corrupt: Arc<AtomicBool>,
}

impl Inbound for CorruptingInbound {
    fn handle(&self, from: Peer, group: GroupId, request: Vec<u8>) -> Reply {
        let (reply, corrupt) = (
            self.inbound.handle(from, group, request),
            Arc::clone(&self.corrupt),
        );
        Box::pin(async move {
            let mut reply = reply.await?;
            if corrupt.load(Ordering::SeqCst) {
                // Cut short, its first byte changed: no reply of the consensus reads so.
                reply.truncate(reply.len() / 2);
                if let Some(first) = reply.first_mut() {
                    *first ^= 0xa5;
                }
            }
            Ok::<_, LinkError>(reply)
        })
    }
}

/// The meta node of the cluster node `node`, at `address`, in `dir`, over links that
/// corrupt its replies while the flag given back is set.
async fn corruptible(
    node: &Arc<Node<RealEnv>>,
    address: &str,
    dir: &Path,
    founder: bool,
) -> (MetaNode<RealEnv>, Arc<AtomicBool>) {
    let corrupt = Arc::new(AtomicBool::new(false));
    let links: Arc<dyn Links> = Arc::new(Corrupting {
        links: RaftLinks::new(Arc::clone(node)),
        corrupt: Arc::clone(&corrupt),
    });
    let id = node.id().get();
    let member = Member::new(NodeInfo::new(address.to_owned(), urd_raft::Roles::META), "");
    let founders = if founder {
        std::collections::BTreeMap::from([(id, member.clone())])
    } else {
        std::collections::BTreeMap::new()
    };
    let options = NodeOptions {
        founders,
        ..NodeOptions::new(id, member, dir.join("raft"), Arc::clone(&links))
    };
    let meta = MetaNode::open(RealEnv::new(), options).await.unwrap();
    links.serve(Arc::new(meta.clone()));
    (meta, corrupt)
}

/// The node of the folder `dir`, serving its cluster on a port of the loopback; and its
/// address.
async fn serving(dir: &Path) -> (Arc<Node<RealEnv>>, String) {
    let node = Arc::new(
        Node::open(RealEnv::new(), dir, urd_ca::NODE_LIFETIME)
            .await
            .unwrap(),
    );
    let listener = RealEnv::new().net().bind(0).await.unwrap();
    let address = format!("127.0.0.1:{}", listener.local_port().unwrap());
    tokio::spawn(Arc::clone(&node).serve(listener));
    (node, address)
}

#[test]
fn a_forwarded_write_whose_reply_does_not_decode_has_an_unknown_outcome() {
    let scratch = Scratch::new();
    let runtime = runtime();
    runtime.block_on(async {
        let env = RealEnv::new();
        let a = made(&scratch, "a").await;
        cluster::init(&env, &a, Roles::all()).await.unwrap();
        let (node_a, address_a) = serving(&a).await;
        let b = joined(&scratch, (&a, &address_a), "b", "meta").await;
        let (node_b, address_b) = serving(&b).await;
        let (meta_a, corrupt_a) = corruptible(&node_a, &address_a, &a, true).await;
        let (meta_b, corrupt_b) = corruptible(&node_b, &address_b, &b, false).await;
        // The founder is a member within a pass of its directory.
        while meta_a.map().await.unwrap().members.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let member = Member::new(NodeInfo::new(address_b.clone(), urd_raft::Roles::META), "");
        meta_a.join(node_b.id().get(), member).await.unwrap();
        let group = meta_a.make_group(b"corrupted").await.unwrap();
        // Both replicas open, and one leads.
        let (leader, follower, corrupt) = loop {
            if let (Some(on_a), Some(on_b)) = (meta_a.group(group), meta_b.group(group))
                && on_a.status().voters().len() == 2
                && let Some((lead, _)) = on_a.leader()
            {
                if lead == node_a.id().get() {
                    break (on_a, on_b, corrupt_a);
                }
                break (on_b, on_a, corrupt_b);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let put = |n: u64| {
            Txn::new(
                Vec::new(),
                vec![Write::Put(b"k".to_vec(), n.to_le_bytes().to_vec())],
            )
        };
        // Once the follower knows its leader: a write no leader took is tried again.
        loop {
            match follower.write(put(1)).await {
                Ok(_) => break,
                Err(urd_raft::WriteError::NotApplied(_)) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(error) => panic!("{error:?}"),
            }
        }
        corrupt.store(true, Ordering::SeqCst);
        let written = follower.write(put(2)).await;
        corrupt.store(false, Ordering::SeqCst);
        assert!(
            matches!(written, Err(urd_raft::WriteError::Unknown(_))),
            "{written:?}"
        );
        // Whatever it did, the group goes on.
        follower.write(put(3)).await.unwrap();
        let _ = leader;
        meta_b.close().await.unwrap();
        meta_a.close().await.unwrap();
    });
}

#[test]
fn a_server_writes_its_repositories_in_its_directory_as_they_are_made_renamed_and_purged() {
    let scratch = Scratch::new();
    let runtime = runtime();
    runtime.block_on(async {
        let dir = scratch.dir.join("alone");
        let config = Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            admin: "127.0.0.1:0".parse().unwrap(),
            ..Config::default()
        };
        folder::init(&RealEnv::new(), &dir, &config).await.unwrap();
        let running = common::Running::start(&dir).await;
        let admin = running.admin();
        admin.create("one").await.unwrap();
        admin.create("two").await.unwrap();
        let held = |names: &'static [&'static str]| {
            let admin = &admin;
            async move {
                let mut last = Vec::new();
                for _ in 0..100 {
                    let status = admin.cluster_status().await.unwrap();
                    let mut found: Vec<String> =
                        status.held.iter().map(|held| held.name.clone()).collect();
                    found.sort();
                    // The server, a member of its cluster of one within a pass.
                    if found == names && status.members.len() == 1 {
                        return status;
                    }
                    last = found;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                panic!("the directory holds {last:?}, not {names:?}");
            }
        };
        let status = held(&["one", "two"]).await;
        let node = format!(
            "{:016x}",
            folder::node(&RealEnv::new(), &dir).await.unwrap()
        );
        assert!(
            status.held.iter().all(|held| held.node == node),
            "{status:?}"
        );
        assert_eq!(status.members[0].node, node);
        admin.rename("two", "three").await.unwrap();
        held(&["one", "three"]).await;
        admin.delete("one").await.unwrap();
        // In the trash, it is still held.
        held(&["one", "three"]).await;
        admin.purge("one").await.unwrap();
        held(&["three"]).await;
        running.stop().await;
    });
}
