//! A write forwarded to the leader whose reply comes back and does not decode, as from a
//! node of another version: the leader handled it and may have applied it, so its outcome
//! is unknown, never "not applied", which a caller would retry as if nothing happened.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use urd_env::sim::SimBuilder;
use urd_meta::{Txn, Write};
use urd_raft::links::{GroupId, Inbound, Links, Reply};
use urd_raft::sim::{LinkFaults, SimLinks, SimNetwork};
use urd_raft::{Member, MetaNode, NodeInfo, NodeOptions, Roles, WriteError};

/// A node's links whose replies, once `garbled` is set, come back as bytes that decode as
/// nothing: the call reached its peer, and was handled there.
struct Garbling {
    inner: SimLinks,
    garbled: Arc<AtomicBool>,
}

impl Links for Garbling {
    fn call(
        &self,
        to: u64,
        addr: &str,
        group: GroupId,
        request: Vec<u8>,
        timeout: Duration,
    ) -> Reply {
        let call = self.inner.call(to, addr, group, request, timeout);
        let garbled = Arc::clone(&self.garbled);
        Box::pin(async move {
            let reply = call.await?;
            if garbled.load(Ordering::SeqCst) {
                Ok(vec![0xff, 0x13, 0x37])
            } else {
                Ok(reply)
            }
        })
    }

    fn serve(&self, inbound: Arc<dyn Inbound>) {
        self.inner.serve(inbound);
    }
}

fn member(node: u64) -> Member {
    Member::new(NodeInfo::new(format!("node-{node}:7800"), Roles::ALL), "a")
}

#[test]
fn a_forwarded_write_whose_reply_does_not_decode_has_an_unknown_outcome() {
    let mut sim = SimBuilder::new(0)
        .duration(Duration::from_secs(600))
        .build();
    let network = SimNetwork::new(sim.rng("links"), LinkFaults::default());
    sim.client("nodes", move |env| async move {
        let mut nodes = Vec::new();
        for node in [1, 2] {
            let garbled = Arc::new(AtomicBool::new(false));
            let links = Arc::new(Garbling {
                inner: network.links(node, Roles::ALL),
                garbled: Arc::clone(&garbled),
            });
            let options = NodeOptions {
                founders: BTreeMap::from([(1, member(1)), (2, member(2))]),
                ..NodeOptions::new(
                    node,
                    member(node),
                    Path::new("/data").join(node.to_string()),
                    links.clone(),
                )
            };
            let meta = MetaNode::open(env.clone(), options)
                .await
                .map_err(io::Error::other)?;
            links.serve(Arc::new(meta.clone()));
            nodes.push((meta, garbled));
        }
        let (follower, garbled) = loop {
            let known: Vec<_> = nodes.iter().map(|(m, _)| m.directory().status()).collect();
            if known[0].leader.is_some() && known[0].leader == known[1].leader {
                let follower = usize::from(known[0].leading);
                break nodes[follower].clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        // The follower's consensus names the leader once its first entry came.
        tokio::time::sleep(Duration::from_millis(500)).await;
        garbled.store(true, Ordering::SeqCst);
        let txn = Txn::new(
            Vec::new(),
            vec![Write::Put(b"t/forwarded".to_vec(), vec![1])],
        );
        let written = follower.directory().write(txn).await;
        assert!(
            matches!(written, Err(WriteError::Unknown(_))),
            "a reply that does not decode was taken for {written:?}"
        );
        for (meta, _) in nodes {
            meta.close().await.map_err(io::Error::other)?;
        }
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}
