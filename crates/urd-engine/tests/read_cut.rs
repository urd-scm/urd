//! The cost of reading the trees of a repository, as the constants of the cut laid them out: a
//! measurement, run by hand, printed and not asserted.
//!
//! It opens for reading the store `URD_READ_BENCH_STORE` names (`.urd/store`), and is skipped
//! without it. Run it with the constants the trees were written with (`URD_CUT`), since the
//! readers check every node against them:
//!
//! ```sh
//! URD_READ_BENCH_STORE=/path/to/.urd/store URD_READ_BENCH_AT=tag:v1.7.0 \
//!   cargo test --release -p urd-engine --test read_cut -- --ignored --nocapture
//! ```
//!
//! `URD_READ_BENCH_AT` names a changeset: `ref:NAME` or `tag:NAME` (`ref:main` if absent).
//! Of its tree, with every object read counted:
//!
//! - **the top directory** listed whole, and **`t`** listed whole (found from the top first);
//! - **one entry found**: `t/test-lib.sh`, from the top;
//! - **the files that differ** between the tree of its first parent and its own, and between
//!   the tree of its hundredth first-parent ancestor and its own.
//!
//! Each is run `URD_READ_BENCH_RUNS` times (25 by default): the objects and bytes read are
//! those of one run, the time the median of the runs.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a measurement of a real store on the real clock"
)]
#![allow(clippy::cast_precision_loss, reason = "times shown in milliseconds")]

use std::future::Future;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use urd_engine::{Engine, RefName, RepoApi};
use urd_env::RealEnv;
use urd_local::{Local, Options};
use urd_store::StoreFetch;
use urd_types::Hash;
use urd_types::id::{ChangesetId, TreeId};
use urd_types::shard::Fetch;
use urd_types::tree::{self, Entry};

/// A store that counts the objects and bytes it gives.
struct Counting<F> {
    inner: F,
    objects: u64,
    bytes: u64,
}

impl<F: Fetch> Fetch for Counting<F> {
    type Error = F::Error;

    fn fetch(
        &mut self,
        hash: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Self::Error>> + Send {
        let get = self.inner.fetch(hash);
        let (objects, bytes) = (&mut self.objects, &mut self.bytes);
        async move {
            let found = get.await?;
            *objects += 1;
            *bytes += found.as_ref().map_or(0, |found| found.len() as u64);
            Ok(found)
        }
    }
}

/// What one measure read, and its median time.
struct Measure {
    objects: u64,
    bytes: u64,
    items: u64,
    median: Duration,
}

fn ms(time: Duration) -> f64 {
    time.as_secs_f64() * 1_000.0
}

fn load() -> String {
    std::fs::read_to_string("/proc/loadavg").map_or_else(
        |_| "unknown".to_owned(),
        |load| {
            load.split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ")
        },
    )
}

/// The changeset `at` names: `ref:NAME` or `tag:NAME`.
async fn changeset<A: RepoApi>(api: &A, at: &str) -> ChangesetId {
    let (kind, name) = at.split_once(':').unwrap();
    let name = RefName::new(name).unwrap();
    match kind {
        "ref" => api.reference(&name).await.unwrap().unwrap().head,
        "tag" => api.tag(&name).await.unwrap().unwrap().changeset,
        _ => panic!("`{at}` is not ref:NAME or tag:NAME"),
    }
}

/// Runs `work` `runs` times on a fresh counting store over `local`, and gives what one run
/// read and the median time.
async fn measure<'a, B, W, Fut>(local: &'a B, runs: usize, mut work: W) -> Measure
where
    B: urd_store::ObjectBackend,
    W: FnMut(Counting<StoreFetch<'a, B>>) -> Fut,
    Fut: Future<Output = (u64, u64, u64)>,
{
    let mut times = Vec::with_capacity(runs);
    let mut last = (0, 0, 0);
    for _ in 0..runs {
        let counting = Counting {
            inner: StoreFetch::new(local),
            objects: 0,
            bytes: 0,
        };
        let start = Instant::now();
        last = work(counting).await;
        times.push(start.elapsed());
    }
    times.sort();
    Measure {
        objects: last.0,
        bytes: last.1,
        items: last.2,
        median: times[times.len() / 2],
    }
}

/// Lists the directory `tree` whole: objects, bytes, entries.
async fn list<F: Fetch>(tree: TreeId, mut fetch: Counting<F>) -> (u64, u64, u64) {
    let mut entries = 0;
    {
        let mut walk = tree::entries_async(tree, &mut fetch);
        while let Some(entry) = walk.next().await {
            assert!(entry.is_ok(), "a tree read");
            entries += 1;
        }
    }
    (fetch.objects, fetch.bytes, entries)
}

/// The tree of the directory `name` of `root`.
async fn dir<F: Fetch>(root: TreeId, name: &str, fetch: &mut Counting<F>) -> TreeId {
    match tree::lookup_async(root, name, fetch).await {
        Ok(Some(Entry::Dir { tree, .. })) => tree,
        _ => panic!("no directory `{name}`"),
    }
}

/// The files that differ between two trees: objects, bytes, files.
async fn diff<F: Fetch>(before: TreeId, after: TreeId, mut fetch: Counting<F>) -> (u64, u64, u64) {
    let mut files = 0;
    {
        let mut diff = tree::diff_files_async(Some(before), Some(after), &mut fetch);
        while let Some(item) = diff.next().await {
            assert!(item.is_ok(), "a diff read");
            files += 1;
        }
    }
    (fetch.objects, fetch.bytes, files)
}

fn print(what: &str, measure: &Measure) {
    println!(
        "| {what} | {} | {} | {} | {:.3} |",
        measure.objects,
        measure.bytes,
        measure.items,
        ms(measure.median)
    );
    println!(
        "READ\t{what}\t{}\t{}\t{}\t{:.6}",
        measure.objects,
        measure.bytes,
        measure.items,
        ms(measure.median)
    );
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn reading_the_trees_of_a_repository() {
    let Some(store) = std::env::var_os("URD_READ_BENCH_STORE").map(PathBuf::from) else {
        eprintln!("URD_READ_BENCH_STORE is not set: nothing to measure");
        return;
    };
    let at = std::env::var("URD_READ_BENCH_AT").unwrap_or_else(|_| "ref:main".to_owned());
    let runs: usize = std::env::var("URD_READ_BENCH_RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(25);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let env = RealEnv::new();
        let local = Local::open_reading(env.clone(), &store, Options::default())
            .await
            .unwrap();
        let engine = Engine::open(env, local.clone(), local.meta().clone())
            .await
            .unwrap();
        let head = changeset(&engine, &at).await;
        let root = engine.root_tree(head).await.unwrap();
        let parent = engine
            .first_parent_ancestor(head, 1)
            .await
            .unwrap()
            .unwrap();
        let far = engine
            .first_parent_ancestor(head, 100)
            .await
            .unwrap()
            .unwrap();
        let parent_root = engine.root_tree(parent).await.unwrap();
        let far_root = engine.root_tree(far).await.unwrap();

        println!(
            "reading {at} of {} ({} runs), URD_CUT={:?}, load {}",
            store.display(),
            runs,
            std::env::var("URD_CUT").ok(),
            load()
        );
        println!("| measure | objects | bytes | items | median ms |");
        println!("|---|---|---|---|---|");
        let top = measure(&local, runs, |fetch| list(root, fetch)).await;
        print("list the top", &top);
        let t = measure(&local, runs, |mut fetch| async move {
            let t = dir(root, "t", &mut fetch).await;
            list(t, fetch).await
        })
        .await;
        print("list t (from the top)", &t);
        let find = measure(&local, runs, |mut fetch| async move {
            let t = dir(root, "t", &mut fetch).await;
            let found = tree::lookup_async(t, "test-lib.sh", &mut fetch).await;
            assert!(matches!(found, Ok(Some(_))), "t/test-lib.sh is found");
            (fetch.objects, fetch.bytes, 1)
        })
        .await;
        print("find t/test-lib.sh", &find);
        let near = measure(&local, runs, |fetch| diff(parent_root, root, fetch)).await;
        print("diff with the first parent", &near);
        let wide = measure(&local, runs, |fetch| diff(far_root, root, fetch)).await;
        print("diff with the 100th first parent", &wide);
        println!("  load after {}", load());
        local.close().await.unwrap();
    });
}
