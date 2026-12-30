//! The cost of the questions on history and on what changed, in calls to stores that count
//! them: on a history of 100,000 changesets, a line with side branches merged back, under
//! a tree of 100,000 files in directories of mixed sizes. Nothing grows with the history or
//! with the tree: a prefix is one scan; a page of history reads its changesets and about a
//! record each; the questions of ancestry read what `urd-graph` bounds; a comparison reads
//! the nodes where the two trees differ, and a page of a sharded list the nodes down to it.
//! Each bound is asserted beside what was measured.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::collections::BTreeMap;

use common::stores::{Counting, CountingMeta, Log, MetaLog};
use common::{Clock, build_changes, changeset, default_ws, encoded, path, run};
use urd_derive::{GraphRecord, RootTree, StoredRecords, derive};
use urd_engine::state::{INDEX_VALUE, index_key};
use urd_engine::{Engine, FilesPage, Found, HistoryRange, MAX_PAGE, RepoApi};
use urd_graph::stored;
use urd_meta::{MemMeta, MetaBackend, Txn, Write};
use urd_store::{MemObjects, ObjectBackend};
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::{ChangesetId, ContentId, IdPrefix};
use urd_types::object::{Object, ObjectType};
use urd_types::path::RepoPath;

type CountingEngine = Engine<Clock, Counting<MemObjects>, CountingMeta<MemMeta>>;

/// The length of the history.
const HISTORY: usize = 100_000;

/// ⌈log2(HISTORY)⌉: the `L` of the bounds of `urd-graph`.
const LOG: usize = 17;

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

/// Creates the changeset of `changes` on `parent` on the default workspace, after the
/// nodes of its list, if it is sharded, are put.
async fn create(
    engine: &CountingEngine,
    parent: ChangesetId,
    changes: &BTreeMap<RepoPath, FileChange>,
    millis: i64,
) -> ChangesetId {
    let (file_changes, nodes) = build_changes(&[parent], changes);
    for chunk in nodes.chunks(1_000) {
        let nodes = chunk.iter().map(|node| node.bytes.clone()).collect();
        engine.put_change_lists(nodes).await.unwrap();
    }
    let mut made = changeset(&[parent], BTreeMap::new(), millis);
    made.file_changes = file_changes;
    let version = engine
        .workspace(&default_ws())
        .await
        .unwrap()
        .unwrap()
        .version;
    engine
        .create_changesets(&default_ws(), vec![made.to_bytes()], version)
        .await
        .unwrap()
        .head
}

/// The history: blocks of 50, each 40 changesets on the main line, a side branch of 9 from
/// the changeset 20 below the top of the main line, and the merge of the main line and the
/// branch. None changes a file.
///
/// Its changesets are put in the store, their trees and graph records derived as a
/// creation derives them, and their index entries written: the state creations leave, in a
/// fraction of their time. Gives the main line, root first, and the tips of the branches.
async fn history(
    objects: &Counting<MemObjects>,
    meta: &CountingMeta<MemMeta>,
) -> (Vec<ChangesetId>, Vec<ChangesetId>) {
    let mut main: Vec<ChangesetId> = Vec::new();
    let mut sides = Vec::new();
    let mut made: Vec<(ChangesetId, Vec<u8>)> = Vec::new();
    let next = |parents: &[ChangesetId], made: &mut Vec<(ChangesetId, Vec<u8>)>| {
        let millis = i64::try_from(made.len()).unwrap();
        let (bytes, id) = encoded(&changeset(parents, BTreeMap::new(), millis));
        made.push((id, bytes));
        id
    };
    while made.len() < HISTORY {
        for _ in 0..40 {
            let parents: Vec<_> = main.last().copied().into_iter().collect();
            let id = next(&parents, &mut made);
            main.push(id);
        }
        let mut side = main[main.len() - 20];
        for _ in 0..9 {
            side = next(&[side], &mut made);
        }
        sides.push(side);
        let merge = next(&[*main.last().unwrap(), side], &mut made);
        main.push(merge);
    }
    assert_eq!(made.len(), HISTORY);
    for (id, bytes) in &made {
        objects
            .inner
            .put(ObjectType::Changeset, id.hash(), bytes.clone())
            .await
            .unwrap();
    }
    let tip = *main.last().unwrap();
    derive::<RootTree, _>(&objects.inner, tip).await.unwrap();
    derive::<GraphRecord, _>(&objects.inner, tip).await.unwrap();
    for chunk in made.chunks(1_000) {
        let writes = chunk
            .iter()
            .map(|(id, _)| Write::Put(index_key(*id), INDEX_VALUE.to_vec()))
            .collect();
        meta.inner.txn(Txn::new(Vec::new(), writes)).await.unwrap();
    }
    (main, sides)
}

/// What one question read.
#[derive(Debug, Default)]
struct Cost {
    changesets: usize,
    graph_records: usize,
    tree_records: usize,
    tree_nodes: usize,
    list_nodes: usize,
    /// Every call to the object store: reads of objects and records, looks, writes.
    calls: usize,
    meta_gets: usize,
    meta_scans: usize,
    /// The keys the scans gave.
    meta_keys: usize,
    meta_txns: usize,
}

impl Cost {
    /// The calls to the object store.
    const fn objects(&self) -> usize {
        self.calls
    }

    /// The calls to the metadata store.
    const fn meta(&self) -> usize {
        self.meta_gets + self.meta_scans + self.meta_txns
    }
}

fn cost(log: &Log, meta: &MetaLog) -> Cost {
    Cost {
        changesets: log.gets_of(ObjectType::Changeset),
        graph_records: log.records_of(b"derived/graph/"),
        tree_records: log.records_of(b"derived/tree/"),
        tree_nodes: log.gets_of(ObjectType::Tree) + log.gets_of(ObjectType::TreeShard),
        list_nodes: log.gets_of(ObjectType::FileChangeList),
        calls: log.gets.len()
            + log.records.len()
            + log.has
            + log.puts.len()
            + log.set_records.len(),
        meta_gets: meta.gets.len(),
        meta_scans: meta.scans,
        meta_keys: meta.scanned,
        meta_txns: meta.txns,
    }
}

/// The repository measured.
struct Setup {
    engine: CountingEngine,
    objects: Counting<MemObjects>,
    meta: CountingMeta<MemMeta>,
    /// The main line, root first, and the tips of the side branches.
    main: Vec<ChangesetId>,
    sides: Vec<ChangesetId>,
    /// The changeset of the tree of 100,000 files, on the top of the main line.
    base: ChangesetId,
    /// Changesets on `base` that change `k` files, spread over the tree, by `k`.
    changed: Vec<(usize, ChangesetId)>,
}

/// `k` files spread over the tree: in each of its three parts in turn, each written with
/// new contents numbered from `first`.
fn spread(k: usize, first: u64) -> BTreeMap<RepoPath, FileChange> {
    (0..k)
        .map(|i| {
            let n = u64::try_from(i).unwrap();
            let at = match i % 3 {
                0 => format!("big/f{:05}", (n * 4_999) % 50_000),
                1 => format!("mid/m{:03}/f{:03}", n % 100, (n / 100 * 41) % 400),
                _ => format!("small/s{:04}/f{}", (n * 97) % 1_000, n % 10),
            };
            (path(&at), write(first + n))
        })
        .collect()
}

async fn setup() -> Setup {
    let objects = Counting::new(MemObjects::new());
    let meta = CountingMeta::new(MemMeta::new());
    let (engine, _) = Engine::init(Clock::new(), objects.clone(), meta.clone())
        .await
        .unwrap();
    let (main, sides) = history(&objects, &meta).await;
    put(&engine, 0..5_000).await;
    let tip = *main.last().unwrap();
    let base = create(&engine, tip, &base(), 1_000_000).await;
    let mut changed = Vec::new();
    for (i, k) in [1, 10, 100, 1_000].into_iter().enumerate() {
        let first = 10_000 * (u64::try_from(i).unwrap() + 1);
        let files = spread(k, first);
        assert_eq!(files.len(), k);
        put(&engine, first..first + u64::try_from(k).unwrap()).await;
        let millis = 1_000_001 + i64::try_from(i).unwrap();
        changed.push((k, create(&engine, base, &files, millis).await));
    }
    objects.take();
    meta.take();
    Setup {
        engine,
        objects,
        meta,
        main,
        sides,
        base,
        changed,
    }
}

impl Setup {
    /// What the stores saw since the last call.
    fn cost(&self) -> Cost {
        cost(&self.objects.take(), &self.meta.take())
    }
}

/// A prefix: one scan of at most eleven keys, nothing else; a whole id, the look at its
/// index entry. Measured: 11 keys for 1 to 3 digits, 3 for 4, 1 for 8.
async fn prefixes(setup: &Setup) {
    let tip = *setup.main.last().unwrap();
    for digits in [1, 2, 3, 4, 8, 64] {
        let prefix: IdPrefix = tip.hash().to_string()[..digits].parse().unwrap();
        let found = setup.engine.find_changesets(&prefix).await.unwrap();
        let cost = setup.cost();
        eprintln!("a prefix of {digits} digits: {cost:?}");
        match digits {
            1 => assert!(matches!(found, Found::Several { more: true, .. })),
            64 => assert_eq!(found, Found::One(tip)),
            _ => {}
        }
        if digits == 64 {
            assert_eq!((cost.meta_scans, cost.meta_gets), (0, 1), "{cost:?}");
        } else {
            assert_eq!((cost.meta_scans, cost.meta_gets), (1, 0), "{cost:?}");
            assert!(cost.meta_keys <= 11, "{cost:?}");
        }
        assert_eq!(cost.objects(), 0, "{cost:?}");
    }
}

/// A page of history: its changesets, and a record each and a few more, wherever it starts;
/// and the whole history in pages, against reading it at once.
///
/// Measured, for a page of `n`: `n + 3` records from the tip, `n + 2` from deep in the
/// history, `n + 4` with a side excluded (the record given, the parents of each changeset
/// given, and one step more). The whole history: 100,000 records at once, 100,297 in 100
/// pages, each rest one changeset.
async fn history_in_pages(setup: &Setup) {
    let engine = &setup.engine;
    let tip = *setup.main.last().unwrap();
    let deep = setup.main[setup.main.len() / 10];
    let far = setup.main[100];
    let starts = [
        ("from the tip", tip, None),
        ("from deep in the history", deep, None),
        (
            "from the tip, without what is below a changeset far down",
            tip,
            Some(far),
        ),
    ];
    for (name, start, without) in starts {
        for n in [1, 10, 100, 1_000] {
            let exclude: Vec<_> = without.into_iter().collect();
            let page = engine.history(&[start], &exclude, n).await.unwrap();
            let cost = setup.cost();
            eprintln!("a page of {n} {name}: {cost:?}");
            assert_eq!(page.changesets.len(), n);
            assert_eq!(cost.changesets, n, "{cost:?}");
            assert!(cost.graph_records <= n + 5, "{n} {name}: {cost:?}");
            assert_eq!(cost.objects(), n + cost.graph_records, "{cost:?}");
            assert_eq!(cost.meta(), 0, "{cost:?}");
        }
    }

    let source = StoredRecords::new(&setup.objects);
    let mut once = stored::range(source, &[], &[tip]).await.unwrap();
    let mut count = 0;
    while once.next(source).await.unwrap().is_some() {
        count += 1;
    }
    let at_once = setup.cost();
    assert_eq!(count, HISTORY);
    let mut range = HistoryRange {
        include: vec![tip],
        exclude: Vec::new(),
    };
    let (mut pages, mut widest) = (0, 0);
    loop {
        let page = engine
            .history(&range.include, &range.exclude, MAX_PAGE)
            .await
            .unwrap();
        pages += 1;
        let Some(rest) = page.rest else { break };
        widest = widest.max(rest.include.len() + rest.exclude.len());
        range = rest;
    }
    let in_pages = setup.cost();
    eprintln!(
        "the history of {HISTORY} at once: {at_once:?}; in {pages} pages, the widest rest \
         {widest}: {in_pages:?}"
    );
    assert_eq!(in_pages.changesets, HISTORY);
    assert!(
        in_pages.graph_records <= at_once.graph_records + pages * (widest + 2),
        "{in_pages:?}"
    );
}

/// Ancestry: the bounds of `urd-graph`, in records, and nothing else. Measured: 10 records
/// for the root under the tip, 48 for a side branch, 2 for the tip over the root, 27 for
/// 50,000 first parents down; 60 for the merge bases of a side branch and the tip, 25 for
/// those of a side branch and the main line beside it.
async fn ancestry(setup: &Setup) {
    let engine = &setup.engine;
    let main = &setup.main;
    let tip = *main.last().unwrap();
    let root = main[0];
    // The branch of a block half-way, and the main line beside it, which it forks from.
    let block = setup.sides.len() / 2;
    let side = setup.sides[block];
    let (beside, fork) = (main[41 * block + 39], main[41 * block + 20]);
    // The bounds `urd-graph` gives: for ancestry, the two arguments and at most 3 L steps
    // of two records, then L; for first parents, the argument and 3 L steps of one, then
    // L. Merge bases add a record per changeset their search takes, a few dozen here: the
    // bound asserted is 4 L.
    let checks = [
        ("the root is an ancestor of the tip", 7 * LOG + 2),
        ("a side branch is an ancestor of the tip", 7 * LOG + 2),
        ("the tip is no ancestor of the root", 2),
        ("50,000 first parents down from the tip", 4 * LOG + 1),
        ("the merge bases of a side branch and the tip", 4 * LOG),
        (
            "the merge bases of a side branch and the main line beside it",
            4 * LOG,
        ),
    ];
    for (i, (name, bound)) in checks.into_iter().enumerate() {
        match i {
            0 => assert!(engine.is_ancestor(root, tip).await.unwrap()),
            1 => assert!(engine.is_ancestor(side, tip).await.unwrap()),
            2 => assert!(!engine.is_ancestor(tip, root).await.unwrap()),
            3 => assert_eq!(
                engine.first_parent_ancestor(tip, 50_000).await.unwrap(),
                Some(main[main.len() - 1 - 50_000])
            ),
            4 => assert_eq!(engine.merge_bases(side, tip).await.unwrap(), [side]),
            _ => assert_eq!(engine.merge_bases(side, beside).await.unwrap(), [fork]),
        }
        let cost = setup.cost();
        eprintln!("{name}: {cost:?}");
        assert!(cost.graph_records <= bound, "{name}: {cost:?}");
        assert_eq!(cost.objects(), cost.graph_records, "{cost:?}");
        assert_eq!(cost.meta(), 0, "{cost:?}");
    }
}

/// What changed: in proportion to the files that differ, never to the tree; and the list of
/// a changeset of 100,000 changes, one node per level, then the page's.
///
/// Measured: 8, 50, 296 and 1,930 tree nodes for 1, 10, 100 and 1,000 files that differ,
/// besides the two trees' records; 394 for the 100 in pages of 10. A page of the list: 3
/// nodes for 10 changes from the start, 4 for 10 after a path, 8 for 1,000.
async fn what_changed(setup: &Setup) {
    let engine = &setup.engine;
    let base = setup.base;
    // The tree is 3 levels of directories deep, its largest directory 3 levels of nodes:
    // a file that differs costs at most a node per level on each side, and files near one
    // another share their nodes. The longest path to a file holds 5 nodes: the root, and
    // in `mid` and its directory of 400 files two levels of nodes each.
    let (depth, levels, longest) = (3, 3, 5);
    let mut once = 0;
    for &(k, id) in &setup.changed {
        let page = engine
            .changed_files(Some(base), Some(id), None, MAX_PAGE)
            .await
            .unwrap();
        let cost = setup.cost();
        eprintln!("the {k} files changed from the base: {cost:?}");
        assert_eq!(page.files.len(), k);
        assert!(
            cost.tree_nodes <= 2 * (depth + levels) + longest * k,
            "{k}: {cost:?}"
        );
        if k == 100 {
            once = cost.tree_nodes;
        }
        assert_eq!(cost.tree_records, 2, "{cost:?}");
        assert_eq!(cost.objects(), cost.tree_nodes + 2, "{cost:?}");
        assert_eq!(cost.meta(), 2, "{cost:?}");
    }
    let same = engine
        .changed_files(Some(base), Some(base), None, MAX_PAGE)
        .await
        .unwrap();
    assert_eq!(same, FilesPage::default());
    let cost = setup.cost();
    eprintln!("the base and itself: {cost:?}");
    assert_eq!((cost.objects(), cost.meta()), (0, 1), "{cost:?}");

    let (k, id) = setup.changed[2];
    let mut after: Option<RepoPath> = None;
    let mut pages = 0;
    loop {
        let page = engine
            .changed_files(Some(base), Some(id), after.as_ref(), 10)
            .await
            .unwrap();
        pages += 1;
        if !page.more {
            break;
        }
        after = page.files.last().map(|(at, _)| at.clone());
    }
    let cost = setup.cost();
    eprintln!("the {k} files changed from the base in {pages} pages of 10: {cost:?}");
    assert_eq!(pages, k / 10);
    // Each page finds its place: a node per level on each side, at most.
    assert!(
        cost.tree_nodes <= once + pages * 2 * (depth + levels),
        "{once} at once: {cost:?}"
    );
    assert_eq!((cost.tree_records, cost.meta()), (2 * pages, 2 * pages));

    for (n, after) in [(10, None), (1_000, None), (10, Some("small/s0500/f5"))] {
        let after = after.map(path);
        let page = engine.file_changes(base, after.as_ref(), n).await.unwrap();
        let cost = setup.cost();
        eprintln!("a page of {n} changes of the base after {after:?}: {cost:?}");
        assert_eq!(page.changes.len(), n);
        assert!(page.more);
        // The leaves of this list hold some 200 changes each.
        assert!(cost.list_nodes <= levels + n.div_ceil(150) + 1, "{cost:?}");
        assert_eq!(cost.objects(), cost.list_nodes + 1, "{cost:?}");
        assert_eq!(cost.meta(), 1, "{cost:?}");
    }
}

/// One repository, built once: the history alone takes most of the time of the test.
#[test]
fn the_questions_read_what_their_answers_need_not_the_history_nor_the_tree() {
    run(async {
        let setup = setup().await;
        prefixes(&setup).await;
        history_in_pages(&setup).await;
        ancestry(&setup).await;
        what_changed(&setup).await;
    });
}
