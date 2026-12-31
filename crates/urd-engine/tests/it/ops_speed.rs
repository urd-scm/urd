//! The time of the changesets the repository makes, on a server's store: a revert and a
//! graft of a changeset of 10 files onto a head 1,000 changesets later, whose changes are
//! disjoint from it, and a commit of 10 small files given whole. The history has 10,000
//! files in 100 directories, each changeset after the first writing 10 of them; it is put
//! first, untimed, over `urd-local` with every write durable, as a server opens its
//! repositories. A measurement, run by hand in release:
//!
//! ```text
//! cargo test --release -p urd-engine --test it -- --ignored --nocapture ops_speed::
//! ```
//!
//! The repository is made under `URD_OPS_DIR` if it is set, else under the build's folder
//! for tests (`CARGO_TARGET_TMPDIR`), and removed after each run. `URD_OPS_RUNS` sets the
//! runs (5 by default); each times every call once, on a workspace of its own made at the
//! head. The same is done in memory too, which shows what the engine computes without a
//! disk. Beside them, as what a store's writes cost whoever builds the changeset, the
//! creation of a changeset of 10 small files that a client built, its contents put before.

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

use common::{build_changes, changeset, encoded, path, ws};
use urd_engine::{CommitFiles, Contents, Edit, Engine, Graft, RepoApi, Revert};
use urd_env::RealEnv;
use urd_local::{Local, Options};
use urd_meta::MemMeta;
use urd_store::MemObjects;
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::path::RepoPath;

/// The files of the first changeset.
const FILES: usize = 10_000;
/// The changesets after the one reverted.
const LATER: usize = 1_000;
/// The files each changeset after the first writes.
const WRITTEN: usize = 10;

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

/// The history: the contents and the nodes to put, the changesets, parents first; the
/// changeset reverted, of the line; the one grafted, off it; the head of the line; and for
/// each run, a changeset of 10 small files on the head, which a client built, not put.
struct History {
    contents: Vec<Vec<u8>>,
    nodes: Vec<Vec<u8>>,
    changesets: Vec<Vec<u8>>,
    reverted: ChangesetId,
    grafted: ChangesetId,
    head: ChangesetId,
    built: Vec<Vec<u8>>,
}

/// What a history puts: the contents, the nodes of the lists of changes, the changesets.
#[derive(Default)]
struct Parts {
    contents: Vec<Vec<u8>>,
    nodes: Vec<Vec<u8>>,
    changesets: Vec<Vec<u8>>,
}

/// The changeset on `parents` writing the files `files` at `version`, added to `parts`.
fn add(parts: &mut Parts, parents: &[ChangesetId], files: &[usize], version: usize) -> ChangesetId {
    let mut changes = BTreeMap::new();
    for &n in files {
        let bytes = text(n, version);
        changes.insert(file(n), write(&bytes));
        parts.contents.push(bytes);
    }
    let (file_changes, made) = build_changes(parents, &changes);
    parts.nodes.extend(made.into_iter().map(|node| node.bytes));
    let mut made = changeset(parents, BTreeMap::new(), i64::try_from(version).unwrap());
    made.file_changes = file_changes;
    let (bytes, id) = encoded(&made);
    parts.changesets.push(bytes);
    id
}

fn history() -> History {
    let mut parts = Parts::default();
    let first = add(&mut parts, &[], &(0..FILES).collect::<Vec<_>>(), 0);
    // The changesets reverted and grafted write files 0 to 9 and 10 to 19; those after
    // them, files drawn at random from the others.
    let reverted = add(&mut parts, &[first], &(0..WRITTEN).collect::<Vec<_>>(), 1);
    let grafted = add(
        &mut parts,
        &[first],
        &(WRITTEN..2 * WRITTEN).collect::<Vec<_>>(),
        2,
    );
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut head = reverted;
    for version in 3..3 + LATER {
        let files: Vec<usize> = (0..WRITTEN)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                2 * WRITTEN + usize::try_from(seed % (FILES - 2 * WRITTEN) as u64).unwrap()
            })
            .collect();
        head = add(&mut parts, &[head], &files, version);
    }
    let built = (0..runs())
        .map(|run| {
            let mut changes = BTreeMap::new();
            for n in 0..WRITTEN {
                let bytes = format!("a file a client built, {n}, of run {run}\n").into_bytes();
                changes.insert(path(&format!("built/{n}.txt")), write(&bytes));
                parts.contents.push(bytes);
            }
            let (file_changes, made) = build_changes(&[head], &changes);
            parts.nodes.extend(made.into_iter().map(|node| node.bytes));
            let millis = i64::try_from(10_000 + run).unwrap();
            let mut made = changeset(&[head], BTreeMap::new(), millis);
            made.file_changes = file_changes;
            encoded(&made).0
        })
        .collect();
    History {
        contents: parts.contents,
        nodes: parts.nodes,
        changesets: parts.changesets,
        reverted,
        grafted,
        head,
        built,
    }
}

/// Puts `history` through `engine`, untimed.
async fn put<A: RepoApi>(engine: &A, history: &History) {
    for chunk in history.contents.chunks(1_000) {
        engine.put_contents(chunk.to_vec()).await.unwrap();
    }
    for chunk in history.nodes.chunks(1_000) {
        engine.put_change_lists(chunk.to_vec()).await.unwrap();
    }
    for wave in history.changesets.chunks(128) {
        engine.put_changesets(wave.to_vec()).await.unwrap();
    }
}

/// The times of a revert, a graft, a commit of files and the creation of a changeset a
/// client built, each on a workspace of its own made at the head of `history`, the `run`th.
async fn timed<A: RepoApi>(engine: &A, history: &History, run: usize) -> [Duration; 4] {
    let at_head = |what: &str| ws(&format!("{what}-{run}"));
    let mut versions = Vec::new();
    for what in ["revert", "graft", "files", "built"] {
        let made = engine
            .make_workspace(&at_head(what), Some(history.head), None)
            .await
            .unwrap();
        versions.push(made.workspace().version);
    }
    let start = Instant::now();
    let reverted = engine
        .revert(Revert {
            workspace: at_head("revert"),
            expected: versions[0],
            changeset: history.reverted,
            parent: None,
            author: None,
            land: None,
        })
        .await
        .unwrap();
    let revert = start.elapsed();
    assert_eq!(reverted.merged.len(), 0);
    let start = Instant::now();
    engine
        .graft(Graft {
            workspace: at_head("graft"),
            expected: versions[1],
            changeset: history.grafted,
            parent: None,
            land: None,
        })
        .await
        .unwrap();
    let graft = start.elapsed();
    let edits: BTreeMap<RepoPath, Edit> = (0..WRITTEN)
        .map(|n| {
            let bytes = format!("a small file, {n}, of run {run}\n").into_bytes();
            let edit = Edit::Put {
                contents: Contents::Bytes(bytes),
                kind: FileKind::Regular,
            };
            (path(&format!("new/{n}.txt")), edit)
        })
        .collect();
    let start = Instant::now();
    engine
        .commit_files(CommitFiles {
            workspace: at_head("files"),
            expected: versions[2],
            base: None,
            edits,
            message: "ten small files".to_owned(),
            author: None,
            land: None,
            agent: None,
        })
        .await
        .unwrap();
    let files = start.elapsed();
    let start = Instant::now();
    engine
        .create_changesets(
            &at_head("built"),
            vec![history.built[run].clone()],
            versions[3],
        )
        .await
        .unwrap();
    [revert, graft, files, start.elapsed()]
}

/// The folder of the runs on a disk.
fn folder() -> PathBuf {
    std::env::var_os("URD_OPS_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ops-speed"),
        |dir| PathBuf::from(dir).join("urd-ops-speed"),
    )
}

/// The number of runs to make: `URD_OPS_RUNS`, 5 by default.
fn runs() -> usize {
    std::env::var("URD_OPS_RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(5)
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

/// Prints the medians of `times`, measured `where_`.
fn report(where_: &str, times: &[[Duration; 4]]) {
    let of = |call: usize| median(times.iter().map(|run| run[call]).collect());
    println!(
        "{where_}: revert {:?}, graft {:?}, commit of {WRITTEN} files {:?}, creation of a \
         changeset a client built {:?} (medians of {})",
        of(0),
        of(1),
        of(2),
        of(3),
        times.len()
    );
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_revert_a_graft_and_a_commit_of_files_made_by_a_server() {
    let history = history();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let dir = folder();
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    let on_disk: Vec<[Duration; 4]> = runtime.block_on(async {
        let env = RealEnv::new();
        let local = Local::init(env.clone(), &dir, Options::default())
            .await
            .unwrap();
        let (engine, _) = Engine::init(env, local.clone(), local.meta().clone())
            .await
            .unwrap();
        put(&engine, &history).await;
        let mut times = Vec::new();
        for run in 0..runs() {
            let took = timed(&engine, &history, run).await;
            println!("run {run} on {}: {took:?} (load {})", dir.display(), load());
            times.push(took);
        }
        local.close().await.unwrap();
        times
    });
    std::fs::remove_dir_all(&dir).unwrap();
    let in_memory: Vec<[Duration; 4]> = runtime.block_on(async {
        let (engine, _) = Engine::init(RealEnv::new(), MemObjects::new(), MemMeta::new())
            .await
            .unwrap();
        put(&engine, &history).await;
        let mut times = Vec::new();
        for run in 0..runs() {
            times.push(timed(&engine, &history, run).await);
        }
        times
    });
    report("on disk", &on_disk);
    report("in memory", &in_memory);
}
