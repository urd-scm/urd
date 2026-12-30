//! How much the network costs a call: the same calls on a repository in process and through
//! a client and a server on the loopback, timed. Run by hand, built for release:
//!
//! ```text
//! cargo test --release -p urd-rpc --test it -- --ignored --nocapture speed:: --skip _speed::
//! ```
//!
//! It prints each timing against its budget: a call through the loopback should cost at most
//! one and a half times the call in process plus half a millisecond, and a question for a
//! reference at most 0.3 ms at the median and 1 ms at the 99th percentile. It measures, and
//! fails only if a call fails: timings on a shared machine vary too much for a verdict.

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
    reason = "timings in microseconds, for a person to read"
)]

use crate::common;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use common::{Repo, Server, changeset, content, encoded, path, write};
use tokio::time::Instant;
use urd_engine::{RefName, RefRules, RepoApi, WorkspaceName};
use urd_env::RealEnv;
use urd_types::changeset::{Changeset, FileChange, FileChanges};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::path::RepoPath;

/// The files of the large directory.
const FILES: u64 = 5_000;

/// The times `measure` makes a call before it times it.
const WARM: usize = 20;

/// Times `call` `times` times, after a warm-up: each duration, sorted.
async fn measure<F, Fut>(times: usize, mut call: F) -> Vec<Duration>
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = ()>,
{
    for i in 0..WARM {
        call(i).await;
    }
    let mut durations = Vec::with_capacity(times);
    for i in 0..times {
        let start = Instant::now();
        call(WARM + i).await;
        durations.push(start.elapsed());
    }
    durations.sort();
    durations
}

/// The duration at `quantile` of sorted `durations`.
fn at(durations: &[Duration], quantile: f64) -> Duration {
    let index = ((durations.len() - 1) as f64 * quantile).round() as usize;
    durations[index]
}

fn micros(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e6
}

/// Prints the medians of a call in process and through the loopback, and whether the second
/// is within its budget.
fn compare(what: &str, local: &[Duration], remote: &[Duration]) {
    let (local, remote) = (at(local, 0.5), at(remote, 0.5));
    let budget = local.mul_f64(1.5) + Duration::from_micros(500);
    let within = remote <= budget;
    println!(
        "{what:<36} in process {:>9.1} µs   loopback {:>9.1} µs   budget {:>9.1} µs   {}",
        micros(local),
        micros(remote),
        micros(budget),
        if within { "ok" } else { "OVER" }
    );
}

/// Brings `repo` to a changeset whose directory `big` holds [`FILES`] files, under a ref
/// `main`: gives the changeset.
async fn fill(repo: &impl RepoApi) -> ChangesetId {
    let contents: Vec<Vec<u8>> = (0..FILES).map(|n| content(100_000 + n)).collect();
    for chunk in contents.chunks(1_000) {
        repo.put_contents(chunk.to_vec()).await.unwrap();
    }
    let root = changeset(&[], [(path("a"), write(&content(1)))].into(), 0);
    repo.put_contents(vec![content(1)]).await.unwrap();
    let (root_bytes, root_id) = encoded(&root);
    let changes: BTreeMap<RepoPath, FileChange> = (0..FILES)
        .map(|n| (path(&format!("big/f{n:05}")), write(&content(100_000 + n))))
        .collect();
    let mut nodes = Vec::new();
    let built = FileChanges::build(&[root_id], &changes, |node| nodes.push(node.bytes)).unwrap();
    repo.put_change_lists(nodes).await.unwrap();
    let mut large: Changeset = changeset(&[root_id], BTreeMap::new(), 1);
    large.file_changes = built.file_changes;
    let (large_bytes, large_id) = encoded(&large);
    let workspace = WorkspaceName::default_workspace();
    repo.create_changesets(&workspace, vec![root_bytes, large_bytes], 1)
        .await
        .unwrap();
    repo.make_ref(
        &RefName::new("main").unwrap(),
        large_id,
        RefRules::default(),
    )
    .await
    .unwrap();
    large_id
}

/// Times each call of the budgets on `repo`: a reference, a question for 1,024 ids, a put
/// of 1,024 small contents, and a page of a large directory.
async fn timings(repo: &impl RepoApi, head: ChangesetId, seed: u64) -> [Vec<Duration>; 4] {
    let main = RefName::new("main").unwrap();
    let reference = measure(5_000, |_| async {
        repo.reference(&main).await.unwrap().unwrap();
    })
    .await;
    let ids: Vec<ContentId> = (0..1_024)
        .map(|n| ContentId::of(&content(100_000 + n * 3)))
        .collect();
    let has = measure(200, |_| async {
        repo.has_contents(&ids).await.unwrap();
    })
    .await;
    let put = measure(100, |i| {
        let batch: Vec<Vec<u8>> = (0..1_024_u64)
            .map(|n| {
                let mut bytes = content(seed + (i as u64) * 10_000 + n);
                bytes.resize(100, b'.');
                bytes
            })
            .collect();
        async move {
            repo.put_contents(batch).await.unwrap();
        }
    })
    .await;
    let big = path("big");
    let list = measure(100, |_| async {
        let listing = repo.list_dir(head, Some(&big), None, 1_000).await.unwrap();
        assert_eq!(listing.entries.len(), 1_000);
    })
    .await;
    [reference, has, put, list]
}

#[test]
#[ignore = "timings: run by hand, built for release"]
fn the_cost_of_a_call_through_the_loopback() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let env = RealEnv::new();
        let local = Repo::new(env.clone()).await;
        let behind = Repo::new(env.clone()).await;
        let head = fill(&*local.engine).await;
        assert_eq!(fill(&*behind.engine).await, head);
        let server = Server::start(&env, vec![("mono", Arc::clone(&behind.engine))]).await;
        let remote = server.client(&env, "mono");

        let local = timings(&*local.engine, head, 1 << 30).await;
        let remote = timings(&remote, head, 1 << 40).await;

        let reference = &remote[0];
        let (p50, p99) = (at(reference, 0.5), at(reference, 0.99));
        println!(
            "reference through the loopback      p50 {:>9.1} µs   p99 {:>9.1} µs   (in process p50 {:.1} µs)",
            micros(p50),
            micros(p99),
            micros(at(&local[0], 0.5))
        );
        let within = p50 < Duration::from_micros(300) && p99 < Duration::from_millis(1);
        println!("{:>36} {}", "", if within { "ok" } else { "OVER" });
        for (i, what) in [
            "has_contents of 1,024 ids",
            "put_contents of 1,024 small contents",
            "list_dir of 1,000 of 5,000 entries",
        ]
        .iter()
        .enumerate()
        {
            compare(what, &local[i + 1], &remote[i + 1]);
        }
        server.stop().await;
    });
}
