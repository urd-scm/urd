//! The latency of one transaction of the metadata, alone, on a real disk: a plain store that
//! makes each one durable before it answers, and a group of one voter, whose log does. A
//! measure, run by hand in release; the disk is the one of the temporary directory.

#![allow(clippy::unwrap_used, reason = "tests")]

use std::path::Path;
use std::time::Duration;

use tokio::time::Instant;

use urd_env::RealEnv;
use urd_meta::{LocalMeta, LocalOptions, MetaBackend, Txn, Write};
use urd_raft::{GroupOptions, RaftMeta};

use crate::support::{remove_tree, runtime, scratch_dir};

/// The transactions timed, one after the other.
const TXNS: usize = 500;

/// How long each of [`TXNS`] transactions, one after the other, took to be answered:
/// sorted.
async fn timed<M: MetaBackend>(meta: &M) -> Vec<Duration> {
    let mut times = Vec::with_capacity(TXNS);
    for n in 0..TXNS {
        let txn = Txn::new(
            Vec::new(),
            vec![Write::Put(format!("key {n}").into_bytes(), vec![7; 64])],
        );
        let start = Instant::now();
        meta.txn(txn).await.unwrap();
        times.push(start.elapsed());
    }
    times.sort_unstable();
    times
}

/// The times, as a line: the median, the 99th percentile and the mean, in milliseconds.
fn line(times: &[Duration]) -> String {
    let at = |quantile: f64| {
        let last = times.len() - 1;
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "an index into a short list"
        )]
        let index = ((last as f64) * quantile).round() as usize;
        times[index.min(last)].as_secs_f64() * 1000.0
    };
    let total: Duration = times.iter().sum();
    #[allow(clippy::cast_precision_loss, reason = "a short list")]
    let mean = total.as_secs_f64() * 1000.0 / times.len() as f64;
    format!(
        "p50 {:.3} ms, p99 {:.3} ms, mean {mean:.3} ms",
        at(0.5),
        at(0.99)
    )
}

async fn plain(env: RealEnv, dir: &Path) -> Vec<Duration> {
    let meta = LocalMeta::open(env, &dir.join("plain"), LocalOptions::default())
        .await
        .unwrap();
    let times = timed(&meta).await;
    meta.close().await.unwrap();
    times
}

async fn group(env: RealEnv, dir: &Path) -> Vec<Duration> {
    let group = RaftMeta::open(env, &dir.join("group"), GroupOptions::new(1))
        .await
        .unwrap();
    let times = timed(&group).await;
    group.close().await.unwrap();
    times
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn one_transaction_alone() {
    let env = RealEnv::new();
    let dir = scratch_dir(&env);
    let (plain, group) = runtime().block_on(async {
        let plain = plain(env.clone(), &dir).await;
        let group = group(env.clone(), &dir).await;
        (plain, group)
    });
    remove_tree(&env, &dir);
    println!(
        "one transaction alone, {TXNS} in a row, each durable when answered:\n  \
         a plain store: {}\n  a group of one voter: {}",
        line(&plain),
        line(&group)
    );
}
