//! The store of objects between programs: `urdd cluster init --roles meta,api` on one
//! folder, which serves the repositories with `[objects] replicated = true`, and three
//! programs joined with `--roles store`. Through the first, a repository is made, written
//! and landed onto, then read back whole, as a clone reads it. A store program killed
//! under that load loses nothing acknowledged; once it is back, no node holds a hint and
//! the rounds bring every store node to hold the same.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "these tests run the program, kill it by the id of the process they started, \
              and remove what it wrote when it served"
)]

use crate::cluster_process::{Said, made, urdd};
use crate::common::{self, Scratch};
use crate::meta::runtime;
use crate::meta_process::{address_of, log_of, serve_logged};

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use urd_auth::{Op, Repos, Token};
use urd_engine::{Error, LandRequest, RefName, RefRules, Refusal, RepoApi as _, WorkspaceName};
use urd_env::RealEnv;
use urd_replica::{ClusterMap as _, NodeId, Request, Response, Transport as _};
use urd_rpc::RemoteClient;
use urd_types::id::ChangesetId;
use urd_types::object::ObjectType;
use urd_types::path::RepoPath;
use urd_types::tree::Entry;
use urdd::cluster::Node;
use urdd::store::LinkTransport;
use urdd::tokens;

/// The clients of the load, each landing one file after the other.
const CLIENTS: usize = 6;

/// How often the store programs compare what they hold with each peer, in seconds.
const ROUNDS_SECS: &str = "2";

/// The programs: the first serves the directory and the repositories, the others are store
/// nodes.
pub(crate) struct Programs {
    pub(crate) dirs: Vec<PathBuf>,
    servers: Vec<Option<Child>>,
    logs: Vec<PathBuf>,
    said: Said,
}

impl Programs {
    /// `urdd cluster init --roles meta,api` on the first folder, with its objects on the
    /// store nodes and the repository `mono`, served; three folders joined as store nodes.
    fn start(scratch: &Scratch) -> (Self, String) {
        Self::with(scratch, 3)
    }

    /// The same, with `stores` store nodes.
    pub(crate) fn with(scratch: &Scratch, stores: usize) -> (Self, String) {
        let mut said = Said::default();
        let a = made(scratch, "a");
        let a_arg = a.to_str().unwrap().to_owned();
        let init = said.urdd(&["cluster", "init", "--roles", "meta,api", "--dir", &a_arg]);
        assert!(init.status.success(), "{init:?}");
        set(&a, "replicated = false", "replicated = true");
        let created = said.urdd(&["repo", "create", "mono", "--dir", &a_arg]);
        assert!(created.status.success(), "{created:?}");
        let log = scratch.dir.join("a.log");
        let mut server = serve_logged(&a, &[], &log);
        let at = address_of(&a, &mut server, &log);
        let mut programs = Self {
            dirs: vec![a],
            servers: vec![Some(server)],
            logs: vec![log],
            said,
        };
        for n in 0..stores {
            programs.join(scratch, &at, &format!("s{n}"), "store");
        }
        (programs, at)
    }

    /// Joins a folder `name` with the roles `roles` to the cluster at `at`, and serves it.
    fn join(&mut self, scratch: &Scratch, at: &str, name: &str, roles: &str) {
        let a = self.dirs[0].to_str().unwrap().to_owned();
        let minted = urdd(&["cluster", "join-token", "--roles", roles, "--dir", &a]);
        assert!(minted.status.success(), "{minted:?}");
        let file = scratch.dir.join(format!("{name}.token"));
        common::write_file(&file, &minted.stdout);
        let dir = made(scratch, name);
        set(
            &dir,
            "rounds_secs = 600",
            &format!("rounds_secs = {ROUNDS_SECS}"),
        );
        let log = scratch.dir.join(format!("{name}.log"));
        let token = file.to_str().unwrap();
        let more = ["--join", at, "--token-file", token, "--roles", roles];
        let mut server = serve_logged(&dir, &more, &log);
        address_of(&dir, &mut server, &log);
        self.dirs.push(dir);
        self.servers.push(Some(server));
        self.logs.push(log);
    }

    /// Kills the program `n` with SIGKILL, as a crash would.
    fn kill(&mut self, n: usize) {
        let mut child = self.servers[n].take().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// Serves the folder of the program `n` again, once it says it serves.
    fn restart(&mut self, n: usize) {
        // What the program wrote when it served before.
        std::fs::remove_file(self.dirs[n].join("serving")).ok();
        let log = self.logs[n].with_extension(format!("{}.log", self.logs.len()));
        let mut server = serve_logged(&self.dirs[n], &[], &log);
        address_of(&self.dirs[n], &mut server, &log);
        self.servers[n] = Some(server);
        self.logs.push(log);
    }

    /// The logs of every program, for a failure's message.
    pub(crate) fn logs(&self) -> String {
        use std::fmt::Write as _;
        let mut all = String::new();
        for log in &self.logs {
            let _ = write!(all, "== {}\n{}", log.display(), log_of(log));
        }
        all
    }
}

impl Drop for Programs {
    fn drop(&mut self) {
        for child in self.servers.iter_mut().filter_map(Option::take) {
            let mut child = child;
            child.kill().ok();
            child.wait().ok();
        }
    }
}

/// Replaces `from` with `to` in the configuration of the folder `dir`.
fn set(dir: &Path, from: &str, to: &str) {
    let file = dir.join("urdd.toml");
    let text = String::from_utf8(common::read_file(&file).unwrap()).unwrap();
    assert!(text.contains(from), "{text}");
    common::write_file(&file, text.replace(from, to).as_bytes());
}

/// The port of the repositories of the server of `dir`, as it wrote it.
pub(crate) fn listen_port(dir: &Path) -> u16 {
    let text = String::from_utf8(common::read_file(&dir.join("serving")).unwrap()).unwrap();
    text.lines()
        .find_map(|line| line.strip_prefix("listen = "))
        .and_then(|value| value.trim_matches('"').rsplit(':').next())
        .and_then(|port| port.parse().ok())
        .unwrap()
}

/// A node of role `api` of the cluster at `at`, in this process, that follows the
/// directory: what the test asks the store nodes through.
pub(crate) async fn observer(
    scratch: &Scratch,
    programs: &Programs,
    at: &str,
) -> (Arc<Node<RealEnv>>, tokio::task::JoinHandle<()>) {
    let a = programs.dirs[0].to_str().unwrap().to_owned();
    let minted = urdd(&["cluster", "join-token", "--roles", "api", "--dir", &a]);
    assert!(minted.status.success(), "{minted:?}");
    let file = scratch.dir.join("observer.token");
    common::write_file(&file, &minted.stdout);
    let dir = made(scratch, "observer");
    let joined = urdd(&[
        "cluster",
        "join",
        at,
        "--token-file",
        file.to_str().unwrap(),
        "--dir",
        dir.to_str().unwrap(),
    ]);
    assert!(joined.status.success(), "{joined:?}");
    let node = Arc::new(
        Node::open(RealEnv::new(), &dir, urd_ca::NODE_LIFETIME)
            .await
            .unwrap(),
    );
    let follow = tokio::spawn(urdd::store::follow(Arc::clone(&node)));
    (node, follow)
}

/// Waits until the observer sees `stores` store nodes in the placement, none moving, and
/// the cluster's secret.
pub(crate) async fn placed(node: &Node<RealEnv>, stores: usize, programs: &Programs) {
    let map = node.store_map();
    for _ in 0..1200 {
        let now = map.current();
        if map.secret().is_some() && now.stores().count() == stores && now.before.is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never placed: {:?}\n{}", map.current(), programs.logs());
}

/// A client of the repository `mono` on `port`.
pub(crate) fn client(port: u16, token: &Token) -> RemoteClient {
    RemoteClient::new(&RealEnv::new(), &format!("http://127.0.0.1:{port}/mono"))
        .unwrap()
        .with_token(token)
}

pub(crate) fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// Makes the first head of `main`: a file `README`.
pub(crate) async fn first_head(repo: &RemoteClient) -> ChangesetId {
    let readme = b"the store between programs\n".to_vec();
    repo.put_contents(vec![readme.clone()]).await.unwrap();
    let bytes = common::changeset_of(&[], &[("README", &readme)], 0);
    let base = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
    let default = WorkspaceName::default_workspace();
    let version = repo.workspace(&default).await.unwrap().unwrap().version;
    repo.create_changesets(&default, vec![bytes], version)
        .await
        .unwrap();
    repo.make_ref(&main_ref(), base, RefRules::default())
        .await
        .unwrap();
    base
}

/// Whether `error` says the call may be sent again.
fn again(error: &Error) -> bool {
    matches!(
        error,
        Error::Refused(Refusal::ChangedDuringCall | Refusal::Land(_))
            | Error::Failed(_)
            | Error::Transport(_)
    )
}

/// Runs `call` until it answers, or gives up after a minute of failures that may pass.
async fn until_done<T, F, Fut>(mut call: F) -> Result<T, Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, Error>>,
{
    let mut tries = 0;
    loop {
        match call().await {
            Err(error) if again(&error) && tries < 600 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            other => return other,
        }
    }
}

/// Client `one`: until `stop`, lands a file of its own onto `main`, one after the other.
/// Gives each file it landed, with its bytes.
async fn lands(
    repo: RemoteClient,
    one: usize,
    base: ChangesetId,
    stop: Arc<AtomicBool>,
) -> Vec<(String, Vec<u8>)> {
    let mut landed = Vec::new();
    let mut n = 0;
    while !stop.load(Ordering::SeqCst) {
        n += 1;
        let workspace = WorkspaceName::new(format!("w{one}-{n}")).unwrap();
        let Ok(info) = until_done(|| repo.make_workspace(&workspace, Some(base), None)).await
        else {
            continue;
        };
        let path = format!("c{one}/{n}");
        let bytes = format!("{one} {n}\n").repeat(1 + n % 50).into_bytes();
        if until_done(|| repo.put_contents(vec![bytes.clone()]))
            .await
            .is_err()
        {
            continue;
        }
        let encoded = common::changeset_of(&[base], &[(&path, &bytes)], 1);
        let made =
            until_done(|| repo.create_changesets(&workspace, vec![encoded.clone()], info.version))
                .await;
        let Ok(made) = made else { continue };
        let request = LandRequest {
            workspace,
            expected: made.version,
            onto: main_ref(),
            squash: false,
            message: None,
            agent: None,
        };
        if until_done(|| repo.land(request.clone())).await.is_ok() {
            landed.push((path, bytes));
        }
    }
    landed
}

/// Reads back, through the repository, the head of `main` and every file landed, as a
/// clone does: gives what is missing or other.
async fn read_back(repo: &RemoteClient, landed: &[(String, Vec<u8>)]) -> Vec<String> {
    let head = repo.reference(&main_ref()).await.unwrap().unwrap().head;
    let mut wrong = Vec::new();
    for (path, bytes) in landed {
        let entry = repo.entry(head, &RepoPath::new(path).unwrap()).await;
        let Ok(Some(Entry::File { content, .. })) = entry else {
            wrong.push(format!("{path}: {entry:?}"));
            continue;
        };
        match repo.read_content(content).await {
            Ok(Some(read)) if read == *bytes => {}
            other => wrong.push(format!("{path}: {:?}", other.map(|b| b.map(|b| b.len())))),
        }
    }
    let mut at = Some(head);
    while let Some(id) = at {
        match repo.changesets(&[id]).await {
            Ok(found) => {
                if let Some(changeset) = found.into_iter().next().flatten() {
                    at = changeset.parents.first().copied();
                } else {
                    wrong.push(format!("the changeset {id} is missing"));
                    at = None;
                }
            }
            Err(error) => {
                wrong.push(format!("the changeset {id}: {error}"));
                at = None;
            }
        }
    }
    wrong
}

/// Waits until no store node holds a hint: gives what each held last if they never drain.
async fn hints_drained(transport: &LinkTransport<RealEnv>, nodes: &[NodeId]) -> Option<String> {
    let mut last = BTreeMap::new();
    for _ in 0..600 {
        last.clear();
        for node in nodes {
            let held = match transport.call(*node, Request::Hints).await {
                Ok(Response::Hints(hints)) => hints.iter().map(|(_, n)| n).sum::<u64>(),
                _ => u64::MAX,
            };
            last.insert(*node, held);
        }
        if last.values().all(|&held| held == 0) {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Some(format!("{last:?}"))
}

/// What the store node `node` holds that `peer` owns too, as the roots of its trees.
async fn roots(
    transport: &LinkTransport<RealEnv>,
    (node, peer): (NodeId, NodeId),
    epoch: u64,
) -> Option<Vec<urd_replica::message::SetRoot>> {
    match transport.call(node, Request::Sets { peer, epoch }).await {
        Ok(Response::Sets(mut sets)) => {
            sets.sort_by(|a, b| (a.repo.as_bytes(), &a.set).cmp(&(b.repo.as_bytes(), &b.set)));
            Some(sets)
        }
        _ => None,
    }
}

/// Waits until each two store nodes hold the same of what both own, as rounds bring them
/// to: gives the last difference if they never do.
async fn converged(node: &Node<RealEnv>, transport: &LinkTransport<RealEnv>) -> Option<String> {
    let mut last = String::new();
    for _ in 0..300 {
        let map = node.store_map().current();
        let nodes: Vec<NodeId> = map.stores().map(|m| m.node).collect();
        let mut same = true;
        for (i, x) in nodes.iter().enumerate() {
            for y in &nodes[i + 1..] {
                let (ours, theirs) = (
                    roots(transport, (*x, *y), map.epoch).await,
                    roots(transport, (*y, *x), map.epoch).await,
                );
                if ours.is_none() || ours != theirs {
                    same = false;
                    last = format!("{x} and {y}: {ours:?} against {theirs:?}");
                }
            }
        }
        if same {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Some(last)
}

#[test]
fn a_store_program_killed_under_load_loses_nothing_and_catches_up_once_back() {
    let scratch = Scratch::new();
    let (mut programs, at) = Programs::start(&scratch);
    let a = programs.dirs[0].clone();
    let port = listen_port(&a);
    let runtime = runtime();
    let (observer, _follow) = runtime.block_on(observer(&scratch, &programs, &at));
    runtime.block_on(placed(&observer, 3, &programs));
    let token = runtime
        .block_on(tokens::mint(
            &RealEnv::new(),
            &a,
            "load",
            &Repos::All,
            Op::Admin,
            Duration::from_hours(1),
        ))
        .unwrap();
    let repo = client(port, &token);
    let base = runtime.block_on(first_head(&repo));
    let stop = Arc::new(AtomicBool::new(false));
    let clients: Vec<_> = (0..CLIENTS)
        .map(|one| runtime.spawn(lands(client(port, &token), one, base, Arc::clone(&stop))))
        .collect();
    std::thread::sleep(Duration::from_secs(3));
    // A store program dies under the load, and stays away a while.
    programs.kill(2);
    std::thread::sleep(Duration::from_secs(4));
    programs.restart(2);
    std::thread::sleep(Duration::from_secs(3));
    stop.store(true, Ordering::SeqCst);
    let landed: Vec<(String, Vec<u8>)> = clients
        .into_iter()
        .flat_map(|client| runtime.block_on(client).unwrap())
        .collect();
    assert!(
        landed.len() > CLIENTS * 3,
        "too few lands: {}",
        landed.len()
    );
    let wrong = runtime.block_on(read_back(&repo, &landed));
    assert_eq!(wrong, Vec::<String>::new(), "{}", programs.logs());
    let transport = LinkTransport::new(Arc::clone(&observer), observer.store_map().clone());
    let nodes: Vec<NodeId> = observer
        .store_map()
        .current()
        .stores()
        .map(|m| m.node)
        .collect();
    let drained = runtime.block_on(hints_drained(&transport, &nodes));
    assert_eq!(drained, None, "{}", programs.logs());
    let differ = runtime.block_on(converged(&observer, &transport));
    assert_eq!(differ, None, "{}", programs.logs());
    // Read back again once every node holds all: as a clone would, from any of them.
    for n in 1..=3 {
        programs.kill(n);
        let wrong = runtime.block_on(read_back(&repo, &landed));
        assert_eq!(
            wrong,
            Vec::<String>::new(),
            "with store {n} down: {}",
            programs.logs()
        );
        programs.restart(n);
        runtime.block_on(placed(&observer, 3, &programs));
    }
    let _ = &mut programs.said;
}
