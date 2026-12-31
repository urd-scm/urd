//! What the server costs: the time from its start to its first answer, its memory while
//! idle, and reads of several repositories at once. Run by hand, built for release:
//!
//! ```text
//! cargo test --release -p urdd --test it -- --ignored --nocapture speed:: --skip _speed::
//! ```
//!
//! It prints each measure against its budget: from the start of the program serving ten
//! repositories to its first answer to `/healthz`, under 100 ms; its memory while idle, under
//! 30 MiB; a hundred small reads at once across four repositories on the loopback, each under
//! 5 ms at the 99th percentile. The reads are also timed on a server of `urd-rpc` alone, to
//! show what the server's layers add. And lands of a hundred clients at once onto one ref,
//! at least 300 a second, with the sizes of the batches the server made of them, and the
//! writes and barriers it made for them. And lands that merge a file of a thousand lines by
//! syntax trees: at most 30 ms more than a land with nothing to merge, and the disjoint
//! lands of a hundred clients at least 90% as fast beside ten of them as alone. And, one
//! call at a time, a land of a changeset of 10 files onto a ref 1,000 changesets past its
//! base, and a commit of 10 small files given whole. And the watch of a workspace: from the
//! answer of a commit to its move at a watcher on the same machine, under 5 ms; and a
//! commit's time with a thousand watchers of its workspace, at most 10% more than with none.
//! It measures, and fails only if a call fails: timings on a shared machine vary too much
//! for a verdict.
//!
//! The repositories are made under the system's temporary folder: run it with `TMPDIR` on a
//! disk for durable writes to cost what they cost there.

#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "timings and sizes, for a person to read"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "these tests run the program, and signal it by the id of the process they started"
)]

use crate::common;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use common::{Running, commit, folder_with, raw, read_file, run};
use tokio::time::Instant;
use urd_engine::{
    Base, CommitFiles, Contents, Edit, Engine, LandRequest, RefName, RefRules, RepoApi,
    WorkspaceName,
};
use urd_env::{Env, Fs, Listener, Net, RealEnv};
use urd_local::{Local, Options as LocalOptions};
use urd_meta::MetaBackend as _;
use urd_rpc::{RemoteClient, WorkspaceEvent};
use urd_types::changeset::{FileChanges, FileKind};
use urd_types::id::ChangesetId;
use urdd::{Config, Limits};

/// The duration at `quantile` of sorted `durations`.
fn at(durations: &[Duration], quantile: f64) -> Duration {
    let index = ((durations.len() - 1) as f64 * quantile).round() as usize;
    durations[index]
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

fn verdict(within: bool) -> &'static str {
    if within { "within" } else { "OVER" }
}

/// The configuration on free ports of the loopback.
fn free_ports() -> Config {
    Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        admin: "127.0.0.1:0".parse().unwrap(),
        ..Config::default()
    }
}

/// The port of the repositories that the server of `dir` wrote, once it wrote it.
fn written_port(dir: &Path) -> Option<u16> {
    let text = String::from_utf8(read_file(&dir.join("serving")).ok()?).ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("listen = "))
        .and_then(|value| value.trim_matches('"').rsplit(':').next())
        .and_then(|port| port.parse().ok())
}

/// Whether the server on `port` answers `/healthz` with 200.
fn healthy(port: u16) -> bool {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(raw(
            port,
            b"GET /healthz HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n",
            Duration::from_secs(5),
        ))
        .starts_with("HTTP/1.1 200")
}

/// Starts the program serving `dir`: the process, the port it serves on, and the time from
/// its start to its first answer.
fn start(dir: &Path) -> (Child, u16, Duration) {
    let begun = std::time::Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_urdd"))
        .args(["serve", dir.to_str().unwrap()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    loop {
        assert!(child.try_wait().unwrap().is_none(), "the server ended");
        if let Some(port) = written_port(dir)
            && healthy(port)
        {
            return (child, port, begun.elapsed());
        }
        assert!(begun.elapsed() < Duration::from_secs(30), "never answered");
        std::thread::sleep(Duration::from_micros(200));
    }
}

/// Stops `child`, a process this test started, with SIGTERM.
fn stop(child: Child) {
    let pid = child.id().to_string();
    Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    let ended = child.wait_with_output().unwrap();
    assert!(ended.status.success(), "{ended:?}");
}

/// The resident memory of the process `pid`, in bytes.
fn resident(pid: u32) -> u64 {
    // The files of /proc say they are empty: read to their end.
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .unwrap();
    line.trim()
        .trim_end_matches("kB")
        .trim()
        .parse::<u64>()
        .unwrap()
        * 1024
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn a_start_and_the_memory_of_an_idle_server() {
    let names: Vec<String> = (0..10).map(|n| format!("repo{n}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let (_scratch, dir) = run(folder_with(&free_ports(), &refs));
    let mut starts = Vec::new();
    for _ in 0..7 {
        let (child, _, took) = start(&dir);
        starts.push(took);
        stop(child);
    }
    starts.sort();
    let (median, most) = (at(&starts, 0.5), starts[starts.len() - 1]);
    println!(
        "start to /healthz, 10 repositories    median {:>7.1} ms   slowest {:>7.1} ms   budget 100 ms: {}",
        millis(median),
        millis(most),
        verdict(median < Duration::from_millis(100))
    );

    let (child, port, _) = start(&dir);
    std::thread::sleep(Duration::from_millis(200));
    let idle = resident(child.id());
    // Each repository opened by a call, then idle again.
    run(async {
        for name in &names {
            let client =
                RemoteClient::new(&RealEnv::new(), &format!("http://127.0.0.1:{port}/{name}"))
                    .unwrap();
            client.has_contents(&[]).await.unwrap();
        }
    });
    std::thread::sleep(Duration::from_millis(200));
    let opened = resident(child.id());
    let mib = |bytes: u64| bytes as f64 / f64::from(1 << 20);
    println!(
        "memory while idle                     started {:>6.1} MiB   10 repositories open {:>6.1} MiB   budget 30 MiB: {}",
        mib(idle),
        mib(opened),
        verdict(opened < 30 << 20)
    );
    stop(child);
}

/// A server of `urd-rpc` alone, without the server's layers, of new repositories named
/// `names` in `dir`, on a free port of the loopback: the port, and what stops it.
async fn bare(dir: &Path, names: &[&str]) -> (u16, tokio::sync::oneshot::Sender<()>) {
    let env = RealEnv::new();
    env.fs().create_dir_all(dir).unwrap();
    let mut repos = BTreeMap::new();
    for name in names {
        let local = Local::init(env.clone(), &dir.join(name), LocalOptions::default())
            .await
            .unwrap();
        let meta = local.meta().clone();
        let (engine, _) = Engine::init(env.clone(), local, meta).await.unwrap();
        repos.insert((*name).to_owned(), Arc::new(engine));
    }
    let router = urd_rpc::router(move |name: &str| repos.get(name).cloned());
    let listener = env.net().bind(0).await.unwrap();
    let port = listener.local_port().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(urd_rpc::serve(listener, router, async move {
        drop(stopped.await);
    }));
    (port, stop)
}

/// Makes a changeset and the ref `main` at it in each repository of `clients`.
async fn fill(clients: &[Arc<RemoteClient>], main: &RefName) {
    for client in clients {
        let (head, _) = commit(&**client, None, 1, "f", b"x\n", 1).await;
        client
            .make_ref(main, head, RefRules::default())
            .await
            .unwrap();
    }
}

/// Reads `main` in `clients`, `at_once` calls at a time, `rounds` times after a warm-up:
/// the duration of each call, sorted.
async fn reads(
    clients: &[Arc<RemoteClient>],
    main: &RefName,
    at_once: usize,
    rounds: usize,
) -> Vec<Duration> {
    let mut durations = Vec::with_capacity(rounds * at_once);
    for round in 0..rounds + 5 {
        let calls: Vec<_> = (0..at_once)
            .map(|n| {
                let (client, main) = (Arc::clone(&clients[n % clients.len()]), main.clone());
                tokio::spawn(async move {
                    let begun = Instant::now();
                    client.reference(&main).await.unwrap().unwrap();
                    begun.elapsed()
                })
            })
            .collect();
        for call in calls {
            let took = call.await.unwrap();
            // The first rounds warm the connections up.
            if round >= 5 {
                durations.push(took);
            }
        }
    }
    durations.sort();
    durations
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn a_hundred_reads_at_once_across_four_repositories() {
    let names = ["a", "b", "c", "d"];
    // The servers on a runtime of their own, as in a process of their own.
    let servers = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let (scratch, dir) = servers.block_on(folder_with(&Config::default(), &names));
    let server = servers.block_on(Running::start(&dir));
    let (bare_port, bare_stop) = servers.block_on(bare(&scratch.dir.join("bare"), &names));
    run(async {
        let env = RealEnv::new();
        let main = RefName::new("main").unwrap();
        let ours: Vec<_> = names
            .iter()
            .map(|name| Arc::new(server.client(name)))
            .collect();
        let theirs: Vec<_> = names
            .iter()
            .map(|name| {
                let url = format!("http://127.0.0.1:{bare_port}/{name}");
                Arc::new(RemoteClient::new(&env, &url).unwrap())
            })
            .collect();
        fill(&ours, &main).await;
        fill(&theirs, &main).await;
        for (what, at_once, rounds) in [
            ("one read at a time", 1, 2000),
            ("100 reads at once", 100, 60),
        ] {
            let bare = reads(&theirs, &main, at_once, rounds).await;
            let through = reads(&ours, &main, at_once, rounds).await;
            let (p50, p99) = (at(&through, 0.5), at(&through, 0.99));
            println!(
                "{what:<20} 4 repositories   p50 {:>6.2} ms   p99 {:>6.2} ms   (urd-rpc alone p50 {:.2} ms, p99 {:.2} ms){}",
                millis(p50),
                millis(p99),
                millis(at(&bare, 0.5)),
                millis(at(&bare, 0.99)),
                if at_once == 100 {
                    format!(
                        "   budget p99 5 ms: {}",
                        verdict(p99 < Duration::from_millis(5))
                    )
                } else {
                    String::new()
                }
            );
        }
    });
    bare_stop.send(()).ok();
    servers.block_on(server.stop());
}

/// How many entries of each number of lands the log of the ref `main` holds, in the
/// repository `mono` of the stopped server of `dir`: the sizes of the batches it landed.
async fn batch_sizes(dir: &Path, main: &RefName) -> BTreeMap<usize, usize> {
    let env = RealEnv::new();
    let name = urdd::RepoName::new("mono").unwrap();
    let store = urdd::folder::repo_dir(dir, &name).join(urdd::folder::STORE_DIR);
    let local = Local::open(env, &store, LocalOptions::default())
        .await
        .unwrap();
    let prefix = urd_engine::state::ref_log_prefix(main);
    let read = local
        .meta()
        .scan(urd_meta::KeyRange::prefix(&prefix), 1_000_000)
        .await
        .unwrap();
    let mut sizes: BTreeMap<usize, usize> = BTreeMap::new();
    for (key, entry) in read.value {
        if let urd_engine::state::RefLogEntry::Land(land) =
            urd_engine::state::RefLogEntry::decode(&key, &entry.value).unwrap()
        {
            *sizes.entry(land.lands.len()).or_default() += 1;
        }
    }
    local.close().await.unwrap();
    sizes
}

/// The clients that land at once.
const LANDERS: usize = 100;

/// The lands each client sends, one after the other.
const LANDS_EACH: usize = 5;

/// What the server's log wrote, for the counts it gives at its stop.
#[derive(Clone, Default)]
struct Written(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Written {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Written {
    /// The log, from now on: what this process logs goes there.
    fn capture() -> Self {
        let written = Self::default();
        let sink = written.clone();
        // Another measure of the same run may have taken the log first.
        let _ = tracing_subscriber::fmt()
            .with_writer(move || sink.clone())
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .try_init();
        written
    }

    /// The number after `key=` on the last line that holds every one of `parts`.
    fn last(&self, parts: &[&str], key: &str) -> Option<u64> {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let line = text
            .lines()
            .rfind(|line| parts.iter().all(|part| line.contains(part)))?
            .to_owned();
        let after = line.split(&format!("{key}=")).nth(1)?;
        after
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse()
            .ok()
    }
}

/// Lands of a hundred clients at once onto one ref, through the server on the loopback: each
/// client lands stacks of one changeset, each writing a file of its own on the ref's first
/// head, so that every land but the first of a batch is rebased and none clashes. The
/// workspaces are made first; the server is then started again, so that what it counts at
/// its stop (its writes and its barriers) is of the lands alone. The lands a second, the
/// time of each land, the sizes of the batches the server landed them in, read from the
/// ref's log once it stopped, and the barriers a second.
#[test]
#[ignore = "a measure, run by hand in release"]
fn lands_of_a_hundred_clients_at_once_onto_one_ref() {
    let written = Written::capture();
    let servers = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let (scratch, dir) = servers.block_on(folder_with(&Config::default(), &["mono"]));
    let server = servers.block_on(Running::start(&dir));
    let main = RefName::new("main").unwrap();
    let requests = run(land_requests(&server, &main));
    servers.block_on(server.stop());
    let server = servers.block_on(Running::start(&dir));
    let (elapsed, mut times) = run(land_at_once(&server, requests));
    servers.block_on(server.stop());
    let barriers = written.last(&["closed", "repo=\"mono\""], "barriers");
    let writes = written.last(&["closed", "repo=\"mono\""], "writes");
    let sizes = run(batch_sizes(&dir, &main));
    drop(scratch);
    times.sort();
    let lands = LANDERS * LANDS_EACH;
    let rate = lands as f64 / elapsed.as_secs_f64();
    let barriers = barriers.map_or_else(
        || "barriers: none counted".to_owned(),
        |barriers| {
            format!(
                "{barriers} barriers for {} writes, {:.0} a second",
                writes.unwrap_or_default(),
                barriers as f64 / elapsed.as_secs_f64()
            )
        },
    );
    println!(
        "{lands} lands from {LANDERS} clients at once onto one ref: {elapsed:?}, {rate:.0} lands/s \
         (budget 300: {}); each land p50 {:.1} ms, p99 {:.1} ms (budget 300 ms: {}); batches by \
         size {sizes:?}; {barriers}",
        verdict(rate >= 300.0),
        millis(at(&times, 0.5)),
        millis(at(&times, 0.99)),
        verdict(at(&times, 0.99) <= Duration::from_millis(300)),
    );
    assert_eq!(
        sizes
            .iter()
            .map(|(size, count)| size * count)
            .sum::<usize>(),
        lands
    );
}

/// Makes the workspaces of the lands of [`lands_of_a_hundred_clients_at_once_onto_one_ref`]
/// in the repository `mono` of `server`, with `main` at a first changeset: the lands of
/// each client, in order.
async fn land_requests(server: &Running, main: &RefName) -> Vec<Vec<LandRequest>> {
    let repo = server.client("mono");
    let (base, _) = commit(&repo, None, 1, "f", b"0\n", 0).await;
    repo.make_ref(main, base, RefRules::default())
        .await
        .unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    for client in 0..LANDERS {
        let repo = server.client("mono");
        let main = main.clone();
        tasks.spawn(async move {
            let mut requests = Vec::new();
            for land in 0..LANDS_EACH {
                let name = format!("w{client}-{land}");
                let workspace = WorkspaceName::new(name.clone()).unwrap();
                let info = repo
                    .make_workspace(&workspace, Some(base), None)
                    .await
                    .unwrap();
                let bytes = common::content(&name, 0);
                repo.put_contents(vec![bytes.clone()]).await.unwrap();
                let file = format!("t{client}/{land}");
                let (encoded, _) = common::encoded(&common::changeset(&[base], &file, &bytes, 1));
                let created = repo
                    .create_changesets(&workspace, vec![encoded], info.version)
                    .await
                    .unwrap();
                requests.push(LandRequest {
                    workspace,
                    expected: created.version,
                    onto: main.clone(),
                    squash: false,
                    message: None,
                    agent: None,
                });
            }
            requests
        });
    }
    let mut requests = Vec::new();
    while let Some(made) = tasks.join_next().await {
        requests.push(made.unwrap());
    }
    requests
}

/// Sends the lands of each client of `requests`, the clients at once, each its lands one
/// after the other: the time from the start to the last answer, and the time of each land.
async fn land_at_once(
    server: &Running,
    requests: Vec<Vec<LandRequest>>,
) -> (Duration, Vec<Duration>) {
    // Each client opens its connection, then all land at once.
    let barrier = Arc::new(tokio::sync::Barrier::new(requests.len() + 1));
    let mut tasks = tokio::task::JoinSet::new();
    for requests in requests {
        let repo = server.client("mono");
        let barrier = Arc::clone(&barrier);
        tasks.spawn(async move {
            repo.has_contents(&[]).await.unwrap();
            barrier.wait().await;
            let mut times = Vec::new();
            for request in requests {
                let begun = Instant::now();
                let landed = repo.land(request).await.unwrap();
                times.push(begun.elapsed());
                assert!(!landed.up_to_date());
            }
            times
        });
    }
    barrier.wait().await;
    let begun = Instant::now();
    let mut times = Vec::new();
    while let Some(done) = tasks.join_next().await {
        times.extend(done.unwrap());
    }
    (begun.elapsed(), times)
}

/// The changesets on the ref past the base of the land alone.
const AHEAD: usize = 1_000;

/// The files of the changeset of the land alone, and of the commit alone.
const TEN: usize = 10;

/// The calls of each kind timed one at a time, after [`WARM`] untimed.
const ALONE: usize = 20;

/// The calls of each kind made first, untimed.
const WARM: usize = 3;

/// Moves `main`, at `base`, 1,000 changesets past it, each writing a file of its own, made
/// on the default workspace at `version`.
async fn ahead(repo: &RemoteClient, main: &RefName, base: ChangesetId, version: u64) {
    let contents: Vec<Vec<u8>> = (0..AHEAD as u64)
        .map(|n| common::content("ahead", n))
        .collect();
    repo.put_contents(contents.clone()).await.unwrap();
    let mut stack = Vec::with_capacity(AHEAD);
    let mut parent = base;
    for (n, bytes) in contents.iter().enumerate() {
        let file = format!("ahead/{:02}/f{n:04}", n % 50);
        let (encoded, id) = common::encoded(&common::changeset(
            &[parent],
            &file,
            bytes,
            i64::try_from(n).unwrap(),
        ));
        stack.push(encoded);
        parent = id;
    }
    let created = repo
        .create_changesets(&common::default_workspace(), stack, version)
        .await
        .unwrap();
    let now = repo.reference(main).await.unwrap().unwrap();
    repo.move_ref(main, created.head, now.version)
        .await
        .unwrap();
}

/// A changeset on `parent` writing [`TEN`] files of `tag`, each its contents numbered `n`:
/// its bytes, and the contents to put first.
fn ten_files(parent: ChangesetId, tag: &str) -> (Vec<u8>, Vec<Vec<u8>>) {
    let contents: Vec<Vec<u8>> = (0..TEN as u64).map(|n| common::content(tag, n)).collect();
    let mut changeset = common::changeset(&[parent], "unused", b"", 2);
    changeset.file_changes = FileChanges::Inline(
        contents
            .iter()
            .enumerate()
            .map(|(n, bytes)| (common::path(&format!("{tag}/f{n}")), common::write(bytes)))
            .collect(),
    );
    (common::encoded(&changeset).0, contents)
}

/// The median and the 90th percentile of `durations`, in milliseconds, for a line.
fn spread(mut durations: Vec<Duration>) -> String {
    durations.sort();
    format!(
        "median {:>6.1} ms   p90 {:>6.1} ms",
        millis(at(&durations, 0.5)),
        millis(at(&durations, 0.9))
    )
}

/// One call at a time, through the server on the loopback: a land of a changeset of 10
/// files made on a base the ref is 1,000 changesets past, each in a workspace of its own,
/// so that each is rebased; and a commit of 10 small files given whole, each making a
/// workspace of its own at the ref's head.
#[test]
#[ignore = "a measure, run by hand in release"]
fn a_land_alone_and_a_commit_of_ten_files_alone() {
    let servers = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let (scratch, dir) = servers.block_on(folder_with(&Config::default(), &["mono"]));
    let server = servers.block_on(Running::start(&dir));
    let main = RefName::new("main").unwrap();
    let (lands, commits) = run(async {
        let repo = server.client("mono");
        let (base, version) = commit(&repo, None, 1, "base", b"0\n", 0).await;
        repo.make_ref(&main, base, RefRules::default())
            .await
            .unwrap();
        ahead(&repo, &main, base, version).await;
        let mut lands = Vec::with_capacity(ALONE);
        for run in 0..WARM + ALONE {
            let workspace = WorkspaceName::new(format!("land{run}")).unwrap();
            let info = repo
                .make_workspace(&workspace, Some(base), None)
                .await
                .unwrap();
            let (encoded, contents) = ten_files(base, &format!("land{run}"));
            repo.put_contents(contents).await.unwrap();
            let created = repo
                .create_changesets(&workspace, vec![encoded], info.version)
                .await
                .unwrap();
            let request = LandRequest {
                workspace,
                expected: created.version,
                onto: main.clone(),
                squash: false,
                message: None,
                agent: None,
            };
            let begun = Instant::now();
            let landed = repo.land(request).await.unwrap();
            if run >= WARM {
                lands.push(begun.elapsed());
            }
            assert!(!landed.up_to_date());
        }
        let mut commits = Vec::with_capacity(ALONE);
        for run in 0..WARM + ALONE {
            let edits = (0..TEN as u64)
                .map(|n| {
                    let edit = Edit::Put {
                        contents: Contents::Bytes(common::content(&format!("commit{run}"), n)),
                        kind: FileKind::Regular,
                    };
                    (common::path(&format!("commit{run}/f{n}")), edit)
                })
                .collect();
            let call = CommitFiles {
                workspace: WorkspaceName::new(format!("commit{run}")).unwrap(),
                expected: 0,
                base: Some(Base::Ref(main.clone())),
                edits,
                message: format!("commit {run}\n"),
                author: None,
                land: None,
                agent: None,
            };
            let begun = Instant::now();
            repo.commit_files(call).await.unwrap();
            if run >= WARM {
                commits.push(begun.elapsed());
            }
        }
        (lands, commits)
    });
    servers.block_on(server.stop());
    drop(scratch);
    println!(
        "a land alone, 1 changeset of {TEN} files, {AHEAD} behind      {}",
        spread(lands)
    );
    println!(
        "a commit of {TEN} small files alone                     {}",
        spread(commits)
    );
}

/// A file of Rust of a thousand lines: a hundred functions of ten lines.
fn thousand_lines() -> Vec<u8> {
    let mut text = String::new();
    for n in 0..100 {
        writeln!(text, "fn f{n}() -> u32 {{\n    let a = {n};").unwrap();
        for (from, to) in ["a", "b", "c", "d", "e", "f"]
            .iter()
            .zip(["b", "c", "d", "e", "f", "g"])
        {
            writeln!(text, "    let {to} = {from} + 1;").unwrap();
        }
        text.push_str("    g\n}\n");
    }
    text.into_bytes()
}

/// `text` with the function `name` added at its end: two such of one text clash line by
/// line, and the merge by syntax trees takes both.
fn with_function(text: &[u8], name: &str) -> Vec<u8> {
    let mut text = text.to_vec();
    text.extend_from_slice(format!("\nfn {name}() -> u32 {{\n    7\n}}\n").as_bytes());
    text
}

/// Makes the workspace `name` in `repo` at `base`, with one changeset writing `files`: the
/// request that lands it onto `main`.
async fn stack(
    repo: &RemoteClient,
    name: &str,
    base: ChangesetId,
    files: &[(&str, &[u8])],
) -> LandRequest {
    let workspace = WorkspaceName::new(name).unwrap();
    let info = repo
        .make_workspace(&workspace, Some(base), None)
        .await
        .unwrap();
    repo.put_contents(files.iter().map(|(_, bytes)| bytes.to_vec()).collect())
        .await
        .unwrap();
    let created = repo
        .create_changesets(
            &workspace,
            vec![common::changeset_of(&[base], files, 1)],
            info.version,
        )
        .await
        .unwrap();
    LandRequest {
        workspace,
        expected: created.version,
        onto: RefName::new("main").unwrap(),
        squash: false,
        message: None,
        agent: None,
    }
}

/// The head of `main` in `repo`.
async fn main_head(repo: &RemoteClient) -> ChangesetId {
    repo.reference(&RefName::new("main").unwrap())
        .await
        .unwrap()
        .unwrap()
        .head
}

/// The lands of the measure of lands one at a time, every other one merging.
const ONE_AT_A_TIME: usize = 40;

/// The lands that merge beside disjoint lands in a round of the measure of lands at once.
const MERGING: usize = 10;

/// The lands of a round of it, each from a client of its own.
const DISJOINT: usize = 100;

/// The rounds of the measure of lands at once: a third with lands that merge beside the
/// disjoint ones, a third with as many lands that merge nothing, a third with none.
const ROUNDS: usize = 9;

/// What lands beside the disjoint lands of a round.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Beside {
    /// Nothing.
    Nothing,
    /// `MERGING` lands of a file of their own each, which merge nothing.
    Plain,
    /// `MERGING` lands that merge a file by syntax trees each.
    Merging,
}

/// The files of the round `round` that the ref changes, and its merging lands too.
fn round_files(round: usize) -> Vec<String> {
    (0..MERGING).map(|n| format!("big{round}-{n}.rs")).collect()
}

/// One round: the ref changes each of the files of the round, `text` until then, then
/// `DISJOINT` clients land a file of their own each while others land `beside`, those that
/// merge a change to one of those files each. How long the disjoint lands took, from the
/// first sent to the last answered.
async fn round(server: &Running, round: usize, text: &[u8], beside: Beside) -> Duration {
    let repo = server.client("mono");
    let base = main_head(&repo).await;
    let names = round_files(round);
    let theirs = vec![with_function(text, &format!("ref{round}")); MERGING];
    let ours = vec![with_function(text, &format!("ws{round}")); MERGING];
    let mut merges = Vec::new();
    let mut plain = Vec::new();
    for (n, name) in names.iter().enumerate() {
        let workspace = format!("m{round}-{n}");
        match beside {
            Beside::Nothing => {}
            Beside::Plain => {
                let file = format!("e{round}/{n}");
                plain.push(stack(&repo, &workspace, base, &[(&file, b"x\n")]).await);
            }
            Beside::Merging => {
                merges.push(stack(&repo, &workspace, base, &[(name, &ours[n])]).await);
            }
        }
    }
    let changed: Vec<(&str, &[u8])> = names
        .iter()
        .zip(&theirs)
        .map(|(name, text)| (name.as_str(), text.as_slice()))
        .collect();
    let mover = stack(&repo, &format!("r{round}"), base, &changed).await;
    repo.land(mover).await.unwrap();
    let others = merges.len() + plain.len();
    let barrier = Arc::new(tokio::sync::Barrier::new(DISJOINT + others + 1));
    let mut disjoint = tokio::task::JoinSet::new();
    for client in 0..DISJOINT {
        let repo = server.client("mono");
        let request = stack(
            &repo,
            &format!("d{round}-{client}"),
            base,
            &[(&format!("d{round}/{client}"), b"x\n")],
        )
        .await;
        let barrier = Arc::clone(&barrier);
        disjoint.spawn(async move {
            barrier.wait().await;
            repo.land(request).await.unwrap();
        });
    }
    let mut others_landing = tokio::task::JoinSet::new();
    for request in merges {
        let repo = server.client("mono");
        let barrier = Arc::clone(&barrier);
        others_landing.spawn(async move {
            barrier.wait().await;
            let landed = repo.land(request).await.unwrap();
            assert_eq!(landed.merged.len(), 1);
            assert_eq!(landed.merged[0].step, Some(urd_engine::Step::Syntax));
        });
    }
    for request in plain {
        let repo = server.client("mono");
        let barrier = Arc::clone(&barrier);
        others_landing.spawn(async move {
            barrier.wait().await;
            assert_eq!(repo.land(request).await.unwrap().merged, []);
        });
    }
    barrier.wait().await;
    let begun = Instant::now();
    while let Some(done) = disjoint.join_next().await {
        done.unwrap();
    }
    let took = begun.elapsed();
    while let Some(done) = others_landing.join_next().await {
        done.unwrap();
    }
    took
}

/// Lands that merge a file of Rust of a thousand lines by syntax trees, in the workers of
/// the server, against lands that change a file the ref did not: what the merge adds to a
/// land of one changeset, one land at a time (budget 30 ms); and how many disjoint lands of
/// a hundred clients at once land a second while ten lands merge, against none (budget
/// 90%). The server runs the program built beside the test as its workers, two spares
/// started ahead. Run it with `TMPDIR` on a disk, as the measure of lands above.
#[test]
#[ignore = "a measure, run by hand in release"]
fn lands_that_merge_by_syntax_trees_beside_lands_that_do_not() {
    let servers = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let (scratch, dir) = servers.block_on(folder_with(&Config::default(), &["mono"]));
    let program = std::path::PathBuf::from(env!("CARGO_BIN_EXE_urdd"));
    let server = servers.block_on(Running::start_with_syntax(&dir, program));
    let main = RefName::new("main").unwrap();
    run(async {
        let repo = server.client("mono");
        let text = thousand_lines();
        // The files of the rounds at once, and `one0.rs`... of the lands one at a time: a
        // file for each merge, so that each is the same text when it merges.
        let names: Vec<String> = (0..ROUNDS)
            .flat_map(round_files)
            .chain((0..ONE_AT_A_TIME).map(|n| format!("one{n}.rs")))
            .collect();
        let first: Vec<(&str, &[u8])> = names
            .iter()
            .map(|name| (name.as_str(), text.as_slice()))
            .collect();
        repo.put_contents(vec![text.clone()]).await.unwrap();
        let root = repo
            .put_changesets(vec![common::changeset_of(&[], &first, 0)])
            .await
            .unwrap()[0];
        repo.make_ref(&main, root, RefRules::default())
            .await
            .unwrap();

        // One land at a time: the ref moved by a change to a file of a thousand lines, then
        // a stack that changes it too, or a file of its own.
        let (mut merging, mut plain) = (Vec::new(), Vec::new());
        for n in 0..ONE_AT_A_TIME {
            let base = main_head(&repo).await;
            let file = format!("one{n}.rs");
            let theirs = with_function(&text, &format!("ref{n}"));
            let request = if n % 2 == 0 {
                let ours = with_function(&text, &format!("ws{n}"));
                stack(&repo, &format!("s{n}"), base, &[(&file, &ours)]).await
            } else {
                stack(&repo, &format!("p{n}"), base, &[(&format!("p{n}"), b"x\n")]).await
            };
            let mover = stack(&repo, &format!("o{n}"), base, &[(&file, &theirs)]).await;
            repo.land(mover).await.unwrap();
            let begun = Instant::now();
            let landed = repo.land(request).await.unwrap();
            let took = begun.elapsed();
            if n % 2 == 0 {
                assert_eq!(landed.merged.len(), 1, "{landed:?}");
                assert_eq!(landed.merged[0].step, Some(urd_engine::Step::Syntax));
                merging.push(took);
            } else {
                assert_eq!(landed.merged, []);
                plain.push(took);
            }
        }
        merging.sort();
        plain.sort();
        let (with, without) = (at(&merging, 0.5), at(&plain, 0.5));
        let added = with.saturating_sub(without);
        println!(
            "a land of one changeset over a file of a thousand lines merged by syntax trees: \
             p50 {:.1} ms, against {:.1} ms with no file to merge: {:.1} ms more (budget 30 ms: {})",
            millis(with),
            millis(without),
            millis(added),
            verdict(added <= Duration::from_millis(30)),
        );

        // A hundred disjoint lands at once, beside ten merging lands at once, ten that
        // merge nothing, or none, three rounds of each.
        let mut rounds: BTreeMap<u8, Vec<Duration>> = BTreeMap::new();
        for n in 0..ROUNDS {
            let (key, beside) = match n % 3 {
                0 => (0, Beside::Nothing),
                1 => (1, Beside::Plain),
                _ => (2, Beside::Merging),
            };
            let took = round(&server, n, &text, beside).await;
            rounds.entry(key).or_default().push(took);
        }
        let rate = |key: u8| {
            let mut took = rounds[&key].clone();
            took.sort();
            DISJOINT as f64 / at(&took, 0.5).as_secs_f64()
        };
        let (alone, plain, merging) = (rate(0), rate(1), rate(2));
        println!(
            "{DISJOINT} disjoint lands from as many clients at once: {alone:.0} lands/s alone, \
             {plain:.0} beside {MERGING} lands that merge nothing ({:.0}%), {merging:.0} beside \
             {MERGING} that merge by syntax trees ({:.0}%; budget 90%: {})",
            plain / alone * 100.0,
            merging / alone * 100.0,
            verdict(merging >= alone * 0.9),
        );
    });
    servers.block_on(server.stop());
    drop(scratch);
}

/// The commits on the default workspace of each measure of its watch.
const COMMITS: usize = 200;

/// The watchers of the default workspace in the measure of many.
const WATCHERS: usize = 1_000;

/// The watchers that share one connection, in the measure of many.
const WATCHERS_PER_CONNECTION: usize = 100;

/// The default workspace's head and version, as the last commit left them.
type At = (Option<ChangesetId>, u64);

/// `count` commits in a row on the default workspace of `repo`, from `at`, each of one small
/// file: for each, its version, when its answer came, and how long it took. The contents are
/// put before each commit, out of its time.
async fn commits(
    repo: &RemoteClient,
    at: &mut At,
    count: usize,
    tag: &str,
) -> Vec<(u64, Instant, Duration)> {
    let mut made = Vec::with_capacity(count);
    for n in 0..count {
        let bytes = format!("{tag} {n}\n").into_bytes();
        repo.put_contents(vec![bytes.clone()]).await.unwrap();
        let parents: Vec<ChangesetId> = at.0.into_iter().collect();
        let (encoded, _) = common::encoded(&common::changeset(
            &parents,
            "watched.txt",
            &bytes,
            i64::try_from(n).unwrap(),
        ));
        let begun = Instant::now();
        let created = repo
            .create_changesets(&common::default_workspace(), vec![encoded], at.1)
            .await
            .unwrap();
        let answer = Instant::now();
        *at = (Some(created.head), created.version);
        made.push((created.version, answer, answer - begun));
    }
    made
}

/// Watches the default workspace through `client` until `count` moves came, each sent on
/// `moves` with when it came if it is given; adds a permit to `ready` once the watch is
/// current, and one for each move. What came, and when.
async fn watcher(
    client: RemoteClient,
    count: usize,
    ready: Arc<tokio::sync::Semaphore>,
    moves: Option<tokio::sync::mpsc::UnboundedSender<(u64, Instant)>>,
) -> Vec<(u64, Instant)> {
    let mut watch = client
        .watch_workspaces(&[(common::default_workspace(), None)])
        .await
        .unwrap();
    let mut came = Vec::with_capacity(count);
    while came.len() < count {
        let part = watch.next().await.unwrap().expect("the watch ended");
        let now = Instant::now();
        for event in &part.events {
            if let WorkspaceEvent::Moved { entry, .. } = event {
                came.push((entry.version, now));
                if let Some(moves) = &moves {
                    moves.send((entry.version, now)).unwrap();
                }
                ready.add_permits(1);
            }
        }
        if part.current {
            ready.add_permits(1);
        }
    }
    came
}

/// The median, the 99th percentile and the most of `durations`, in milliseconds, for a line.
fn tail(mut durations: Vec<Duration>) -> String {
    durations.sort();
    format!(
        "median {:>6.2} ms   p99 {:>6.2} ms   max {:>6.2} ms",
        millis(at(&durations, 0.5)),
        millis(at(&durations, 0.99)),
        millis(*durations.last().unwrap())
    )
}

/// The commits of a measure: for each, its version, when its answer came, and how long it
/// took.
type Made = Vec<(u64, Instant, Duration)>;

/// `COMMITS` commits on the default workspace of `repo` from `at`, one watcher on a
/// connection of its own, each commit once the watcher got the move of the last: the
/// commits, and the time from each answer to the move at the watcher.
async fn one_watcher(server: &Running, repo: &RemoteClient, at: &mut At) -> (Made, Vec<Duration>) {
    let ready = Arc::new(tokio::sync::Semaphore::new(0));
    let (sender, mut came) = tokio::sync::mpsc::unbounded_channel();
    let one = tokio::spawn(watcher(
        server.client("mono"),
        COMMITS,
        Arc::clone(&ready),
        Some(sender),
    ));
    ready.acquire().await.unwrap().forget();
    let (mut made, mut reached) = (Vec::with_capacity(COMMITS), Vec::with_capacity(COMMITS));
    for n in 0..COMMITS {
        let commit = commits(repo, at, 1, &format!("one {n}")).await[0];
        let (version, when) = came.recv().await.unwrap();
        assert_eq!(version, commit.0);
        reached.push(when.saturating_duration_since(commit.1));
        made.push(commit);
    }
    one.await.unwrap();
    (made, reached)
}

/// `COMMITS` commits on the default workspace of `repo` from `at`, with [`WATCHERS`]
/// watchers on connections of [`WATCHERS_PER_CONNECTION`]: in a row, or each once every
/// watcher got the move of the last if `waited`. The commits; the time from each answer to
/// the move at each watcher; and to the move at the last.
async fn many_watchers(
    server: &Running,
    repo: &RemoteClient,
    at: &mut At,
    waited: bool,
) -> (Made, Vec<Duration>, Vec<Duration>) {
    let ready = Arc::new(tokio::sync::Semaphore::new(0));
    let mut watchers = Vec::with_capacity(WATCHERS);
    for _ in 0..WATCHERS / WATCHERS_PER_CONNECTION {
        let client = server.client("mono");
        for _ in 0..WATCHERS_PER_CONNECTION {
            let ready = Arc::clone(&ready);
            watchers.push(tokio::spawn(watcher(client.clone(), COMMITS, ready, None)));
        }
    }
    ready
        .acquire_many(u32::try_from(WATCHERS).unwrap())
        .await
        .unwrap()
        .forget();
    let every = u32::try_from(WATCHERS).unwrap();
    let made = if waited {
        let mut made = Vec::with_capacity(COMMITS);
        for n in 0..COMMITS {
            made.extend(commits(repo, at, 1, &format!("waited {n}")).await);
            ready.acquire_many(every).await.unwrap().forget();
        }
        made
    } else {
        commits(repo, at, COMMITS, "many").await
    };
    let answers: BTreeMap<u64, Instant> = made
        .iter()
        .map(|(version, answer, _)| (*version, *answer))
        .collect();
    let mut each = Vec::with_capacity(WATCHERS * COMMITS);
    let mut last: BTreeMap<u64, Instant> = BTreeMap::new();
    for watcher in watchers {
        for (version, when) in watcher.await.unwrap() {
            each.push(when.saturating_duration_since(answers[&version]));
            let latest = last.entry(version).or_insert(when);
            *latest = (*latest).max(when);
        }
    }
    let last = last
        .iter()
        .map(|(version, when)| when.saturating_duration_since(answers[version]))
        .collect();
    (made, each, last)
}

/// How long each of `made` took.
fn took(made: &[(u64, Instant, Duration)]) -> Vec<Duration> {
    made.iter().map(|(_, _, took)| *took).collect()
}

/// Through the server on the loopback, commits one after the other on the default
/// workspace: watched by none; by one watcher, each commit after the watcher got the move of
/// the last, timing the move from the commit's answer to the watcher; then by a thousand
/// watchers on ten connections, the commits in a row, the moves coming meanwhile.
#[test]
#[ignore = "a measure, run by hand in release"]
fn a_move_reaches_its_watcher_at_once_and_a_thousand_watchers_slow_a_commit_little() {
    let servers = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    // Room for the watches, which are calls in flight as long as they last.
    let config = Config {
        limits: Limits {
            calls: 4_096,
            call_time: Duration::from_secs(3_600),
            ..Limits::default()
        },
        ..Config::default()
    };
    let (scratch, dir) = servers.block_on(folder_with(&config, &["mono"]));
    let server = servers.block_on(Running::start(&dir));
    let (alone, (one, reached), (many, each, last), (waited, _, _)) = run(async {
        let repo = server.client("mono");
        let now = repo
            .workspace(&common::default_workspace())
            .await
            .unwrap()
            .unwrap();
        let mut at: At = (now.head, now.version);
        commits(&repo, &mut at, WARM, "warm").await;
        let alone = commits(&repo, &mut at, COMMITS, "alone").await;
        let one = one_watcher(&server, &repo, &mut at).await;
        let many = many_watchers(&server, &repo, &mut at, false).await;
        let waited = many_watchers(&server, &repo, &mut at, true).await;
        (alone, one, many, waited)
    });
    servers.block_on(server.stop());
    drop(scratch);
    let median = |made: &[(u64, Instant, Duration)]| {
        let mut durations = took(made);
        durations.sort();
        at(&durations, 0.5)
    };
    let mut sorted = reached.clone();
    sorted.sort();
    let p99 = at(&sorted, 0.99);
    println!(
        "a move, from the commit's answer to its watcher         {}   (budget 5 ms: {})",
        tail(reached),
        verdict(p99 <= Duration::from_millis(5))
    );
    println!(
        "a commit, its workspace unwatched                      {}",
        tail(took(&alone))
    );
    println!(
        "a commit, one watcher                                  {}",
        tail(took(&one))
    );
    println!(
        "a commit, {WATCHERS} watchers                              {}",
        tail(took(&many))
    );
    let growth = median(&many).as_secs_f64() / median(&alone).as_secs_f64() - 1.0;
    println!(
        "the median commit with {WATCHERS} watchers, against none       {:+.1}%   (budget +10%: {})",
        growth * 1e2,
        verdict(growth <= 0.10)
    );
    println!(
        "a commit, {WATCHERS} watchers, once they all got the last   {}",
        tail(took(&waited))
    );
    println!(
        "a move at each of {WATCHERS} watchers, from the answer       {}",
        tail(each)
    );
    println!(
        "a move at the last of {WATCHERS} watchers, from the answer   {}",
        tail(last)
    );
}
