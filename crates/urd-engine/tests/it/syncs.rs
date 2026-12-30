//! The writes of one call are joined: over a repository of `urd-local` in the simulation, a
//! thousand small contents in one call make a few syncs of the store of objects, and a few
//! of the metadata store for their records, not a thousand; put again, none. And the trees of
//! a batch of changesets are written together, with the changesets: a few syncs of the store
//! of objects for the whole batch, not one per object.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use urd_engine::{Engine, RepoApi};
use urd_env::sim::{EventKind, Sim, SimBuilder, Trace};
use urd_local::{Local, Options};
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind, Person, Timestamp};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::RepoPath;

/// The syncs of files under `/repo/<dir>/` in `trace`, between events `from` and `to`. A
/// path is shown with the separators of the system: they are read as `/`.
fn syncs(trace: &Trace, dir: &str, from: usize, to: usize) -> usize {
    let start = format!("sync /repo/{dir}/");
    trace.events()[from..to]
        .iter()
        .filter(|e| e.kind == EventKind::Disk && e.detail.replace('\\', "/").starts_with(&start))
        .count()
}

/// Steps `sim` until `step` is at least `at`.
fn until(sim: &mut Sim<'_>, step: &AtomicUsize, at: usize) {
    while step.load(Ordering::SeqCst) < at {
        sim.step().unwrap();
    }
}

#[test]
fn a_thousand_contents_in_one_call_make_a_few_syncs() {
    let mut sim = SimBuilder::new(7).duration(Duration::from_hours(1)).build();
    // The host says what it did in `step`, and waits for `go` to do the next call.
    let step = Arc::new(AtomicUsize::new(0));
    let go = Arc::new(AtomicUsize::new(0));
    let (host_step, host_go) = (step.clone(), go.clone());
    sim.host("repo", move |env| {
        let (step, go) = (host_step.clone(), host_go.clone());
        async move {
            let local = Local::init(env.clone(), Path::new("/repo"), Options::default())
                .await
                .unwrap();
            let meta = local.meta().clone();
            let (engine, _) = Engine::init(env.clone(), local.clone(), meta)
                .await
                .unwrap();
            let contents: Vec<Vec<u8>> = (0..1_000_u64)
                .map(|n| format!("contents {n}\n").into_bytes())
                .collect();
            step.store(1, Ordering::SeqCst);
            for call in [2, 3] {
                while go.load(Ordering::SeqCst) < call {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                engine.put_contents(contents.clone()).await.unwrap();
                step.store(call, Ordering::SeqCst);
            }
            // Closed once the test read the trace: a close syncs the stores.
            while go.load(Ordering::SeqCst) < 4 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            local.close().await.unwrap();
            std::future::pending::<std::io::Result<()>>().await
        }
    })
    .unwrap();
    until(&mut sim, &step, 1);
    let ready = sim.trace().len();
    go.store(2, Ordering::SeqCst);
    until(&mut sim, &step, 2);
    let put = sim.trace().len();
    go.store(3, Ordering::SeqCst);
    until(&mut sim, &step, 3);
    let again = sim.trace().len();
    go.store(4, Ordering::SeqCst);

    let trace = sim.trace();
    let first = (
        syncs(&trace, "objects", ready, put),
        syncs(&trace, "meta", ready, put),
    );
    let second = (
        syncs(&trace, "objects", put, again),
        syncs(&trace, "meta", put, again),
    );
    eprintln!(
        "1,000 contents in one call: {} syncs of the store of objects, {} of the metadata \
         store; put again: {} and {}",
        first.0, first.1, second.0, second.1
    );
    // Measured: 2 of the store of objects; 19 of the metadata store, which groups at most
    // 256 transactions in one commit and syncs each commit twice: the thousand infos, then
    // the thousand aliases, take about five commits each.
    assert!((1..=4).contains(&first.0), "{first:?}");
    assert!((1..=24).contains(&first.1), "{first:?}");
    // Found with their records: nothing is written.
    assert_eq!(second, (0, 0));
}

/// The changesets of the batch whose syncs are counted.
const BATCH: u64 = 64;

/// The files of the tree they change, in 50 directories.
const TREE: u64 = 1_000;

/// The path of file `n` of the tree.
fn file(n: u64) -> RepoPath {
    RepoPath::new(format!("d{:02}/f{n:04}", n % 50)).unwrap()
}

/// The change that writes `bytes`.
fn write(bytes: &[u8]) -> FileChange {
    FileChange::Change {
        content: ContentId::of(bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
        copy_from: None,
    }
}

/// The encoded changesets: a first one that writes the tree, then [`BATCH`] on a line, each
/// writing new contents in eight directories; and every content they name.
fn history() -> (Vec<u8>, Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let made = |parent: Option<ChangesetId>, changes: BTreeMap<_, _>, millis| {
        let mut changeset = Changeset::new(
            Person {
                name: "Ada".into(),
                email: "ada@example.com".into(),
            },
            Timestamp {
                millis,
                offset_minutes: 0,
            },
        );
        changeset.parents = parent.into_iter().collect();
        changeset.file_changes = FileChanges::Inline(changes);
        let bytes = changeset.to_bytes();
        let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
        (bytes, id)
    };
    let contents: Vec<Vec<u8>> = (0..TREE + 8 * BATCH)
        .map(|n| format!("contents {n}\n").into_bytes())
        .collect();
    let first: BTreeMap<_, _> = (0..TREE)
        .map(|n| (file(n), write(&contents[usize::try_from(n).unwrap()])))
        .collect();
    let (first, mut tip) = made(None, first, 0);
    let mut batch = Vec::new();
    for step in 0..BATCH {
        let changes: BTreeMap<_, _> = (0..8)
            .map(|k| {
                let n = (step * 37 + k * 131) % TREE;
                let new = &contents[usize::try_from(TREE + step * 8 + k).unwrap()];
                (file(n), write(new))
            })
            .collect();
        let (bytes, id) = made(Some(tip), changes, i64::try_from(step).unwrap() + 1);
        batch.push(bytes);
        tip = id;
    }
    (first, batch, contents)
}

#[test]
fn the_trees_of_a_batch_of_changesets_are_written_in_a_few_syncs() {
    let mut sim = SimBuilder::new(11)
        .duration(Duration::from_hours(1))
        .build();
    let step = Arc::new(AtomicUsize::new(0));
    let go = Arc::new(AtomicUsize::new(0));
    let (host_step, host_go) = (step.clone(), go.clone());
    sim.host("repo", move |env| {
        let (step, go) = (host_step.clone(), host_go.clone());
        async move {
            let local = Local::init(env.clone(), Path::new("/repo"), Options::default())
                .await
                .unwrap();
            let meta = local.meta().clone();
            let (engine, _) = Engine::init(env.clone(), local.clone(), meta)
                .await
                .unwrap();
            let (first, batch, contents) = history();
            for chunk in contents.chunks(1_000) {
                engine.put_contents(chunk.to_vec()).await.unwrap();
            }
            engine.put_changesets(vec![first]).await.unwrap();
            step.store(1, Ordering::SeqCst);
            while go.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            engine.put_changesets(batch).await.unwrap();
            step.store(2, Ordering::SeqCst);
            while go.load(Ordering::SeqCst) < 3 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            local.close().await.unwrap();
            std::future::pending::<std::io::Result<()>>().await
        }
    })
    .unwrap();
    until(&mut sim, &step, 1);
    let ready = sim.trace().len();
    go.store(2, Ordering::SeqCst);
    until(&mut sim, &step, 2);
    let put = sim.trace().len();
    go.store(3, Ordering::SeqCst);

    let trace = sim.trace();
    let objects = syncs(&trace, "objects", ready, put);
    let meta = syncs(&trace, "meta", ready, put);
    eprintln!(
        "{BATCH} changesets of 8 files in one call: {objects} syncs of the store of objects, \
         {meta} of the metadata store"
    );
    // Each changeset makes its own object and the nodes of its tree, the root and the
    // directories it writes in: written one after the other, each waited for a sync of its
    // own, 768 in all (measured). Written together, they take one.
    assert!((1..=8).contains(&objects), "{objects} syncs of objects");
}
