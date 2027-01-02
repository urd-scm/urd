//! The server's replica of its cluster's directory, a cluster of one for a server alone:
//! opened beside the server's services, it never holds back the address the server writes
//! in its data folder, which the commands wait for a few seconds at most; and a directory
//! that fails to open stops the server with its failure.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use std::cell::Cell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use urd_env::sim::{DiskFaults, SimBuilder, SimEnv};
use urd_env::{Env, Fs, Net, OpenOptions};
use urd_raft::{MetaNode, NodeInfo, Roles};
use urdd::{Config, Options, ServeError, Server, folder};

const HOST: &str = "server";
const PORT: u16 = 7700;
const ADMIN_PORT: u16 = 7701;

/// A disk whose syncs take 20 ms: slow, as some machines' are.
fn slow_syncs() -> DiskFaults {
    DiskFaults {
        min_latency: Duration::from_micros(10),
        max_latency: Duration::from_micros(100),
        min_sync_latency: Duration::from_millis(20),
        max_sync_latency: Duration::from_millis(20),
        ..DiskFaults::default()
    }
}

#[test]
fn a_server_writes_its_address_without_waiting_for_its_directory() {
    let mut sim = SimBuilder::new(0)
        .duration(Duration::from_secs(600))
        .build();
    let times = Rc::new(Cell::new(None));
    let measured = Rc::clone(&times);
    sim.client(HOST, move |env| async move {
        let announced = Box::pin(announced_after(&env, Path::new("/data"))).await?;
        let started = tokio::time::Instant::now();
        let info = NodeInfo::new("127.0.0.1:7700".to_owned(), Roles::ALL);
        let directory = MetaNode::alone(env.clone(), Path::new("/other/cluster"), 7, info)
            .await
            .map_err(io::Error::other)?;
        let opened = started.elapsed();
        directory.close().await.map_err(io::Error::other)?;
        measured.set(Some((announced, opened)));
        Ok(())
    })
    .unwrap();
    sim.set_disk_faults(HOST, slow_syncs()).unwrap();
    sim.run().unwrap();
    let (announced, opened) = times.get().unwrap();
    assert!(
        announced < opened,
        "the server wrote its address {announced:?} after it started serving, later than \
         its directory takes to open alone ({opened:?}): it waited for it"
    );
}

/// Makes a data folder in `dir` and serves it until its address is written there: the
/// time from the start of the serving to then.
async fn announced_after(env: &SimEnv, dir: &Path) -> io::Result<Duration> {
    folder::init(env, dir, &Config::default())
        .await
        .map_err(io::Error::other)?;
    let server = Server::open(env.clone(), dir, Options::default())
        .await
        .map_err(io::Error::other)?;
    let (listener, admin) = (
        env.net().bind(PORT).await?,
        env.net().bind(ADMIN_PORT).await?,
    );
    let started = tokio::time::Instant::now();
    let watched = (env.clone(), dir.to_path_buf());
    let seen = tokio::spawn(async move {
        let (env, dir) = watched;
        while !matches!(folder::read_admin(&env, &dir).await, Ok(Some(_))) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        started.elapsed()
    });
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let stop_once_seen = async move {
        let _ = stop.send(seen.await);
    };
    server
        .run(listener, admin, stop_once_seen)
        .await
        .map_err(io::Error::other)?;
    stopped
        .await
        .map_err(io::Error::other)?
        .map_err(io::Error::other)
}

#[test]
fn a_server_whose_directory_fails_to_open_stops_with_the_failure() {
    let mut sim = SimBuilder::new(0)
        .duration(Duration::from_secs(600))
        .build();
    let ended = Rc::new(Cell::new(None));
    let seen = Rc::clone(&ended);
    sim.client(HOST, move |env| async move {
        let dir = PathBuf::from("/data");
        folder::init(&env, &dir, &Config::default())
            .await
            .map_err(io::Error::other)?;
        // A file where the directory's replica goes.
        let cluster = dir.join(urd_ca::store::CLUSTER_DIR);
        env.fs().create_dir_all(&cluster)?;
        drop(
            env.fs()
                .open(&cluster.join("directory"), &OpenOptions::create_new())?,
        );
        let server = Server::open(env.clone(), &dir, Options::default())
            .await
            .map_err(io::Error::other)?;
        let (listener, admin) = (
            env.net().bind(PORT).await?,
            env.net().bind(ADMIN_PORT).await?,
        );
        let outcome = server.run(listener, admin, std::future::pending()).await;
        let address = folder::read_admin(&env, &dir)
            .await
            .map_err(io::Error::other)?;
        seen.set(Some((
            matches!(outcome, Err(ServeError::Directory(_))),
            address,
        )));
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    let (failed, address) = ended.take().unwrap();
    assert!(
        failed,
        "the server did not stop with its directory's failure"
    );
    assert_eq!(address, None, "the server left its address behind");
}
