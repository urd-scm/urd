//! The costs of bubbles on a server, over `urd-local` deferring durability to a barrier at
//! the end of each call, as `urdd` opens its repositories and answers its calls, in a
//! history of 10,000 files in 100 directories:
//!
//! - the making of a workspace with a bubble, and of one without, as made before bubbles;
//! - a commit of one changeset writing 10 of those files, its contents, its lists of
//!   changes and the changeset, three calls, in a workspace with a bubble and in one
//!   without: the first in the workspace, [`AFTER_MAKING`] after its making, as an agent
//!   writes its files between, whose bubble's store the making made aside, and the next;
//! - the land of such a changeset onto the ref it starts at, and onto the ref one land
//!   ahead, from each of the two: what the bubble's adds is the promotion;
//! - the drop of 1,000 workspaces, each with a bubble holding a commit, past the expiry set
//!   on each, as a server drops them; then the sweep of their bubbles; then 100 deletions,
//!   one call each, each beside another task that reads the ref and a content again and
//!   again: the longest of those reads is the pause they made.
//!
//! A measurement, run by hand in release:
//!
//! ```text
//! cargo test --release -p urd-engine --test it -- --ignored --nocapture bubble_speed::
//! ```
//!
//! The repository is made under `URD_BUBBLE_DIR` if it is set, else under the build's
//! folder for tests (`CARGO_TARGET_TMPDIR`), and removed after the run. `URD_BUBBLE_RUNS`
//! sets the runs of each commit and land (21 by default), of which the median is given:
//! each run with bubbles follows one without, so that both meet the disk alike.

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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::time::Instant;

use common::{build_changes, changeset, encoded, path};
use urd_engine::state::{WorkspaceRecord, decode_workspace, encode_workspace, workspace_key};
use urd_engine::{Engine, LandRequest, RefName, RefRules, RepoApi, WorkspaceName};
use urd_env::RealEnv;
use urd_local::{Local, Options};
use urd_meta::{MetaBackend, Txn, Write};
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::path::RepoPath;

/// A repository as a server holds it: the engine measured, over `urd-local` deferring
/// durability, whose metadata store is `M`.
struct Server<M> {
    engine: Engine<RealEnv, Local<RealEnv>, M>,
    meta: M,
    local: Local<RealEnv>,
}

impl<M: MetaBackend> Server<M> {
    /// Ends a call as `urdd` does: once all it wrote is durable, which one barrier makes.
    async fn settle(&self) {
        self.local.barrier().await.unwrap();
    }
}

/// The files of the first changeset.
const FILES: usize = 10_000;
/// The files a commit writes.
const WRITTEN: usize = 10;
/// The workspaces dropped and swept.
const DROPPED: usize = 1_000;
/// The workspaces deleted one call at a time.
const DELETED: usize = 100;
/// The time between the making of a workspace and its first commit.
const AFTER_MAKING: Duration = Duration::from_millis(20);

/// The passes of commits and lands so far, which name their workspaces.
static PASS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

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

fn folder() -> PathBuf {
    std::env::var_os("URD_BUBBLE_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("bubble-speed"),
        |dir| PathBuf::from(dir).join("urd-bubble-speed"),
    )
}

fn runs() -> usize {
    std::env::var("URD_BUBBLE_RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(21)
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// The first changeset, of `FILES` files, put through `engine`, and `main` at it.
async fn history<M: MetaBackend>(server: &Server<M>) -> ChangesetId {
    let engine = &server.engine;
    let mut changes = BTreeMap::new();
    let mut contents = Vec::new();
    for n in 0..FILES {
        let bytes = format!("file {n}\n").repeat(4 + n % 16).into_bytes();
        changes.insert(file(n), write(&bytes));
        contents.push(bytes);
    }
    let (file_changes, nodes) = build_changes(&[], &changes);
    let mut first = changeset(&[], BTreeMap::new(), 0);
    first.file_changes = file_changes;
    let (bytes, id) = encoded(&first);
    for chunk in contents.chunks(1_000) {
        engine.put_contents(chunk.to_vec()).await.unwrap();
    }
    let nodes: Vec<Vec<u8>> = nodes.into_iter().map(|node| node.bytes).collect();
    for chunk in nodes.chunks(1_000) {
        engine.put_change_lists(chunk.to_vec()).await.unwrap();
    }
    engine.put_changesets(vec![bytes]).await.unwrap();
    engine
        .make_ref(&main_ref(), id, RefRules::default())
        .await
        .unwrap();
    server.settle().await;
    id
}

/// Makes the workspace `name` at the head of `main`, as made before bubbles if `old`, its
/// record written again in `meta`, the engine's: the workspace and its version.
async fn workspace<M: MetaBackend>(
    server: &Server<M>,
    name: &str,
    old: bool,
) -> (WorkspaceName, u64) {
    timed_workspace(server, name, old).await.0
}

/// [`workspace`], with the time of the making: the call that makes it with a bubble, or
/// the two that make it as made before bubbles.
async fn timed_workspace<M: MetaBackend>(
    server: &Server<M>,
    name: &str,
    old: bool,
) -> ((WorkspaceName, u64), Duration) {
    let (engine, meta) = (&server.engine, &server.meta);
    let workspace = WorkspaceName::new(name).unwrap();
    let head = engine.reference(&main_ref()).await.unwrap().unwrap().head;
    let start = Instant::now();
    let info = engine
        .make_workspace(&workspace, Some(head), Some(&main_ref()))
        .await
        .unwrap();
    server.settle().await;
    if !old {
        return ((workspace, info.version), start.elapsed());
    }
    let key = workspace_key(&workspace);
    let entry = meta.get(&key).await.unwrap().value.unwrap();
    let record = WorkspaceRecord {
        bubble: None,
        ..decode_workspace(&key, &entry.value).unwrap()
    };
    let txn = Txn::new(vec![], vec![Write::Put(key, encode_workspace(&record))]);
    meta.txn(txn).await.unwrap();
    server.settle().await;
    let took = start.elapsed();
    let info = engine.workspace_info(&workspace).await.unwrap().unwrap();
    assert_eq!(info.bubble, None);
    ((workspace, info.version), took)
}

/// Commits, in the workspace `name` at `version`, one changeset that writes `WRITTEN` files
/// of the history, the `run`th time: the time it took and the land request of it.
async fn commit<M: MetaBackend>(
    server: &Server<M>,
    (name, version): (&WorkspaceName, u64),
    run: usize,
) -> (Duration, LandRequest) {
    let inside = server.engine.in_workspace(name);
    let base = inside.workspace(name).await.unwrap().unwrap().head.unwrap();
    let mut changes = BTreeMap::new();
    let mut contents = Vec::new();
    for f in 0..WRITTEN {
        let n = (run * 7_919 + f * 997 + name.as_str().len() * 31) % FILES;
        let bytes = format!("{name} {run} {f}\n").into_bytes();
        changes.insert(file(n), write(&bytes));
        contents.push(bytes);
    }
    let (file_changes, nodes) = build_changes(&[base], &changes);
    let mut made = changeset(&[base], BTreeMap::new(), 1_000_000);
    made.file_changes = file_changes;
    let (bytes, _) = encoded(&made);
    let nodes = nodes.into_iter().map(|node| node.bytes).collect();
    let start = Instant::now();
    inside.put_contents(contents).await.unwrap();
    server.settle().await;
    inside.put_change_lists(nodes).await.unwrap();
    server.settle().await;
    let created = inside
        .create_changesets(name, vec![bytes], version)
        .await
        .unwrap();
    server.settle().await;
    let took = start.elapsed();
    let request = LandRequest {
        workspace: name.clone(),
        expected: created.version,
        onto: main_ref(),
        squash: false,
        message: None,
        agent: None,
    };
    (took, request)
}

/// One run of commits and lands, the `run`th, in workspaces with bubbles or made before
/// them (`old`), named after `tag`: the times of the making of a workspace, of its first
/// commit, of the next one, of a land at the ref, and of a land one land behind it.
async fn commits_and_lands<M: MetaBackend>(
    server: &Server<M>,
    (tag, run): (&str, usize),
    old: bool,
) -> [Duration; 5] {
    let engine = &server.engine;
    let tag = format!("{tag}{}", if old { "old" } else { "new" });
    let ((name, version), making) = timed_workspace(server, &format!("{tag}-c{run}"), old).await;
    tokio::time::sleep(AFTER_MAKING).await;
    let (first_commit, made) = commit(server, (&name, version), run).await;
    let (next_commit, _) = commit(server, (&name, made.expected), run + 1).await;
    let first = workspace(server, &format!("{tag}-a{run}"), old).await;
    let second = workspace(server, &format!("{tag}-b{run}"), old).await;
    tokio::time::sleep(AFTER_MAKING).await;
    let (_, land_first) = commit(server, (&first.0, first.1), run).await;
    let (_, land_second) = commit(server, (&second.0, second.1), run + 1).await;
    let start = Instant::now();
    let inside = engine.in_workspace(&first.0);
    inside.land(land_first).await.unwrap();
    server.settle().await;
    let at_ref = start.elapsed();
    let start = Instant::now();
    let inside = engine.in_workspace(&second.0);
    inside.land(land_second).await.unwrap();
    server.settle().await;
    [making, first_commit, next_commit, at_ref, start.elapsed()]
}

/// The runs of commits and lands, `runs` of each kind, one with bubbles after one without
/// them, so that both meet the disk alike: the times of each kind, without bubbles first,
/// each of the five measures with its times.
async fn interleaved<M: MetaBackend>(server: &Server<M>, runs: usize) -> [[Vec<Duration>; 5]; 2] {
    let tag = format!("p{}", PASS.fetch_add(1, Ordering::Relaxed));
    let mut times: [[Vec<Duration>; 5]; 2] = Default::default();
    for run in 0..runs {
        for (kind, old) in [true, false].into_iter().enumerate() {
            let measured = commits_and_lands(server, (&tag, run), old).await;
            for (all, one) in times[kind].iter_mut().zip(measured) {
                all.push(one);
            }
        }
    }
    times
}

/// Reads the ref and a content through `engine` until `stop`: the longest read.
async fn reads<M: MetaBackend>(
    engine: Engine<RealEnv, Local<RealEnv>, M>,
    content: ContentId,
    stop: Arc<AtomicBool>,
) -> (Duration, usize) {
    let (mut longest, mut count) = (Duration::ZERO, 0);
    while !stop.load(Ordering::Relaxed) {
        let start = Instant::now();
        engine.reference(&main_ref()).await.unwrap().unwrap();
        engine.read_content(content).await.unwrap().unwrap();
        longest = longest.max(start.elapsed());
        count += 1;
        tokio::task::yield_now().await;
    }
    (longest, count)
}

/// Runs `work` while another task reads: its time, and the longest read meanwhile.
async fn beside_reads<M, F>(
    server: &Server<M>,
    content: ContentId,
    work: F,
) -> (Duration, usize, Duration, usize)
where
    M: MetaBackend + 'static,
    F: Future<Output = usize>,
{
    let stop = Arc::new(AtomicBool::new(false));
    let reader = tokio::spawn(reads(server.engine.clone(), content, stop.clone()));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let start = Instant::now();
    let done = work.await;
    let took = start.elapsed();
    stop.store(true, Ordering::Relaxed);
    let (longest, count) = reader.await.unwrap();
    (took, done, longest, count)
}

/// Makes `DROPPED` workspaces, each with a commit in its bubble, then drops them all, then
/// sweeps their bubbles, each beside reads.
async fn drops_and_sweeps<M: MetaBackend + 'static>(server: &Server<M>, content: ContentId) {
    let engine = &server.engine;
    let expires = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    for n in 0..DROPPED {
        let (name, version) = workspace(server, &format!("drop{n:04}"), false).await;
        let (_, request) = commit(server, (&name, version), n).await;
        engine
            .set_workspace_expiry(&name, Some(expires), request.expected)
            .await
            .unwrap();
        server.settle().await;
    }
    let (took, dropped, longest, count) = beside_reads(server, content, async {
        let mut dropped = 0;
        loop {
            let batch = engine.drop_expired().await.unwrap().len();
            server.settle().await;
            dropped += batch;
            if batch == 0 {
                break dropped;
            }
        }
    })
    .await;
    assert_eq!(dropped, DROPPED);
    println!(
        "dropping {dropped} workspaces past their expiry: {took:?}; the longest of {count} \
         reads meanwhile: {longest:?}"
    );
    let sweeper = engine.clone().with_trash_days(0);
    let (took, swept, longest, count) = beside_reads(server, content, async {
        let mut swept = 0;
        loop {
            let batch = sweeper.sweep_trash().await.unwrap();
            server.settle().await;
            swept += batch;
            if batch == 0 {
                break swept;
            }
        }
    })
    .await;
    assert_eq!(swept, DROPPED);
    println!(
        "sweeping {swept} bubbles: {took:?}; the longest of {count} reads meanwhile: \
         {longest:?}"
    );
    let mut made = Vec::new();
    for n in 0..DELETED {
        let (name, version) = workspace(server, &format!("delete{n:03}"), false).await;
        let (_, request) = commit(server, (&name, version), n).await;
        made.push((name, request.expected));
    }
    let (took, deleted, longest, count) = beside_reads(server, content, async {
        for (name, version) in &made {
            engine.delete_workspace(name, *version).await.unwrap();
            server.settle().await;
        }
        made.len()
    })
    .await;
    println!(
        "deleting {deleted} workspaces, a call each: {took:?}; the longest of {count} reads \
         meanwhile: {longest:?}"
    );
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn bubbles_cost_little_to_commit_land_drop_and_sweep_on_a_server() {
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
    runtime.block_on(async {
        let env = RealEnv::new();
        let options = Options::default().with_defer(true);
        let options = if std::env::var_os("URD_BUBBLE_PLAIN").is_some() {
            options
        } else {
            options.with_group(1)
        };
        let local = Local::init(env.clone(), &dir, options).await.unwrap();
        let meta = local.meta().clone();
        let (engine, _) = Engine::init(env, local.clone(), meta.clone())
            .await
            .unwrap();
        let server = Server {
            engine: engine.serving(),
            meta,
            local: local.clone(),
        };
        history(&server).await;
        let content = ContentId::of(&b"file 0\n".repeat(4));
        // Warm, then one kind after the other at each run, so neither has the disk's best.
        interleaved(&server, 3).await;
        let [old, new] = interleaved(&server, runs()).await;
        let measures = [
            "making a workspace",
            "first commit",
            "next commit",
            "land at the ref",
            "land behind",
        ];
        for ((what, old), new) in measures.into_iter().zip(old).zip(new) {
            let (without, with) = (median(old), median(new));
            #[allow(clippy::cast_precision_loss, reason = "a ratio shown to a person")]
            let ratio = with.as_secs_f64() / without.as_secs_f64();
            println!(
                "{what}: {with:?} in a bubble, {without:?} without; {:+.1}%, {:+?}",
                (ratio - 1.0) * 100.0,
                with.as_secs_f64() - without.as_secs_f64()
            );
        }
        if std::env::var_os("URD_BUBBLE_NO_DROPS").is_none() {
            drops_and_sweeps(&server, content).await;
        }
        local.close().await.unwrap();
    });
    std::fs::remove_dir_all(&dir).unwrap();
}
