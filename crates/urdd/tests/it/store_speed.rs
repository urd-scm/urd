//! The times of the store of objects between programs, on the real disk: store programs
//! joined to a cluster, and a node of role `api` in this process whose store reaches them
//! over the cluster's links, each write durable on two of them before it answers.
//!
//! - Over three store programs: a put of 4 KiB, a batch of 1,000 puts at once, a get of
//!   4 KiB, and a get while one owner answers 50 ms late, which the hedged read goes
//!   around.
//! - Over five: records set one call after the other, beside a commit and its land through
//!   a program whose objects are on them.
//! - A commit of 100 files and its land through a program whose objects are on three store
//!   programs, against the same through one server alone.
//!
//! Each measure is made `URD_SPEED_RUNS` times (20 by default), and the median of each
//! figure is shown. A measurement, run by hand in release:
//!
//! ```text
//! cargo test --release -p urdd --test it -- --ignored --nocapture store_speed::
//! ```

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "a measurement of programs this test runs, timed on the clock"
)]

use crate::cluster_process::urdd;
use crate::common::{self, Scratch};
use crate::meta::runtime;
use crate::meta_process::serve_logged;
use crate::store_process::{Programs, client, first_head, listen_port, main_ref, observer, placed};

use std::sync::Arc;
use std::time::{Duration, Instant};

use urd_auth::{Op, Repos, Token};
use urd_engine::{LandRequest, RepoApi as _, WorkspaceName};
use urd_env::RealEnv;
use urd_replica::{
    ClusterMap as _, Config, Key, NodeId, Placement, ReplicatedObjects, RepoKey, Request, Response,
    Transport, Unreachable,
};
use urd_rpc::RemoteClient;
use urd_store::ObjectBackend as _;
use urd_types::Hash;
use urd_types::id::ChangesetId;
use urd_types::object::ObjectType;
use urdd::cluster::Node;
use urdd::store::LinkTransport;
use urdd::tokens;

/// The runs of each measure.
fn runs() -> usize {
    std::env::var("URD_SPEED_RUNS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(20)
}

/// The quantile `q` of `times`, sorted.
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

/// The median of each figure over the runs: `figures[run][figure]`.
fn medians(figures: &[Vec<Duration>]) -> Vec<Duration> {
    (0..figures[0].len())
        .map(|f| {
            let mut column: Vec<Duration> = figures.iter().map(|run| run[f]).collect();
            column.sort_unstable();
            quantile(&column, 0.5)
        })
        .collect()
}

/// A transport that holds each call to `slow` for `delay` before it sends it.
#[derive(Clone)]
struct Slowed {
    inner: LinkTransport<RealEnv>,
    slow: Option<NodeId>,
    delay: Duration,
}

impl Transport for Slowed {
    async fn call(&self, node: NodeId, request: Request) -> Result<Response, Unreachable> {
        if Some(node) == self.slow {
            tokio::time::sleep(self.delay).await;
        }
        self.inner.call(node, request).await
    }
}

type Store = ReplicatedObjects<Slowed, urdd::store::DirectoryMap>;

/// The store of repository `repo` through `node`, with calls to `slow` held 50 ms.
fn store(node: &Arc<Node<RealEnv>>, repo: RepoKey, slow: Option<NodeId>) -> Store {
    let map = node.store_map().clone();
    let transport = Slowed {
        inner: LinkTransport::new(Arc::clone(node), map.clone()),
        slow,
        delay: Duration::from_millis(50),
    };
    ReplicatedObjects::new(repo, transport, map, Config::default())
}

/// `count` objects of 4 KiB, numbered from `from`.
fn objects(from: u64, count: u64) -> Vec<(Hash, Vec<u8>)> {
    (from..from + count)
        .map(|n| {
            let mut bytes = n.to_le_bytes().repeat(512);
            bytes.truncate(4096);
            (ObjectType::Content.hash(&bytes), bytes)
        })
        .collect()
}

/// The time of each put of `objects`, one after the other, sorted.
async fn puts(store: &Store, objects: &[(Hash, Vec<u8>)]) -> Vec<Duration> {
    let mut times = Vec::new();
    for (id, bytes) in objects {
        let start = Instant::now();
        store
            .put(ObjectType::Content, *id, bytes.clone())
            .await
            .unwrap();
        times.push(start.elapsed());
    }
    times.sort_unstable();
    times
}

/// The time of each get of `objects`, one after the other, sorted.
async fn gets(store: &Store, objects: &[(Hash, Vec<u8>)]) -> Vec<Duration> {
    let mut times = Vec::new();
    for (id, _) in objects {
        let start = Instant::now();
        assert!(store.get(*id).await.unwrap().is_some());
        times.push(start.elapsed());
    }
    times.sort_unstable();
    times
}

/// The time of the puts of `objects` all at once.
async fn batch(store: &Store, objects: &[(Hash, Vec<u8>)]) -> Duration {
    let start = Instant::now();
    let all = objects
        .iter()
        .map(|(id, bytes)| store.put(ObjectType::Content, *id, bytes.clone()));
    for put in futures_util::future::join_all(all).await {
        put.unwrap();
    }
    start.elapsed()
}

/// One run of the calls over the store programs: put p50, p99; a batch; get p50, p99; and
/// the gets whose first owner is 50 ms late, p50, p99.
async fn calls_once(node: &Arc<Node<RealEnv>>, run: u64) -> Vec<Duration> {
    let repo = RepoKey::from_bytes([7; 16]);
    let plain = store(node, repo, None);
    let mine = objects(run * 10_000_000, 200);
    let put = puts(&plain, &mine).await;
    let many = batch(&plain, &objects(run * 10_000_000 + 1_000_000, 1000)).await;
    let get = gets(&plain, &mine).await;
    let slow = node.store_map().current().stores().next().unwrap().node;
    let placement = Placement::new(&node.store_map().current());
    let first: Vec<(Hash, Vec<u8>)> = mine
        .iter()
        .filter(|(id, _)| placement.order(&repo, Key::Object(*id))[0] == slow)
        .cloned()
        .collect();
    let slowed = store(node, repo, Some(slow));
    // Its first reads learn that the owner is late; the rest go around it.
    gets(&slowed, &first).await;
    let late = gets(&slowed, &first).await;
    vec![
        quantile(&put, 0.5),
        quantile(&put, 0.99),
        many,
        quantile(&get, 0.5),
        quantile(&get, 0.99),
        quantile(&late, 0.5),
        quantile(&late, 0.99),
    ]
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn calls_over_three_store_programs() {
    let scratch = Scratch::new();
    let (programs, at) = Programs::with(&scratch, 3);
    let runtime = runtime();
    let (node, _follow) = runtime.block_on(observer(&scratch, &programs, &at));
    runtime.block_on(placed(&node, 3, &programs));
    runtime.block_on(calls_once(&node, 1_000));
    let figures: Vec<Vec<Duration>> = (0..runs())
        .map(|run| runtime.block_on(calls_once(&node, run as u64)))
        .collect();
    let m = medians(&figures);
    println!("put 4 KiB: p50 {:?}, p99 {:?}", m[0], m[1]);
    println!("1,000 puts at once: {:?}", m[2]);
    println!("get 4 KiB: p50 {:?}, p99 {:?}", m[3], m[4]);
    println!(
        "get 4 KiB, first owner 50 ms late: p50 {:?}, p99 {:?}",
        m[5], m[6]
    );
}

/// A token of the folder `dir`, for every repository.
fn token(runtime: &tokio::runtime::Runtime, dir: &std::path::Path) -> Token {
    let env = RealEnv::new();
    let minted = tokens::mint(
        &env,
        dir,
        "speed",
        &Repos::All,
        Op::Admin,
        Duration::from_hours(1),
    );
    runtime.block_on(minted).unwrap()
}

/// Commits `files` files of 1 KiB on `base` in a workspace of its own and lands it: the
/// time of the commit (contents and changeset) and of the land.
async fn commit_and_land(
    repo: &RemoteClient,
    base: ChangesetId,
    run: usize,
    files: usize,
) -> (Duration, Duration) {
    let start = Instant::now();
    let workspace = WorkspaceName::new(format!("speed-{run}")).unwrap();
    let info = repo
        .make_workspace(&workspace, Some(base), None)
        .await
        .unwrap();
    let written: Vec<(String, Vec<u8>)> = (0..files)
        .map(|f| {
            (
                format!("r{run}/f{f}"),
                format!("{run} {f}\n").repeat(100).into_bytes(),
            )
        })
        .collect();
    let contents = written.iter().map(|(_, bytes)| bytes.clone()).collect();
    repo.put_contents(contents).await.unwrap();
    let pairs: Vec<(&str, &[u8])> = written
        .iter()
        .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
        .collect();
    let encoded = common::changeset_of(&[base], &pairs, 1);
    let made = repo
        .create_changesets(&workspace, vec![encoded], info.version)
        .await
        .unwrap();
    let committed = start.elapsed();
    let request = LandRequest {
        workspace,
        expected: made.version,
        onto: main_ref(),
        squash: false,
        message: None,
        agent: None,
    };
    let start = Instant::now();
    repo.land(request).await.unwrap();
    (committed, start.elapsed())
}

/// The medians of the commits of `files` files and of their lands through `repo`.
fn commits(runtime: &tokio::runtime::Runtime, repo: &RemoteClient, files: usize) -> Vec<Duration> {
    let base = runtime.block_on(first_head(repo));
    runtime.block_on(commit_and_land(repo, base, 1_000, files));
    let figures: Vec<Vec<Duration>> = (0..runs())
        .map(|run| {
            let (commit, land) = runtime.block_on(commit_and_land(repo, base, run, files));
            vec![commit, land, commit + land]
        })
        .collect();
    medians(&figures)
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_commit_and_land_over_three_store_programs_against_one_server() {
    let runtime = runtime();
    let scratch = Scratch::new();
    let (programs, at) = Programs::with(&scratch, 3);
    let (node, _follow) = runtime.block_on(observer(&scratch, &programs, &at));
    runtime.block_on(placed(&node, 3, &programs));
    let a = programs.dirs[0].clone();
    let repo = client(listen_port(&a), &token(&runtime, &a));
    let over = commits(&runtime, &repo, 100);
    drop(programs);
    let alone = Scratch::new();
    let dir = alone.dir.join("alone");
    let dir_arg = dir.to_str().unwrap();
    let made = urdd(&[
        "init",
        dir_arg,
        "--listen",
        "127.0.0.1:0",
        "--admin",
        "127.0.0.1:0",
    ]);
    assert!(made.status.success(), "{made:?}");
    let created = urdd(&["repo", "create", "mono", "--dir", dir_arg]);
    assert!(created.status.success(), "{created:?}");
    let log = alone.dir.join("alone.log");
    let mut server = serve_logged(&dir, &[], &log);
    wait_serving(&dir, &mut server);
    let repo = client(listen_port(&dir), &token(&runtime, &dir));
    let one = commits(&runtime, &repo, 100);
    server.kill().ok();
    server.wait().ok();
    println!("commit of 100 files, land, both: over three store programs {over:?}");
    println!("commit of 100 files, land, both: one server alone {one:?}");
    println!(
        "ratio of both: {:.2}",
        over[2].as_secs_f64() / one[2].as_secs_f64()
    );
}

/// Waits until the server of `dir` says it serves its repositories.
fn wait_serving(dir: &std::path::Path, server: &mut std::process::Child) {
    for _ in 0..3000 {
        assert!(server.try_wait().unwrap().is_none(), "the server ended");
        let text = common::read_file(&dir.join("serving")).unwrap_or_default();
        if String::from_utf8_lossy(&text).contains("listen = ") {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the server never served");
}

/// One run of records set one call after the other: `calls` calls of `each` records; the
/// p50 and p99 of a call.
async fn records_once(node: &Arc<Node<RealEnv>>, run: u64, each: usize) -> Vec<Duration> {
    let store = store(node, RepoKey::from_bytes([9; 16]), None);
    let mut times = Vec::new();
    for call in 0..100 {
        let records: Vec<(Vec<u8>, Vec<u8>)> = (0..each)
            .map(|r| {
                let key = format!("k/{run}/{each}/{call}/{r}").into_bytes();
                (key, vec![7; 64])
            })
            .collect();
        let start = Instant::now();
        store.set_records(records).await.unwrap();
        times.push(start.elapsed());
    }
    times.sort_unstable();
    vec![quantile(&times, 0.5), quantile(&times, 0.99)]
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn records_over_five_store_programs() {
    let runtime = runtime();
    let scratch = Scratch::new();
    let (programs, at) = Programs::with(&scratch, 5);
    let (node, _follow) = runtime.block_on(observer(&scratch, &programs, &at));
    runtime.block_on(placed(&node, 5, &programs));
    for each in [1, 8, 64] {
        let figures: Vec<Vec<Duration>> = (0..runs())
            .map(|run| runtime.block_on(records_once(&node, run as u64, each)))
            .collect();
        let m = medians(&figures);
        println!("a call of {each} records: p50 {:?}, p99 {:?}", m[0], m[1]);
    }
    let a = programs.dirs[0].clone();
    let repo = client(listen_port(&a), &token(&runtime, &a));
    let lands = commits(&runtime, &repo, 1);
    println!("commit of 1 file, land, both, over five store programs: {lands:?}");
}
