//! What the cluster costs: a join on the loopback, under 100 ms, the node's key, the
//! handshake, the token's durable use and the files written on both sides included; and a
//! call on a link already open, which pays no handshake: as cheap as on a link of its
//! own, the first call's handshake apart. Run by hand, built for release:
//!
//! ```text
//! cargo test --release -p urdd --test it -- --ignored --nocapture cluster_speed::
//! ```
//!
//! It measures, and fails only if a call fails: timings on a shared machine vary too much
//! for a verdict.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(clippy::cast_precision_loss, reason = "timings, for a person to read")]
#![allow(clippy::disallowed_methods, reason = "a measure of real time")]

use crate::common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Scratch, run};
use urd_ca::Roles;
use urd_env::{Env as _, Listener as _, Net as _, RealEnv};
use urdd::cluster::{self, Node, pb};
use urdd::config::Cluster;
use urdd::{Config, folder};

/// The median of `times`.
fn median(mut times: Vec<Duration>) -> Duration {
    times.sort_unstable();
    times[times.len() / 2]
}

/// A data folder `name` in `scratch`, in no cluster yet.
async fn made(env: &RealEnv, scratch: &Scratch, name: &str) -> std::path::PathBuf {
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
    folder::init(env, &dir, &config).await.unwrap();
    dir
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn a_join_and_a_call_on_a_link() {
    const JOINS: usize = 30;
    const CALLS: usize = 2000;
    let scratch = Scratch::new();
    let env = RealEnv::new();
    run(async {
        let a = made(&env, &scratch, "a").await;
        cluster::init(&env, &a, Roles::all()).await.unwrap();
        let node = Arc::new(
            Node::open(env.clone(), &a, urd_ca::NODE_LIFETIME)
                .await
                .unwrap(),
        );
        let listener = env.net().bind(0).await.unwrap();
        let address = format!("127.0.0.1:{}", listener.local_port().unwrap());
        tokio::spawn(Arc::clone(&node).serve(listener));
        // The node lets so many joins a second through, and no more: each waits its turn.
        let pace = Duration::from_secs(1) / cluster::JOINS_PER_SECOND;
        let mut joins = Vec::new();
        let mut last = None;
        for n in 0..JOINS {
            let token = cluster::join_token(&env, &a, Roles::all(), Duration::from_hours(1))
                .await
                .unwrap();
            let dir = made(&env, &scratch, &format!("n{n}")).await;
            let start = Instant::now();
            cluster::join(&env, &dir, &address, &token, Roles::NONE)
                .await
                .unwrap();
            let took = start.elapsed();
            joins.push(took);
            last = Some(dir);
            tokio::time::sleep(pace.saturating_sub(took)).await;
        }
        let joined = Node::open(env.clone(), &last.unwrap(), urd_ca::NODE_LIFETIME)
            .await
            .unwrap();
        // Each link alone: its TCP connection, its handshake checked both ways, the byte
        // that says it is ready.
        let (host, port) = cluster::split_address(&address).unwrap();
        let mut opened = Vec::new();
        for _ in 0..50 {
            let start = Instant::now();
            let link = joined.links().connect(&host, port, None).await.unwrap();
            opened.push(start.elapsed());
            drop(link);
        }
        // Each call on a new link: a handshake each.
        let mut fresh = Vec::new();
        for _ in 0..50 {
            let client = joined.client(&address, None).unwrap();
            let start = Instant::now();
            client.hello(pb::HelloRequest::default()).await.unwrap();
            fresh.push(start.elapsed());
        }
        // Every call on one link, once open.
        let client = joined.client(&address, None).unwrap();
        client.hello(pb::HelloRequest::default()).await.unwrap();
        let mut reused = Vec::new();
        for _ in 0..CALLS {
            let start = Instant::now();
            client.hello(pb::HelloRequest::default()).await.unwrap();
            reused.push(start.elapsed());
        }
        let (join, fresh, reused) = (median(joins), median(fresh), median(reused));
        eprintln!(
            "a join: median {:.2} ms of {JOINS} (budget 100 ms)\n\
             a link opened: median {:.3} ms\n\
             a call on a new link, its handshake included: median {:.3} ms\n\
             a call on a link open: median {:.3} ms of {CALLS}, so a handshake costs {:.3} ms, \
             paid once per link",
            join.as_secs_f64() * 1e3,
            median(opened).as_secs_f64() * 1e3,
            fresh.as_secs_f64() * 1e3,
            reused.as_secs_f64() * 1e3,
            fresh.saturating_sub(reused).as_secs_f64() * 1e3,
        );
    });
}
