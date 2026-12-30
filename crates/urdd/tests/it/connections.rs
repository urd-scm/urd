//! Many clients connecting at once: each connection is taken in, and each call answered,
//! none cut on its way, however many come together; past the connections the server serves
//! at once, a new one waits to be taken in, and is answered then.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

#[cfg(target_os = "linux")]
use common::open_files;
use common::{Running, default_workspace, folder_with, run};
use tokio::task::JoinSet;
use urd_engine::RepoApi;
use urdd::{Config, Limits};

/// The clients that connect at once.
#[cfg(target_os = "linux")]
const CLIENTS: usize = 1_000;

/// The open files the clients take in this process, each its socket and the server's, with
/// room for the tests that run beside them.
#[cfg(target_os = "linux")]
const FILES_NEEDED: u64 = 4 * CLIENTS as u64;

/// Serves a data folder with `limits`, and has `clients` clients connect at once, each
/// making one call, then going: the errors of the calls that failed, each once.
async fn at_once(limits: Limits, clients: usize) -> Vec<String> {
    let config = Config {
        limits,
        ..Config::default()
    };
    let (_scratch, dir) = folder_with(&config, &["mono"]).await;
    let server = Running::start(&dir).await;
    let clients: Vec<_> = (0..clients).map(|_| server.client("mono")).collect();
    let mut calls = JoinSet::new();
    for client in clients {
        // The client goes with its task, and its connection with it.
        calls.spawn(async move { client.workspace(&default_workspace()).await });
    }
    let mut failed = Vec::new();
    while let Some(joined) = calls.join_next().await {
        if let Err(error) = joined.unwrap() {
            failed.push(error.to_string());
        }
    }
    server.stop().await;
    failed.sort();
    failed.dedup();
    failed
}

#[test]
#[cfg(target_os = "linux")]
fn a_thousand_clients_connecting_at_once_each_get_their_answer() {
    // Below it, the clients would take the files of the tests beside them.
    if let (Some(limit), _) = open_files()
        && limit < FILES_NEEDED
    {
        eprintln!("a limit of {limit} open files leaves no room for {CLIENTS} clients: not run");
        return;
    }
    run(async {
        let failed = at_once(Limits::default(), CLIENTS).await;
        assert!(
            failed.is_empty(),
            "calls failed, of {CLIENTS} clients connecting at once: {failed:?}"
        );
    });
}

#[test]
fn past_the_connections_served_at_once_a_new_one_waits_and_is_answered() {
    run(async {
        let limits = Limits {
            connections: 4,
            ..Limits::default()
        };
        let failed = at_once(limits, 40).await;
        assert!(failed.is_empty(), "calls failed: {failed:?}");
    });
}
