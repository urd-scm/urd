//! The cost of a creation: on a history 10,000 changesets long, under a tree of 100,000 files
//! in directories of mixed sizes, a changeset of `k` changed files reads the info of each of
//! its contents once and no content, tree nodes in proportion to `k` and to the depth of the
//! tree, and a few graph records: never a number that grows with the tree or with the
//! history. Once with a changeset of 50,000 changes, whose list is sharded.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::collections::BTreeMap;

use common::stores::{Counting, CountingMeta, Log, MetaLog};
use common::{Clock, build_changes, changeset, default_ws, encoded, path, run};
use urd_derive::INFO_PREFIX;
use urd_engine::state::WITHDRAWN_PREFIX;
use urd_engine::{Engine, RepoApi};
use urd_meta::MemMeta;
use urd_store::MemObjects;
use urd_types::Hash;
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::RepoPath;

type CountingEngine = Engine<Clock, Counting<MemObjects>, CountingMeta<MemMeta>>;

/// The length of the history under the changesets measured.
const HISTORY: u64 = 10_000;

/// Contents number `n`.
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

/// `big/` holds 50,000 files; `mid/` 100 directories of 400 files; `small/` 1,000
/// directories of 10 files. Their contents are numbered below 5,000.
fn base() -> BTreeMap<RepoPath, FileChange> {
    let mut files = BTreeMap::new();
    for i in 0..50_000 {
        files.insert(path(&format!("big/f{i:05}")), write(i % 5_000));
    }
    for d in 0..100 {
        for i in 0..400 {
            files.insert(
                path(&format!("mid/m{d:03}/f{i:03}")),
                write((d * 7 + i) % 5_000),
            );
        }
    }
    for d in 0..1_000 {
        for i in 0..10 {
            files.insert(path(&format!("small/s{d:04}/f{i}")), write((d + i) % 5_000));
        }
    }
    assert_eq!(files.len(), 100_000);
    files
}

async fn put(engine: &CountingEngine, numbers: impl Iterator<Item = u64>) {
    let contents: Vec<_> = numbers.map(content).collect();
    for chunk in contents.chunks(1_000) {
        engine.put_contents(chunk.to_vec()).await.unwrap();
    }
}

/// The bytes of the changeset of `changes` on `parent`, after its list's nodes, if it is
/// sharded, are put; and the number of those nodes.
async fn prepare(
    engine: &CountingEngine,
    parent: ChangesetId,
    changes: &BTreeMap<RepoPath, FileChange>,
    millis: i64,
) -> (Vec<u8>, usize) {
    let (file_changes, nodes) = build_changes(&[parent], changes);
    for chunk in nodes.chunks(1_000) {
        let nodes = chunk.iter().map(|node| node.bytes.clone()).collect();
        engine.put_change_lists(nodes).await.unwrap();
    }
    let mut made = changeset(&[parent], BTreeMap::new(), millis);
    made.file_changes = file_changes;
    (made.to_bytes(), nodes.len())
}

/// Creates `batch` on the default workspace, at its version.
async fn create(engine: &CountingEngine, batch: Vec<Vec<u8>>) -> ChangesetId {
    let version = engine
        .workspace(&default_ws())
        .await
        .unwrap()
        .unwrap()
        .version;
    engine
        .create_changesets(&default_ws(), batch, version)
        .await
        .unwrap()
        .head
}

/// A changeset measured: its name, and its changes, each a path and the number of the
/// contents it writes, or none for a deletion.
type Scenario = (&'static str, Vec<(String, Option<u64>)>);

fn scenarios() -> Vec<Scenario> {
    let one = vec![("small/s0500/f5".to_owned(), Some(400_000))];
    let added = vec![("big/f12345-new".to_owned(), Some(400_001))];
    let ten = (0..10_u64)
        .map(|i| match i % 3 {
            0 => (format!("big/f{:05}", i * 4_999), Some(100_000 + i)),
            1 => (
                format!("mid/m{:03}/f{:03}", i * 9, i * 31),
                Some(100_000 + i),
            ),
            _ => (format!("small/s{:04}/f{}", i * 97 + 1, i % 10), None),
        })
        .collect();
    let hundred = (0..100_u64)
        .map(|i| (format!("big/f{:05}", i * 499), Some(200_000 + i)))
        .collect();
    let all_big = (0..50_000_u64)
        .map(|i| (format!("big/f{i:05}"), Some(300_000 + i)))
        .collect();
    vec![
        ("one file changed at the bottom", one),
        ("one file added in the large directory", added),
        ("ten files spread", ten),
        ("a hundred files in the large directory", hundred),
        ("every file of the large directory, sharded", all_big),
    ]
}

/// What one creation read and wrote.
#[derive(Debug, Default)]
struct Cost {
    contents: usize,
    content_bytes: u64,
    infos: usize,
    tree_nodes: usize,
    tree_writes: usize,
    graph_records: usize,
    tree_records: usize,
    changesets: usize,
    list_nodes: usize,
    meta_reads: usize,
    meta_txns: usize,
}

fn cost(log: &Log, meta: &MetaLog, sizes: &BTreeMap<Hash, u64>) -> Cost {
    let content_bytes = log
        .gets
        .iter()
        .filter(|(_, ty)| *ty == Some(ObjectType::Content))
        .map(|(hash, _)| sizes[hash])
        .sum();
    let tree = |ty: &ObjectType| matches!(ty, ObjectType::Tree | ObjectType::TreeShard);
    Cost {
        contents: log.gets_of(ObjectType::Content),
        content_bytes,
        infos: log.records_of(INFO_PREFIX),
        tree_nodes: log.gets_of(ObjectType::Tree) + log.gets_of(ObjectType::TreeShard),
        tree_writes: log.puts.iter().filter(|(ty, _)| tree(ty)).count(),
        graph_records: log.records_of(b"derived/graph/"),
        tree_records: log.records_of(b"derived/tree/"),
        changesets: log.gets_of(ObjectType::Changeset),
        list_nodes: log.gets_of(ObjectType::FileChangeList),
        meta_reads: meta.gets.len() + meta.scans,
        meta_txns: meta.txns,
    }
}

/// Makes the history, then the tree on it: gives the engine, its stores and the tip.
async fn setup() -> (
    CountingEngine,
    Counting<MemObjects>,
    CountingMeta<MemMeta>,
    ChangesetId,
) {
    let objects = Counting::new(MemObjects::new());
    let meta = CountingMeta::new(MemMeta::new());
    let (engine, _) = Engine::init(Clock::new(), objects.clone(), meta.clone())
        .await
        .unwrap();
    // The history, on a tree of one file: each changeset changes it.
    put(&engine, 10_000..10_000 + HISTORY).await;
    let first = changeset(&[], [(path("small/s0000/f0"), write(10_000))].into(), 0);
    let mut tip = create(&engine, vec![first.to_bytes()]).await;
    let mut batch = Vec::new();
    for n in 1..HISTORY {
        let millis = i64::try_from(n).unwrap();
        let made = changeset(
            &[tip],
            [(path("small/s0000/f0"), write(10_000 + n))].into(),
            millis,
        );
        tip = encoded(&made).1;
        batch.push(made.to_bytes());
        if batch.len() == 1_000 {
            create(&engine, std::mem::take(&mut batch)).await;
        }
    }
    create(&engine, batch).await;
    // The tree.
    put(&engine, 0..5_000).await;
    let (base, _) = prepare(&engine, tip, &base(), 20_000).await;
    let tip = create(&engine, vec![base]).await;
    (engine, objects, meta, tip)
}

#[test]
fn a_creation_reads_what_its_changes_touch_not_the_tree_nor_the_history() {
    run(async {
        let (engine, objects, meta, tip) = setup().await;
        // The tree is 3 levels of directories deep, its largest directory 3 levels of
        // nodes.
        let (depth, levels) = (3, 3);
        for (name, changes) in scenarios() {
            let numbers: Vec<u64> = changes.iter().filter_map(|(_, n)| *n).collect();
            put(&engine, numbers.iter().copied()).await;
            let sizes: BTreeMap<_, _> = numbers
                .iter()
                .map(|&n| (ContentId::of(&content(n)).hash(), content(n).len() as u64))
                .collect();
            let changes: BTreeMap<_, _> = changes
                .iter()
                .map(|(at, n)| (path(at), n.map_or(FileChange::Delete, write)))
                .collect();
            let (bytes, nodes) = prepare(&engine, tip, &changes, 30_000).await;
            objects.take();
            meta.take();
            create(&engine, vec![bytes]).await;
            let cost = cost(&objects.take(), &meta.take(), &sizes);
            let k = changes.len();
            eprintln!("{name}: {k} changes, a list of {nodes} nodes: {cost:?}");

            // The info of each contents named, once, and no content: its length is there.
            assert_eq!(cost.infos, numbers.len(), "{name}: {cost:?}");
            assert_eq!(cost.contents, 0, "{name}: {cost:?}");
            assert_eq!(cost.content_bytes, 0, "{name}: {cost:?}");
            // The tree: in proportion to the changes and the depth, read and written.
            let bound = k * (depth + levels);
            assert!(cost.tree_nodes <= bound, "{name}: {cost:?}");
            assert!(cost.tree_writes <= bound, "{name}: {cost:?}");
            // A sharded list: each node read three times, to check the list, to check its
            // files, and to derive the tree.
            assert!(cost.list_nodes <= 3 * nodes, "{name}: {cost:?}");
            // The history: a few records and changesets, whatever its length.
            assert!(cost.graph_records <= 4, "{name}: {cost:?}");
            assert!(cost.tree_records <= 4, "{name}: {cost:?}");
            assert!(cost.changesets <= 4, "{name}: {cost:?}");
            // The state: a few reads, the regions among them, the index entry and the move
            // of the head.
            assert!(cost.meta_reads <= 5, "{name}: {cost:?}");
            assert_eq!(cost.meta_txns, 2, "{name}: {cost:?}");
        }
    });
}

#[test]
fn contents_named_by_several_files_of_a_changeset_are_looked_up_once() {
    run(async {
        let objects = Counting::new(MemObjects::new());
        let meta = CountingMeta::new(MemMeta::new());
        let (engine, _) = Engine::init(Clock::new(), objects.clone(), meta.clone())
            .await
            .unwrap();
        put(&engine, 0..2).await;
        let changes = [
            (path("a"), write(0)),
            (path("b/c"), write(1)),
            (path("b/d"), write(0)),
            (path("e"), write(0)),
        ]
        .into();
        let made = changeset(&[], changes, 0);
        objects.take();
        create(&engine, vec![made.to_bytes()]).await;
        let log = objects.take();
        assert_eq!(log.records_of(INFO_PREFIX), 2, "{log:?}");
        assert_eq!(log.gets_of(ObjectType::Content), 0, "{log:?}");
    });
}

#[test]
fn a_put_in_a_repository_that_withdrew_nothing_looks_up_no_withdrawn_copy() {
    run(async {
        let meta = CountingMeta::new(MemMeta::new());
        let (engine, _) = Engine::init(Clock::new(), MemObjects::new(), meta.clone())
            .await
            .unwrap();
        meta.take();
        engine.put_contents(vec![content(1)]).await.unwrap();
        // One scan finds there is no key that withdraws a public copy; no key is read.
        let log = meta.take();
        assert!(
            log.gets
                .iter()
                .all(|key| !key.starts_with(WITHDRAWN_PREFIX)),
            "{log:?}"
        );
        assert!(log.scans <= 1, "{log:?}");
    });
}
