//! The time of a land on a server, over `urd-local` with every write durable, as a server
//! opens its repositories: a history of 10,000 files in 100 directories, then changesets
//! that each write 10 files drawn at random. A workspace made at an old changeset holds a
//! stack of 10 changesets, each writing one file of its own, and lands onto the ref, 1,000
//! and 10,000 changesets ahead of the stack's base (and a stack of one changeset writing 10
//! files, 1,000 behind); then a stack of one changeset writing
//! 2,000 files lands onto a ref that did not move; and a batch of 64 one-file stacks lands in
//! one transaction. A measurement, run by hand in release:
//!
//! ```text
//! cargo test --release -p urd-engine --test it -- --ignored --nocapture land_speed::
//! ```
//!
//! The repository is made under `URD_LAND_DIR` if it is set, else under the build's folder
//! for tests (`CARGO_TARGET_TMPDIR`), and removed after the run. `URD_LAND_RUNS` sets the
//! runs of each land (5 by default): each lands a stack of its own, made the same way.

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
use urd_engine::{Engine, LandMember, LandRequest, RefName, RefRules, RepoApi, WorkspaceName};
use urd_env::RealEnv;
use urd_local::{Local, Options};
use urd_meta::MetaBackend;
use urd_store::ObjectBackend;
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::path::RepoPath;

/// The files of the first changeset.
const FILES: usize = 10_000;
/// The files each changeset after the first writes.
const WRITTEN: usize = 10;
/// The changesets of a call, as a publish sends them.
const WAVE: usize = 128;

fn text(n: usize, version: usize) -> Vec<u8> {
    format!("file {n}, version {version}\n")
        .repeat(4 + n % 16)
        .into_bytes()
}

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

/// A history that grows on `main`: puts its changesets through the engine.
struct Grower {
    seed: u64,
    version: usize,
    head: Option<ChangesetId>,
}

impl Grower {
    /// Adds `count` changesets to the history, and moves `main` to the last.
    async fn grow<E, O, M>(&mut self, engine: &Engine<E, O, M>, count: usize)
    where
        E: urd_env::Env,
        O: ObjectBackend,
        M: MetaBackend,
    {
        let mut contents = Vec::new();
        let mut nodes = Vec::new();
        let mut changesets = Vec::new();
        // The history grows on the ref, which lands moved too.
        if let Some(now) = engine
            .reference(&RefName::new("main").unwrap())
            .await
            .unwrap()
        {
            self.head = Some(now.head);
        }
        for _ in 0..count {
            let files: Vec<usize> = if self.version == 0 {
                (0..FILES).collect()
            } else {
                (0..WRITTEN)
                    .map(|_| {
                        self.seed ^= self.seed << 13;
                        self.seed ^= self.seed >> 7;
                        self.seed ^= self.seed << 17;
                        usize::try_from(self.seed % FILES as u64).unwrap()
                    })
                    .collect()
            };
            let mut changes = BTreeMap::new();
            for n in files {
                let bytes = text(n, self.version);
                changes.insert(file(n), write(&bytes));
                contents.push(bytes);
            }
            let parents: Vec<ChangesetId> = self.head.into_iter().collect();
            let (file_changes, made) = build_changes(&parents, &changes);
            nodes.extend(made.into_iter().map(|node| node.bytes));
            let mut made = changeset(
                &parents,
                BTreeMap::new(),
                i64::try_from(self.version).unwrap(),
            );
            made.file_changes = file_changes;
            let (bytes, id) = encoded(&made);
            changesets.push(bytes);
            self.head = Some(id);
            self.version += 1;
        }
        for chunk in contents.chunks(1_000) {
            engine.put_contents(chunk.to_vec()).await.unwrap();
        }
        for chunk in nodes.chunks(1_000) {
            engine.put_change_lists(chunk.to_vec()).await.unwrap();
        }
        for wave in changesets.chunks(WAVE) {
            engine.put_changesets(wave.to_vec()).await.unwrap();
        }
        let main = RefName::new("main").unwrap();
        let head = self.head.unwrap();
        match engine.reference(&main).await.unwrap() {
            Some(now) => {
                engine.move_ref(&main, head, now.version).await.unwrap();
            }
            None => {
                engine
                    .make_ref(&main, head, RefRules::default())
                    .await
                    .unwrap();
            }
        }
    }
}

/// Makes the workspace `name` at `base` with a stack of `stack` changesets, each writing
/// `files` new files of the stack's own: the request to land it onto `main`.
async fn stack<E, O, M>(
    engine: &Engine<E, O, M>,
    name: &str,
    base: ChangesetId,
    stack: usize,
    files: usize,
) -> LandRequest
where
    E: urd_env::Env,
    O: ObjectBackend,
    M: MetaBackend,
{
    let workspace = WorkspaceName::new(name).unwrap();
    let info = engine
        .make_workspace(&workspace, Some(base), None)
        .await
        .unwrap();
    let mut parent = base;
    let mut contents = Vec::new();
    let mut nodes = Vec::new();
    let mut changesets = Vec::new();
    for n in 0..stack {
        let mut changes = BTreeMap::new();
        for f in 0..files {
            let bytes = format!("{name} {n} {f}\n").into_bytes();
            changes.insert(path(&format!("new/{name}/c{n}/f{f:05}.txt")), write(&bytes));
            contents.push(bytes);
        }
        let (file_changes, made) = build_changes(&[parent], &changes);
        nodes.extend(made.into_iter().map(|node| node.bytes));
        let mut made = changeset(&[parent], BTreeMap::new(), 1_000_000);
        made.file_changes = file_changes;
        let (bytes, id) = encoded(&made);
        changesets.push(bytes);
        parent = id;
    }
    for chunk in contents.chunks(1_000) {
        engine.put_contents(chunk.to_vec()).await.unwrap();
    }
    for chunk in nodes.chunks(1_000) {
        engine.put_change_lists(chunk.to_vec()).await.unwrap();
    }
    let start = Instant::now();
    let created = engine
        .create_changesets(&workspace, changesets, info.version)
        .await
        .unwrap();
    println!("  the creation of the stack: {:?}", start.elapsed());
    LandRequest {
        workspace,
        expected: created.version,
        onto: RefName::new("main").unwrap(),
        squash: false,
        message: None,
        agent: None,
    }
}

fn folder() -> PathBuf {
    std::env::var_os("URD_LAND_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("land-speed"),
        |dir| PathBuf::from(dir).join("urd-land-speed"),
    )
}

fn runs() -> usize {
    std::env::var("URD_LAND_RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(5)
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

/// Lands `runs` stacks made by `make` one after the other: their median time.
async fn timed<E, O, M, F>(engine: &Engine<E, O, M>, what: &str, mut make: F) -> Duration
where
    E: urd_env::Env,
    O: ObjectBackend,
    M: MetaBackend,
    F: AsyncFnMut(usize) -> LandRequest,
{
    let mut times = Vec::new();
    for run in 0..runs() {
        let request = make(run).await;
        let start = Instant::now();
        let landed = engine.land(request).await.unwrap();
        times.push(start.elapsed());
        assert!(!landed.up_to_date());
    }
    let took = median(times.clone());
    println!("{what}: median {took:?} of {times:?}");
    took
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn lands_onto_a_ref_far_ahead_on_a_server() {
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
        let local = Local::init(env.clone(), &dir, Options::default())
            .await
            .unwrap();
        let (engine, _) = Engine::init(env, local.clone(), local.meta().clone())
            .await
            .unwrap();
        let mut grower = Grower {
            seed: 0x2545_f491_4f6c_dd1d,
            version: 0,
            head: None,
        };
        grower.grow(&engine, 1).await;
        let old = grower.head.unwrap();
        grower.grow(&engine, 1_000).await;
        let behind_thousand = timed(&engine, "10 changesets, 1,000 behind", async |run| {
            stack(&engine, &format!("a{run}"), old, 10, 1).await
        })
        .await;
        let ten_files_thousand = timed(
            &engine,
            "1 changeset of 10 files, 1,000 behind",
            async |run| stack(&engine, &format!("t{run}"), old, 1, 10).await,
        )
        .await;
        // The bases of these stacks are a thousand behind the ref when they land.
        let mid = grower.head.unwrap();
        grower.grow(&engine, 9_000).await;
        let behind_ten_thousand = timed(&engine, "10 changesets, 10,000 behind", async |run| {
            stack(&engine, &format!("b{run}"), old, 10, 1).await
        })
        .await;
        let behind_nine_thousand = timed(&engine, "10 changesets, 9,000 behind", async |run| {
            stack(&engine, &format!("c{run}"), mid, 10, 1).await
        })
        .await;
        let wide = timed(
            &engine,
            "1 changeset of 2,000 files, at the ref",
            async |run| {
                let head = engine
                    .reference(&RefName::new("main").unwrap())
                    .await
                    .unwrap()
                    .unwrap()
                    .head;
                stack(&engine, &format!("d{run}"), head, 1, 2_000).await
            },
        )
        .await;
        let wide_behind = timed(
            &engine,
            "1 changeset of 2,000 files, 1 behind",
            async |run| {
                let head = engine
                    .reference(&RefName::new("main").unwrap())
                    .await
                    .unwrap()
                    .unwrap()
                    .head;
                let request = stack(&engine, &format!("e{run}"), head, 1, 2_000).await;
                grower.grow(&engine, 1).await;
                request
            },
        )
        .await;
        // A batch of 64 one-file stacks, each made at the ref's head, in one transaction.
        let head = grower.head.unwrap();
        let mut members = Vec::new();
        for n in 0..64 {
            let request = stack(&engine, &format!("g{n}"), head, 1, 1).await;
            members.push(LandMember::new(engine.clone(), request));
        }
        let main = RefName::new("main").unwrap();
        let start = Instant::now();
        let answers = engine.land_batch(&main, members).await;
        let batch = start.elapsed();
        assert!(
            answers
                .into_iter()
                .all(|outcome| outcome.answer().is_some_and(|answer| answer.is_ok()))
        );
        println!("a batch of 64 one-file stacks: {batch:?}");
        println!(
            "summary: 1k behind {behind_thousand:?} (10 files in one changeset: {ten_files_thousand:?}), \
             10k behind {behind_ten_thousand:?}, 9k behind {behind_nine_thousand:?}, 2,000 files {wide:?} / \
             {wide_behind:?}, batch of 64 {batch:?}"
        );
    });
    std::fs::remove_dir_all(&dir).unwrap();
}
