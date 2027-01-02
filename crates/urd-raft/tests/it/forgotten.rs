//! A node that left the cluster, and that the directory then forgot, never joins again
//! under its id: it deleted its replicas as it left, and one opened again would be empty,
//! or hold only a part of the log again, while the logs of stale candidates still count it
//! as a voter: it would grant them the votes its old log refused. A join that comes late,
//! such as one a node kept trying after its caller gave up, must not bring it back.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use urd_env::sim::SimBuilder;
use urd_raft::links::Links as _;
use urd_raft::sim::{LinkFaults, SimNetwork};
use urd_raft::{Member, MetaNode, NodeInfo, NodeOptions, Roles};

fn member(node: u64) -> Member {
    Member::new(NodeInfo::new(format!("node-{node}:7800"), Roles::ALL), "a")
}

#[test]
fn a_node_forgotten_never_joins_again_under_its_id() {
    let mut sim = SimBuilder::new(0)
        .duration(Duration::from_secs(600))
        .build();
    let network = SimNetwork::new(sim.rng("links"), LinkFaults::default());
    sim.client("node", move |env| async move {
        let links = Arc::new(network.links(1, Roles::ALL));
        let options = NodeOptions {
            founders: BTreeMap::from([(1, member(1))]),
            ..NodeOptions::new(1, member(1), Path::new("/data").join("1"), links.clone())
        };
        let meta = MetaNode::open(env.clone(), options)
            .await
            .map_err(io::Error::other)?;
        links.serve(Arc::new(meta.clone()));
        // The cluster of one is founded once its founder is a member.
        while !meta
            .map()
            .await
            .map_err(io::Error::other)?
            .members
            .contains_key(&1)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        meta.join(4, member(4)).await.map_err(io::Error::other)?;
        meta.leave(4).await.map_err(io::Error::other)?;
        // The directory forgets it once no membership holds it, its own included.
        for _ in 0..500 {
            let map = meta.map().await.map_err(io::Error::other)?;
            if !map.members.contains_key(&4) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !meta
                .map()
                .await
                .map_err(io::Error::other)?
                .members
                .contains_key(&4)
        );
        let again = meta.join(4, member(4)).await;
        let map = meta.map().await.map_err(io::Error::other)?;
        assert!(
            again.is_err() && !map.members.contains_key(&4),
            "a node forgotten joined again: {again:?}, {:?}",
            map.members.get(&4)
        );
        meta.close().await.map_err(io::Error::other)?;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}
