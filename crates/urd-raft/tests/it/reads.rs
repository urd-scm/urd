//! A stale read says how far its replica had applied: it saw every entry up to that index.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::io;
use std::time::Duration;

use urd_env::sim::SimBuilder;
use urd_meta::MetaBackend;
use urd_raft::{GroupOptions, RaftMeta};

use crate::crash::{dir, txn};

#[test]
fn a_stale_read_says_the_index_its_replica_had_applied() {
    let mut sim = SimBuilder::new(3)
        .duration(Duration::from_secs(600))
        .build();
    sim.client("test", |env| async move {
        let group = RaftMeta::open(env.clone(), &dir(), GroupOptions::new(1))
            .await
            .map_err(io::Error::other)?;
        let mut seen = Vec::new();
        for n in 1..=3 {
            group.txn(txn(n)).await.map_err(io::Error::other)?;
            // The metrics follow the store by a moment.
            tokio::time::sleep(Duration::from_millis(20)).await;
            let stale = group
                .get_stale(vec![b"counter".to_vec()])
                .await
                .map_err(io::Error::other)?;
            let counter = stale.read.value[0]
                .as_ref()
                .map(|entry| entry.value.clone());
            assert_eq!(counter, Some(n.to_le_bytes().to_vec()));
            assert_eq!(stale.applied, group.status().last_log_index);
            seen.push(stale.applied.unwrap());
        }
        assert!(
            seen.windows(2).all(|pair| pair[1] == pair[0] + 1),
            "one entry per transaction: {seen:?}"
        );
        group.close().await.map_err(io::Error::other)?;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}
