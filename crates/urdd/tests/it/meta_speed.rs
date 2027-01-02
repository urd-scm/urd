//! What the metadata of a cluster costs, between three programs on the loopback: a
//! transaction through a group of three voters, sent to its leader and sent to a follower,
//! which forwards it; and a linearizable read on the leader, under its lease, and on a
//! follower. Each the median, over 20 rounds, of the median of a round's calls. Run by
//! hand, built for release:
//!
//! ```text
//! cargo test --release -p urdd --test it -- --ignored --nocapture meta_speed::
//! ```
//!
//! It measures, and fails only if a call fails: timings on a shared machine vary too much
//! for a verdict. A stale read and a call of the node's status, which ask nothing of the
//! group, say what the call itself costs. On a machine whose cores sleep deeply while idle,
//! and slow down, each call pays their waking several times over: there, that cost is most
//! of a read's.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(clippy::disallowed_methods, reason = "a measure of real time")]

use crate::common::Scratch;
use crate::meta::{group_made, joined, runtime, status_at};
use crate::meta_process::Three;

use std::sync::Arc;
use std::time::{Duration, Instant};

use urd_env::RealEnv;
use urdd::cluster::Node;
use urdd::meta::pb;

const ROUNDS: usize = 20;
const CALLS: usize = 200;

/// The median of `times`.
fn median(mut times: Vec<Duration>) -> Duration {
    times.sort_unstable();
    times[times.len() / 2]
}

/// The median over [`ROUNDS`] rounds of the median time of [`CALLS`] calls of `call`, one
/// after the other.
async fn measured<F, Fut>(mut call: F) -> Duration
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = ()>,
{
    let mut rounds = Vec::with_capacity(ROUNDS);
    let mut n = 0;
    for _ in 0..ROUNDS {
        let mut times = Vec::with_capacity(CALLS);
        for _ in 0..CALLS {
            n += 1;
            let started = Instant::now();
            call(n).await;
            times.push(started.elapsed());
        }
        rounds.push(median(times));
    }
    median(rounds)
}

/// A client of the service of metadata at `address`, through the links of `node`.
fn client_at(
    node: &Node<RealEnv>,
    address: &str,
) -> pb::MetaClient<connectrpc::client::SharedHttp2Connection> {
    let (connection, config) = node.connection(address, None).unwrap();
    pb::MetaClient::new(connection, config)
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn a_transaction_and_a_read_through_three_voters() {
    let scratch = Scratch::new();
    let three = Three::start(&scratch);
    let runtime = runtime();
    runtime.block_on(async {
        let client = joined(&scratch, (&three.dirs[0], &three.addresses[0]), "client", "api").await;
        let client = Arc::new(Node::open(RealEnv::new(), &client, urd_ca::NODE_LIFETIME).await.unwrap());
        let group = group_made(&client, &three.addresses, "measured", 3).await;
        let status = status_at(&client, &three.addresses[0], group).await.unwrap();
        let leader = three.nodes.iter().position(|node| *node == status.leader).unwrap();
        let follower = (leader + 1) % 3;
        let on_leader = client_at(&client, &three.addresses[leader]);
        let on_follower = client_at(&client, &three.addresses[follower]);
        let txn = |n: usize| pb::TxnRequest {
            group,
            writes: vec![pb::Write {
                write: Some(
                    pb::Put {
                        key: format!("k{}", n % 64).into_bytes(),
                        value: n.to_le_bytes().to_vec(),
                        ..Default::default()
                    }
                    .into(),
                ),
                ..Default::default()
            }],
            ..Default::default()
        };
        let get = pb::GetRequest {
            group,
            keys: vec![b"k1".to_vec()],
            consistency: pb::Consistency::Linearizable.into(),
            ..Default::default()
        };
        // The links open, and the leader's lease taken.
        for n in 0..100 {
            on_leader.txn(txn(n)).await.unwrap();
            on_follower.txn(txn(n)).await.unwrap();
            on_follower.get(get.clone()).await.unwrap();
        }
        let txn_leader = measured(|n| {
            let request = txn(n);
            let client = &on_leader;
            async move {
                client.txn(request).await.unwrap();
            }
        })
        .await;
        let txn_forwarded = measured(|n| {
            let request = txn(n);
            let client = &on_follower;
            async move {
                client.txn(request).await.unwrap();
            }
        })
        .await;
        let read_leader = measured(|_| {
            let (request, client) = (get.clone(), &on_leader);
            async move {
                client.get(request).await.unwrap();
            }
        })
        .await;
        let read_follower = measured(|_| {
            let (request, client) = (get.clone(), &on_follower);
            async move {
                client.get(request).await.unwrap();
            }
        })
        .await;
        // What a call costs without the group: a stale read, and the node's status.
        let stale = pb::GetRequest {
            consistency: pb::Consistency::Stale.into(),
            ..get.clone()
        };
        let stale_leader = measured(|_| {
            let (request, client) = (stale.clone(), &on_leader);
            async move {
                client.get(request).await.unwrap();
            }
        })
        .await;
        let status_leader = measured(|_| {
            let client = &on_leader;
            async move {
                client.status(pb::StatusRequest::default()).await.unwrap();
            }
        })
        .await;
        eprintln!(
            "median of {ROUNDS} rounds of {CALLS} calls: a transaction on the leader {txn_leader:?}, \
             forwarded {txn_forwarded:?}; a linearizable read on the leader {read_leader:?}, on a \
             follower {read_follower:?}; a stale read on the leader {stale_leader:?}, its status \
             {status_leader:?}"
        );
    });
    three.stop();
}
