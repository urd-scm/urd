//! The metadata of a cluster between three programs: `urdd cluster init` on one folder,
//! `urdd serve --join --roles meta` on two others, and `urdd cluster status` shows every
//! node a voter of the directory. The leader of a repository's group, killed under a load
//! of conditional writes, is followed by another within the election's time; the history
//! of the load is linearizable, and nothing acknowledged is lost. A node removed is refused
//! at once by every node, and refuses to start again under its number.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "these tests run the program, signal it by the id of the process they started, \
              and time what follows"
)]

use crate::cluster_process::{Said, made, node_of, urdd};
use crate::common::{self, Scratch};
use crate::meta::{group_made, joined, runtime, status_at};

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use urd_env::RealEnv;
use urd_meta::{Cond, MetaBackend as _, Outcome, Txn, Write};
use urd_raft::check::{self, Call, Op, Verdict};
use urdd::cluster::{Node, pb};
use urdd::meta::RemoteMeta;

/// The longest time an election waits, in milliseconds: the default timers'.
const ELECTION_MAX: u64 = 300;

/// The program serving the folder `dir`, with `more` arguments, its log written to the file
/// `log`: a pipe that no one reads while the server runs would fill, and hold the server
/// at its next line of log.
#[allow(
    clippy::disallowed_types,
    reason = "the log of a program this test runs, beside its data folder"
)]
fn serve_logged(dir: &Path, more: &[&str], log: &Path) -> Child {
    let file = std::fs::File::create(log).unwrap();
    Command::new(env!("CARGO_BIN_EXE_urdd"))
        .arg("serve")
        .arg(dir)
        .args(more)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(file))
        .spawn()
        .unwrap()
}

/// What the program wrote in the log `log`.
fn log_of(log: &Path) -> String {
    String::from_utf8_lossy(&common::read_file(log).unwrap_or_default()).into_owned()
}

/// The cluster address of the server of `dir`, once it says it serves; its log is `log`.
fn address_of(dir: &Path, server: &mut Child, log: &Path) -> String {
    for _ in 0..3000 {
        if let Some(status) = server.try_wait().unwrap() {
            panic!(
                "the server ended before it served: {status}: {}",
                log_of(log)
            );
        }
        if let Ok(text) = common::read_file(&dir.join("serving")) {
            let text = String::from_utf8(text).unwrap();
            if let Some(at) = text
                .lines()
                .find_map(|line| line.strip_prefix("cluster = "))
            {
                return at.trim_matches('"').to_owned();
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "the server never said it served its cluster: {}",
        log_of(log)
    );
}

/// Three servers of a cluster, each with the role `meta`, on the loopback.
pub(crate) struct Three {
    pub(crate) dirs: Vec<PathBuf>,
    servers: Vec<Option<Child>>,
    logs: Vec<PathBuf>,
    pub(crate) addresses: Vec<String>,
    pub(crate) nodes: Vec<String>,
    said: Said,
}

impl Three {
    /// `urdd cluster init` on the first folder, served; two others joined with
    /// `urdd serve --join --roles meta`; once every node is a voter of the directory.
    pub(crate) fn start(scratch: &Scratch) -> Self {
        let mut said = Said::default();
        let a = made(scratch, "a");
        let init = said.urdd(&["cluster", "init", "--dir", a.to_str().unwrap()]);
        assert!(init.status.success(), "{init:?}");
        let log = scratch.dir.join("a.log");
        let mut server = serve_logged(&a, &[], &log);
        let at_a = address_of(&a, &mut server, &log);
        let mut three = Self {
            dirs: vec![a.clone()],
            servers: vec![Some(server)],
            logs: vec![log],
            addresses: vec![at_a.clone()],
            nodes: Vec::new(),
            said,
        };
        for name in ["b", "c"] {
            let minted = urdd(&[
                "cluster",
                "join-token",
                "--roles",
                "meta",
                "--dir",
                a.to_str().unwrap(),
            ]);
            assert!(minted.status.success(), "{minted:?}");
            let file = scratch.dir.join(format!("{name}.token"));
            common::write_file(&file, &minted.stdout);
            let dir = made(scratch, name);
            let log = scratch.dir.join(format!("{name}.log"));
            let mut server = serve_logged(
                &dir,
                &[
                    "--join",
                    &at_a,
                    "--token-file",
                    file.to_str().unwrap(),
                    "--roles",
                    "meta",
                ],
                &log,
            );
            three.addresses.push(address_of(&dir, &mut server, &log));
            three.logs.push(log);
            three.dirs.push(dir);
            three.servers.push(Some(server));
        }
        for n in 0..3 {
            let dir = three.dirs[n].clone();
            let node = node_of(&mut three.said, &dir);
            three.nodes.push(node);
        }
        three.wait_for_voters();
        three
    }

    /// Waits until `urdd cluster status` on the first folder shows the three nodes voters
    /// of the directory.
    fn wait_for_voters(&mut self) {
        let a = self.dirs[0].to_str().unwrap().to_owned();
        let mut last = String::new();
        for _ in 0..300 {
            let shown = self.said.urdd(&["cluster", "status", "--dir", &a]);
            last = String::from_utf8_lossy(&shown.stdout).into_owned();
            let voters = last
                .lines()
                .find(|line| line.starts_with("group 0 directory "))
                .and_then(|line| line.split("voters [").nth(1))
                .and_then(|rest| rest.split(']').next())
                .map(|voters| voters.split_whitespace().count());
            if shown.status.success() && voters == Some(3) && !last.contains("leader none") {
                assert_eq!(
                    last.lines().filter(|l| l.starts_with("member ")).count(),
                    3,
                    "{last}"
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("the three nodes never were voters of the directory: {last}");
    }

    /// Stops the server `n` with SIGSTOP, as a machine cut off would seem, if `stopped`;
    /// lets it go on with SIGCONT if not.
    pub(crate) fn pause(&self, n: usize, stopped: bool) {
        let pid = self.servers[n].as_ref().unwrap().id().to_string();
        let signal = if stopped { "-STOP" } else { "-CONT" };
        assert!(
            Command::new("kill")
                .args([signal, &pid])
                .status()
                .unwrap()
                .success()
        );
    }

    /// Kills the server `n` with SIGKILL, as a crash would.
    pub(crate) fn kill(&mut self, n: usize) {
        let mut child = self.servers[n].take().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// Stops every server still running with SIGTERM, and gives their logs.
    pub(crate) fn stop(mut self) -> Vec<String> {
        for child in self.servers.iter_mut().filter_map(Option::take) {
            let pid = child.id().to_string();
            assert!(
                Command::new("kill")
                    .args(["-TERM", &pid])
                    .status()
                    .unwrap()
                    .success()
            );
            child.wait_with_output().unwrap();
        }
        self.logs.iter().map(|log| log_of(log)).collect()
    }
}

impl Drop for Three {
    fn drop(&mut self) {
        for child in self.servers.iter_mut().filter_map(Option::take) {
            let mut child = child;
            // A server stopped by SIGSTOP dies of SIGKILL all the same.
            child.kill().ok();
            child.wait().ok();
        }
    }
}

#[test]
fn three_programs_form_a_cluster_whose_status_shows_them_all() {
    let scratch = Scratch::new();
    let mut three = Three::start(&scratch);
    let a = three.dirs[0].to_str().unwrap().to_owned();
    let shown = three.said.urdd(&["cluster", "status", "--dir", &a]);
    let text = String::from_utf8_lossy(&shown.stdout).into_owned();
    for (node, address) in three.nodes.iter().zip(&three.addresses) {
        assert!(
            text.contains(&format!("member {node} {address} ")),
            "{text}"
        );
    }
    // Each folder joined under a node of its own, drawn at its join.
    assert_eq!(
        three
            .nodes
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3
    );
    // A server with repositories joins no other cluster.
    let d = made(&scratch, "d");
    let created = urdd(&["repo", "create", "kept", "--dir", d.to_str().unwrap()]);
    assert!(created.status.success(), "{created:?}");
    let minted = urdd(&["cluster", "join-token", "--roles", "meta", "--dir", &a]);
    let file = scratch.dir.join("d.token");
    common::write_file(&file, &minted.stdout);
    let refused = three.said.urdd(&[
        "cluster",
        "join",
        &three.addresses[0],
        "--token-file",
        file.to_str().unwrap(),
        "--dir",
        d.to_str().unwrap(),
    ]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("empty data folder"),
        "{refused:?}"
    );
    three.stop();
}

/// What one worker of the load did.
struct Worked {
    calls: Vec<Call>,
    /// When each write it made was answered committed, since the start.
    committed: Vec<Duration>,
}

/// A worker of the load: until `stop`, reads a key of `keys` and writes it conditionally
/// on what it read, each write a value of its own, through a client of its own.
async fn worker(
    remote: RemoteMeta<RealEnv>,
    n: u64,
    keys: u64,
    start: Instant,
    stop: Arc<AtomicBool>,
) -> Worked {
    let mut worked = Worked {
        calls: Vec::new(),
        committed: Vec::new(),
    };
    let mut count = 0_u64;
    while !stop.load(Ordering::SeqCst) {
        count += 1;
        let key = (n * 7 + count) % keys;
        let name = format!("k{key}").into_bytes();
        let invoked = start.elapsed();
        let Ok(read) = remote.get(&name).await else {
            continue;
        };
        let expected = read.value.as_ref().map(|entry| value_of(&entry.value));
        worked.calls.push(Call {
            key,
            op: Op::Read(expected),
            invoked,
            answered: Some(start.elapsed()),
        });
        let new = (n + 1) << 32 | count;
        let condition = match &read.value {
            Some(entry) => Cond::VersionEq(name.clone(), entry.version),
            None => Cond::Absent(name.clone()),
        };
        let txn = Txn::new(
            vec![condition],
            vec![Write::Put(name, new.to_le_bytes().to_vec())],
        );
        let invoked = start.elapsed();
        let (done, answered) = match remote.txn(txn).await {
            Ok(Outcome::Committed { .. }) => (true, Some(start.elapsed())),
            Ok(Outcome::Conflict { .. }) => (false, Some(start.elapsed())),
            Err(_) => (false, None),
        };
        if done {
            worked.committed.push(answered.unwrap());
        }
        worked.calls.push(Call {
            key,
            op: Op::Cas {
                expected,
                new,
                done,
            },
            invoked,
            answered,
        });
    }
    worked
}

/// The value a write of the load wrote.
fn value_of(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes.try_into().unwrap())
}

/// The node that leads the group `group`, as the first of `addresses` that answers says.
async fn leader_of(client: &Node<RealEnv>, addresses: &[&String], group: u64) -> Option<String> {
    for address in addresses {
        if let Some(status) = status_at(client, address, group).await
            && !status.leader.is_empty()
        {
            return Some(status.leader);
        }
    }
    None
}

/// The node of a client of role `api`, joined to the cluster of `three`.
fn client_of(
    runtime: &tokio::runtime::Runtime,
    scratch: &Scratch,
    three: &Three,
) -> Arc<Node<RealEnv>> {
    runtime.block_on(async {
        let client = joined(
            scratch,
            (&three.dirs[0], &three.addresses[0]),
            "client",
            "api",
        )
        .await;
        Arc::new(
            Node::open(RealEnv::new(), &client, urd_ca::NODE_LIFETIME)
                .await
                .unwrap(),
        )
    })
}

/// How long after `killed` a node of `survivors` names a leader of `group` other than
/// `leader`, the time measured from `start`.
async fn elected(
    client: &Node<RealEnv>,
    survivors: &[&String],
    (group, leader): (u64, &str),
    (start, killed): (Instant, Duration),
) -> Duration {
    loop {
        let since = start.elapsed().saturating_sub(killed);
        if let Some(new) = leader_of(client, survivors, group).await
            && new != leader
        {
            return since;
        }
        assert!(since < Duration::from_secs(10), "no new leader");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// What each key of `keys` holds at the end, read through a new client of `group`, as
/// calls of the history timed from `start`.
async fn final_reads(
    client: &Arc<Node<RealEnv>>,
    seeds: &[String],
    group: u64,
    (keys, start): (u64, Instant),
) -> Vec<Call> {
    let remote = RemoteMeta::connect(Arc::clone(client), seeds, group)
        .await
        .unwrap();
    let mut calls = Vec::new();
    for key in 0..keys {
        let invoked = start.elapsed();
        let read = remote.get(format!("k{key}").as_bytes()).await.unwrap();
        calls.push(Call {
            key,
            op: Op::Read(read.value.as_ref().map(|entry| value_of(&entry.value))),
            invoked,
            answered: Some(start.elapsed()),
        });
    }
    calls
}

#[test]
fn the_leader_killed_under_conditional_writes_loses_nothing_acknowledged() {
    const WORKERS: u64 = 8;
    const KEYS: u64 = 8;
    let scratch = Scratch::new();
    let mut three = Three::start(&scratch);
    let runtime = runtime();
    let client = client_of(&runtime, &scratch, &three);
    let seeds = three.addresses.clone();
    let group = runtime.block_on(group_made(&client, &seeds, "load", 3));
    let start = Instant::now();
    let stop = Arc::new(AtomicBool::new(false));
    let workers: Vec<_> = (0..WORKERS)
        .map(|n| {
            let remote = runtime
                .block_on(RemoteMeta::connect(Arc::clone(&client), &seeds, group))
                .unwrap();
            runtime.spawn(worker(remote, n, KEYS, start, Arc::clone(&stop)))
        })
        .collect();
    std::thread::sleep(Duration::from_millis(1500));
    let leader = runtime
        .block_on(leader_of(&client, &seeds.iter().collect::<Vec<_>>(), group))
        .unwrap();
    let dead = three.nodes.iter().position(|node| *node == leader).unwrap();
    three.kill(dead);
    let killed = start.elapsed();
    let survivors: Vec<&String> = (0..3).filter(|n| *n != dead).map(|n| &seeds[n]).collect();
    let elected = runtime.block_on(elected(
        &client,
        &survivors,
        (group, &leader),
        (start, killed),
    ));
    std::thread::sleep(Duration::from_millis(2500));
    stop.store(true, Ordering::SeqCst);
    let (mut calls, mut committed) = (Vec::new(), Vec::new());
    for worked in workers {
        let worked = runtime.block_on(worked).unwrap();
        calls.extend(worked.calls);
        committed.extend(worked.committed);
    }
    // Every write acknowledged is in the history the checker explains, with what each key
    // holds at the end.
    calls.extend(runtime.block_on(final_reads(&client, &seeds, group, (KEYS, start))));
    // The first write answered committed after the kill.
    let resumed = committed
        .iter()
        .filter_map(|at| at.checked_sub(killed))
        .min()
        .unwrap();
    let writes = calls
        .iter()
        .filter(|call| matches!(call.op, Op::Cas { done: true, .. }))
        .count();
    let unknown = calls.iter().filter(|call| call.answered.is_none()).count();
    eprintln!(
        "after the kill, a new leader in {elected:?}, a write committed again in {resumed:?}; {} \
         calls, {writes} writes committed, {unknown} unknown",
        calls.len()
    );
    assert_eq!(check::check(&calls), Verdict::Linearizable);
    assert!(
        elected < Duration::from_millis(ELECTION_MAX + 700),
        "a new leader only {elected:?} after the kill"
    );
    assert!(
        resumed < Duration::from_secs(2),
        "writes resumed only {resumed:?} after the kill"
    );
    three.stop();
}

/// Whether the node of the folder `dir`, as its certificate makes it, greets the node at
/// `address`.
async fn greets(dir: &Path, address: &str) -> bool {
    let node = Node::open(RealEnv::new(), dir, urd_ca::NODE_LIFETIME)
        .await
        .unwrap();
    let Ok(client) = node.client(address, None) else {
        return false;
    };
    tokio::time::timeout(
        Duration::from_secs(5),
        client.hello(pb::HelloRequest::default()),
    )
    .await
    .is_ok_and(|answer| answer.is_ok())
}

#[test]
fn a_removed_node_is_refused_at_once_by_every_node_and_never_starts_again() {
    let scratch = Scratch::new();
    let mut three = Three::start(&scratch);
    let runtime = runtime();
    let c = three.dirs[2].clone();
    assert!(runtime.block_on(greets(&c, &three.addresses[1])));
    let a = three.dirs[0].to_str().unwrap().to_owned();
    let node_c = three.nodes[2].clone();
    let removed = three
        .said
        .urdd(&["cluster", "remove-node", &node_c, "--dir", &a]);
    assert!(removed.status.success(), "{removed:?}");
    let since = Instant::now();
    // The node of the authority at once; the other node within its directory's
    // replication, far sooner than any list of its folder is read again.
    for address in &three.addresses[..2] {
        while runtime.block_on(greets(&c, address)) {
            assert!(
                since.elapsed() < Duration::from_secs(1),
                "{address} still greets the removed node after {:?}",
                since.elapsed()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    // Stopped, it refuses to start again under its number.
    three.kill(2);
    let log = scratch.dir.join("c-again.log");
    let mut again = serve_logged(&c, &[], &log);
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = again.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            again.kill().ok();
            panic!("the removed node started again");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let log = log_of(&log);
    assert!(!status.success(), "{log}");
    assert!(log.contains("left the cluster"), "{log}");
    assert!(
        log.contains("new number, with an empty data folder"),
        "{log}"
    );
    three.stop();
}
