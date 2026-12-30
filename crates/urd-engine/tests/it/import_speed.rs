//! The time of what an import writes, on a real disk: 1,000 changesets of one changed file
//! each, on a tree of 10,000 files, made known in batches of 100 then mapped, in a session
//! of `urd-local` that defers durability to one barrier at the end. A measurement, run by
//! hand in release:
//!
//! ```text
//! cargo test --release -p urd-engine --test it -- --ignored --nocapture import_speed::
//! ```
//!
//! The repository is made under the build's folder for tests (`CARGO_TARGET_TMPDIR`), and
//! removed after each run. `URD_IMPORT_RUNS` sets the runs (3 by default).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a measurement, which may panic on a failure"
)]

use crate::common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use tokio::time::Instant;

use common::{build_changes, changeset, encoded, path};
use urd_engine::{Engine, RepoApi, SourceId, SourceName};
use urd_env::RealEnv;
use urd_local::{Local, Options};
use urd_meta::MemMeta;
use urd_store::MemObjects;
use urd_types::Hash;
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::{ChangesetId, ContentId};

/// The files of the tree, in 100 directories.
const FILES: u64 = 10_000;
/// The changesets made known and mapped.
const CHANGESETS: u64 = 1_000;
/// The changesets of a batch.
const BATCH: u64 = 100;

fn content(n: u64) -> Vec<u8> {
    format!("contents {n}\n").into_bytes()
}

fn write(n: u64) -> FileChange {
    let bytes = content(n);
    FileChange::Change {
        content: ContentId::of(&bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
        copy_from: None,
    }
}

fn file(n: u64) -> urd_types::path::RepoPath {
    path(&format!("d{:02}/f{:04}", n % 100, n % FILES))
}

/// The time of each part of one run.
#[derive(Debug, Default)]
struct Run {
    contents: Duration,
    changesets: Duration,
    map: Duration,
    barrier: Duration,
}

impl Run {
    fn total(&self) -> Duration {
        self.contents + self.changesets + self.map + self.barrier
    }
}

async fn one_run(dir: &std::path::Path) -> Run {
    let env = RealEnv::new();
    let local = Local::init(env.clone(), dir, Options::default().with_defer(true))
        .await
        .unwrap();
    let (engine, _) = Engine::init(env, local.clone(), local.meta().clone())
        .await
        .unwrap();
    let (root, source) = setup(&engine).await;
    // Made durable first: not timed.
    local.barrier().await.unwrap();
    let mut run = import(&engine, root, &source).await;
    let start = Instant::now();
    local.barrier().await.unwrap();
    run.barrier = start.elapsed();
    local.close().await.unwrap();
    run
}

/// The same over the stores in memory: what the engine computes, without a disk.
async fn one_run_in_memory() -> Run {
    let (engine, _) = Engine::init(RealEnv::new(), MemObjects::new(), MemMeta::new())
        .await
        .unwrap();
    let (root, source) = setup(&engine).await;
    import(&engine, root, &source).await
}

/// The tree of 10,000 files, made known, and the source declared: its root changeset, and
/// the source.
async fn setup<A: RepoApi>(engine: &A) -> (ChangesetId, SourceName) {
    let contents: Vec<_> = (0..FILES).map(content).collect();
    for chunk in contents.chunks(1_000) {
        engine.put_contents(chunk.to_vec()).await.unwrap();
    }
    let base: BTreeMap<_, _> = (0..FILES).map(|n| (file(n), write(n))).collect();
    let (file_changes, nodes) = build_changes(&[], &base);
    for chunk in nodes.chunks(1_000) {
        let nodes = chunk.iter().map(|node| node.bytes.clone()).collect();
        engine.put_change_lists(nodes).await.unwrap();
    }
    let mut root = changeset(&[], BTreeMap::new(), 0);
    root.file_changes = file_changes;
    let (root_bytes, root_id) = encoded(&root);
    engine.put_changesets(vec![root_bytes]).await.unwrap();
    let source = SourceName::new("git").unwrap();
    engine
        .declare_source(&source, Hash::from_bytes([1; 32]))
        .await
        .unwrap();
    (root_id, source)
}

/// 1,000 changesets on a line from `root`, each writing one file anew, made known in
/// batches and mapped from `source`: timed.
async fn import<A: RepoApi>(engine: &A, root: ChangesetId, source: &SourceName) -> Run {
    let mut tip = root;
    let mut run = Run::default();
    for b in 0..CHANGESETS / BATCH {
        let numbers: Vec<u64> = (b * BATCH..(b + 1) * BATCH).collect();
        let mut batch = Vec::new();
        let mut ids = Vec::new();
        for &n in &numbers {
            let made = changeset(
                &[tip],
                [(file(n * 7), write(FILES + n))].into(),
                i64::try_from(n + 1).unwrap(),
            );
            let (bytes, id) = encoded(&made);
            batch.push(bytes);
            ids.push(id);
            tip = id;
        }
        let new: Vec<_> = numbers.iter().map(|&n| content(FILES + n)).collect();
        let entries = numbers
            .iter()
            .zip(&ids)
            .map(|(&n, &id)| (SourceId::new(n.to_be_bytes().to_vec()).unwrap(), id))
            .collect();
        let start = Instant::now();
        engine.put_contents(new).await.unwrap();
        run.contents += start.elapsed();
        let start = Instant::now();
        let made = engine.put_changesets(batch).await.unwrap();
        run.changesets += start.elapsed();
        assert_eq!(made, ids);
        let start = Instant::now();
        engine.map_ids(source, entries).await.unwrap();
        run.map += start.elapsed();
    }
    run
}

/// Prints `run` and its time per changeset; gives its total.
fn report(run: &Run) -> Duration {
    let total = run.total();
    println!(
        "{CHANGESETS} changesets: {total:?}, {:.3} ms each ({run:?})",
        total.as_secs_f64() * 1_000.0 / f64::from(u32::try_from(CHANGESETS).unwrap())
    );
    total
}

/// The number of runs to make: `URD_IMPORT_RUNS`, 3 by default.
fn runs() -> u32 {
    std::env::var("URD_IMPORT_RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(3)
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_thousand_changesets_made_known_and_mapped_in_memory() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut totals: Vec<Duration> = (0..runs())
        .map(|_| report(&runtime.block_on(one_run_in_memory())))
        .collect();
    totals.sort();
    println!("median in memory: {:?}", totals[totals.len() / 2]);
}

#[test]
#[ignore = "a measurement on a real disk, run by hand in release"]
#[allow(
    clippy::disallowed_methods,
    reason = "removes the repository it measured, outside any repository's own files"
)]
fn a_thousand_changesets_made_known_and_mapped_on_a_real_disk() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("import-speed");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut totals = Vec::new();
    for _ in 0..runs() {
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        let run = runtime.block_on(one_run(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
        totals.push(report(&run));
    }
    totals.sort();
    println!("median: {:?}", totals[totals.len() / 2]);
}
