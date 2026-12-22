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
//! 5 ms at the 99th percentile. It measures, and fails only if a call fails: timings on a
//! shared machine vary too much for a verdict.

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

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use common::{Running, commit, folder_with, raw, read_file, run};
use tokio::time::Instant;
use urd_engine::{RefName, RefRules, RepoApi};
use urd_env::RealEnv;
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
    let status =
        String::from_utf8(read_file(Path::new(&format!("/proc/{pid}/status"))).unwrap()).unwrap();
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
            let client = urd_rpc::RemoteClient::new(
                &RealEnv::new(),
                &format!("http://127.0.0.1:{port}/{name}"),
            )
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

#[test]
#[ignore = "a measure, run by hand in release"]
fn a_hundred_reads_at_once_across_four_repositories() {
    const ROUNDS: usize = 60;
    const AT_ONCE: usize = 100;
    let names = ["a", "b", "c", "d"];
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &names).await;
        let server = Running::start(&dir).await;
        let main = RefName::new("main").unwrap();
        let mut clients = Vec::new();
        for name in names {
            let client = server.client(name);
            let (head, _) = commit(&client, None, 1, "f", b"x\n", 1).await;
            client
                .make_ref(&main, head, RefRules::default())
                .await
                .unwrap();
            clients.push(Arc::new(client));
        }
        let mut durations = Vec::with_capacity(ROUNDS * AT_ONCE);
        for round in 0..ROUNDS + 5 {
            let calls: Vec<_> = (0..AT_ONCE)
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
        let (p50, p99) = (at(&durations, 0.5), at(&durations, 0.99));
        println!(
            "100 reads at once, 4 repositories      p50 {:>7.2} ms   p99 {:>7.2} ms   budget p99 5 ms: {}",
            millis(p50),
            millis(p99),
            verdict(p99 < Duration::from_millis(5))
        );
        server.stop().await;
    });
}
