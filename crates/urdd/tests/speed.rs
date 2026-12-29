//! What the server costs: the time from its start to its first answer, its memory while
//! idle, and reads of several repositories at once. Run by hand, built for release:
//!
//! ```text
//! cargo test --release -p urdd --test speed -- --ignored --nocapture
//! ```
//!
//! It prints each measure against its budget: from the start of the program serving ten
//! repositories to its first answer to `/healthz`, under 100 ms; its memory while idle, under
//! 30 MiB; a hundred small reads at once across four repositories on the loopback, each under
//! 5 ms at the 99th percentile. The reads are also timed on a server of `urd-rpc` alone, to
//! show what the server's layers add. And lands of a hundred clients at once onto one ref,
//! at least 300 a second, with the sizes of the batches the server made of them. It measures, and fails only if a call fails: timings on
//! a shared machine vary too much for a verdict.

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

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use common::{Running, commit, folder_with, raw, read_file, run};
use tokio::time::Instant;
use urd_engine::{Engine, RefName, RefRules, RepoApi};
use urd_env::{Env, Fs, Listener, Net, RealEnv};
use urd_local::{Local, Options as LocalOptions};
use urd_meta::MetaBackend as _;
use urd_rpc::RemoteClient;
use urdd::Config;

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

/// Lands of a hundred clients at once onto one ref, through the server on the loopback: each
/// client lands stacks of one changeset, each writing a file of its own on the ref's first
/// head, so that every land but the first of a batch is rebased and none clashes. The lands
/// a second, the time of each land, and the sizes of the batches the server landed them in,
/// read from the ref's log once it stopped. The repositories are made under the system's
/// temporary folder: run it with `TMPDIR` on a disk for durable writes to cost what they
/// cost there.
#[test]
#[ignore = "a measure, run by hand in release"]
fn lands_of_a_hundred_clients_at_once_onto_one_ref() {
    let servers = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let (scratch, dir) = servers.block_on(folder_with(&Config::default(), &["mono"]));
    let server = servers.block_on(Running::start(&dir));
    let main = RefName::new("main").unwrap();
    let (elapsed, mut times) = run(async {
        let repo = Arc::new(server.client("mono"));
        let (base, _) = commit(&*repo, None, 1, "f", b"0\n", 0).await;
        repo.make_ref(&main, base, RefRules::default())
            .await
            .unwrap();
        // Each client makes its workspaces, then all land at once.
        let barrier = Arc::new(tokio::sync::Barrier::new(LANDERS + 1));
        let mut tasks = tokio::task::JoinSet::new();
        for client in 0..LANDERS {
            let repo = server.client("mono");
            let (barrier, main) = (Arc::clone(&barrier), main.clone());
            tasks.spawn(async move {
                let mut requests = Vec::new();
                for land in 0..LANDS_EACH {
                    let name = format!("w{client}-{land}");
                    let workspace = urd_engine::WorkspaceName::new(name.clone()).unwrap();
                    let info = repo.make_workspace(&workspace, Some(base)).await.unwrap();
                    let bytes = common::content(&name, 0);
                    repo.put_contents(vec![bytes.clone()]).await.unwrap();
                    let file = format!("t{client}/{land}");
                    let (encoded, _) =
                        common::encoded(&common::changeset(&[base], &file, &bytes, 1));
                    let created = repo
                        .create_changesets(&workspace, vec![encoded], info.version)
                        .await
                        .unwrap();
                    requests.push(urd_engine::LandRequest {
                        workspace,
                        expected: created.version,
                        onto: main.clone(),
                        squash: false,
                        message: None,
                    });
                }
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
    });
    servers.block_on(server.stop());
    let sizes = run(batch_sizes(&dir, &main));
    drop(scratch);
    times.sort();
    let lands = LANDERS * LANDS_EACH;
    let rate = lands as f64 / elapsed.as_secs_f64();
    println!(
        "{lands} lands from {LANDERS} clients at once onto one ref: {elapsed:?}, {rate:.0} lands/s \
         (budget 300: {}); each land p50 {:.1} ms, p99 {:.1} ms; batches by size {sizes:?}",
        verdict(rate >= 300.0),
        millis(at(&times, 0.5)),
        millis(at(&times, 0.99)),
    );
    assert_eq!(
        sizes
            .iter()
            .map(|(size, count)| size * count)
            .sum::<usize>(),
        lands
    );
}
