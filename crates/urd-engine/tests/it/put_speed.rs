//! The time of a put of changesets as a publish makes it on a server: 1,000 changesets, the
//! first writing 10,000 files in 100 directories, each after it writing 10 files drawn at
//! random, made known in batches of 128, over `urd-local` with every write durable, as a
//! server opens its repositories. The contents and the nodes of the lists of changes are put
//! first, untimed: a publish sends them before the changesets. A measurement, run by hand in
//! release:
//!
//! ```text
//! cargo test --release -p urd-engine --test it -- --ignored --nocapture put_speed::
//! ```
//!
//! The repository is made under `URD_PUT_DIR` if it is set, else under the build's folder for
//! tests (`CARGO_TARGET_TMPDIR`), and removed after each run. `URD_PUT_RUNS` sets the runs (3
//! by default). The same history is put in memory too, which shows what the engine computes
//! without a disk.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a measurement, which may panic on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "a measurement on the real disk, in a folder the environment may name"
)]

use crate::common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use tokio::time::Instant;

use common::{build_changes, changeset, encoded, path};
use urd_engine::{Engine, RepoApi};
use urd_env::RealEnv;
use urd_local::{Local, Options};
use urd_meta::MemMeta;
use urd_store::MemObjects;
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::path::RepoPath;

/// The files of the first changeset.
const FILES: usize = 10_000;
/// The changesets.
const CHANGESETS: usize = 1_000;
/// The files each changeset after the first writes.
const WRITTEN: usize = 10;
/// The changesets of a call, as a publish sends them.
const WAVE: usize = 128;

/// The text of the file `n` at the version `version`.
fn text(n: usize, version: usize) -> Vec<u8> {
    format!("file {n}, version {version}\n")
        .repeat(16 + n % 64)
        .into_bytes()
}

/// The path of the file `n`.
fn file(n: usize) -> RepoPath {
    path(&format!("d{:02}/f{n:05}.txt", n % 100))
}

fn write(bytes: &[u8]) -> FileChange {
    FileChange::Change {
        content: ContentId::of(bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
        copy_from: None,
    }
}

/// The history: the contents to put, the nodes of the lists of changes, and the encoded
/// changesets, parents first.
struct History {
    contents: Vec<Vec<u8>>,
    nodes: Vec<Vec<u8>>,
    changesets: Vec<Vec<u8>>,
    ids: Vec<ChangesetId>,
}

fn history() -> History {
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut contents = Vec::new();
    let mut nodes = Vec::new();
    let mut changesets = Vec::new();
    let mut ids = Vec::new();
    let mut parent: Option<ChangesetId> = None;
    for version in 0..CHANGESETS {
        let files: Vec<usize> = if version == 0 {
            (0..FILES).collect()
        } else {
            (0..WRITTEN)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    usize::try_from(seed % FILES as u64).unwrap()
                })
                .collect()
        };
        let mut changes = BTreeMap::new();
        for n in files {
            let bytes = text(n, version);
            changes.insert(file(n), write(&bytes));
            contents.push(bytes);
        }
        let parents: Vec<ChangesetId> = parent.into_iter().collect();
        let (file_changes, made) = build_changes(&parents, &changes);
        nodes.extend(made.into_iter().map(|node| node.bytes));
        let mut made = changeset(&parents, BTreeMap::new(), i64::try_from(version).unwrap());
        made.file_changes = file_changes;
        let (bytes, id) = encoded(&made);
        changesets.push(bytes);
        ids.push(id);
        parent = Some(id);
    }
    History {
        contents,
        nodes,
        changesets,
        ids,
    }
}

/// Puts the contents and the nodes of `history` through `engine`, untimed, then its
/// changesets in waves: the time of the changesets.
async fn put<A: RepoApi>(engine: &A, history: &History) -> Duration {
    for chunk in history.contents.chunks(1_000) {
        engine.put_contents(chunk.to_vec()).await.unwrap();
    }
    for chunk in history.nodes.chunks(1_000) {
        engine.put_change_lists(chunk.to_vec()).await.unwrap();
    }
    let start = Instant::now();
    for (wave, ids) in history
        .changesets
        .chunks(WAVE)
        .zip(history.ids.chunks(WAVE))
    {
        let made = engine.put_changesets(wave.to_vec()).await.unwrap();
        assert_eq!(made, ids);
    }
    start.elapsed()
}

/// The folder of the runs on a disk.
fn folder() -> PathBuf {
    std::env::var_os("URD_PUT_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("put-speed"),
        |dir| PathBuf::from(dir).join("urd-put-speed"),
    )
}

/// The number of runs to make: `URD_PUT_RUNS`, 3 by default.
fn runs() -> usize {
    std::env::var("URD_PUT_RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(3)
}

/// The load of the machine: the averages over 1, 5 and 15 minutes.
fn load() -> String {
    std::fs::read_to_string("/proc/loadavg").map_or_else(
        |_| "unknown".to_owned(),
        |text| {
            text.split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ")
        },
    )
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_publish_of_a_thousand_changesets_put_on_a_server() {
    let history = history();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let dir = folder();
    let mut on_disk = Vec::new();
    let mut in_memory = Vec::new();
    for run in 0..runs() {
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        let took = runtime.block_on(async {
            let env = RealEnv::new();
            let local = Local::init(env.clone(), &dir, Options::default())
                .await
                .unwrap();
            let (engine, _) = Engine::init(env, local.clone(), local.meta().clone())
                .await
                .unwrap();
            let took = put(&engine, &history).await;
            local.close().await.unwrap();
            took
        });
        std::fs::remove_dir_all(&dir).unwrap();
        println!("run {run} on {}: {took:?} (load {})", dir.display(), load());
        on_disk.push(took);
        let took = runtime.block_on(async {
            let (engine, _) = Engine::init(RealEnv::new(), MemObjects::new(), MemMeta::new())
                .await
                .unwrap();
            put(&engine, &history).await
        });
        println!("run {run} in memory: {took:?} (load {})", load());
        in_memory.push(took);
    }
    println!(
        "{CHANGESETS} changesets put: median {:?} on disk, {:?} in memory",
        median(on_disk),
        median(in_memory)
    );
}
