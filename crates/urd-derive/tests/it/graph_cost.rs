//! The cost of graph records, in calls to a store that counts them: deriving the record of
//! a new changeset on a line of 100,000 derived changesets, with one parent and as a merge;
//! deriving a history of 10,000 changesets from nothing; and the queries over the store on
//! that line, in mappings read.
//!
//! The line's mappings are written from the records of the dense graph, which are the
//! derived ones (the law, in `graph_law.rs`): its changesets are never read, since the
//! derivation of a child stops at a parent that has a mapping.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::sync::OnceLock;

use common::{Changes, Counting, History, Log, graph_record, make_graph, run};
use urd_derive::{GraphRecord, StoredRecords, derive, derived, mapping_key};
use urd_graph::Graph;
use urd_graph::stored::{first_parent_ancestor, is_ancestor, merge_bases, range};
use urd_store::{MemObjects, ObjectBackend};
use urd_types::Hash;
use urd_types::id::ChangesetId;

/// The length of the line.
const LINE: u64 = 100_000;

/// The length of the side branch, and the changeset of the line it forks from: far back, a
/// thousand above the root, 99,000 below the tip.
const BRANCH: u64 = 8;
const FORK: u64 = 1_000;

/// A uniform id for changeset `i` of the line, from splitmix64: as uniform as a hash.
fn id(i: u64) -> ChangesetId {
    let mut state = i;
    let mut bytes = [0; 32];
    for chunk in bytes.as_chunks_mut::<8>().0 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        *chunk = (z ^ (z >> 31)).to_le_bytes();
    }
    ChangesetId::from_hash(Hash::from_bytes(bytes))
}

/// ⌈log2(LINE)⌉: 17.
const LOG: u64 = 17;

/// The places of the tip of the line, and of the branch.
const TIP: u64 = LINE - 1;
const BRANCH_TIP: u64 = LINE + BRANCH - 1;

/// The line `id(0)` to `id(LINE - 1)`, with a branch `id(LINE)`, `id(LINE + 1)`, ... forked
/// from `id(FORK)`, and its dense graph.
fn graph() -> &'static Graph {
    static GRAPH: OnceLock<Graph> = OnceLock::new();
    GRAPH.get_or_init(|| {
        let mut graph = Graph::new();
        graph.add(id(0), &[]).unwrap();
        for i in 1..LINE {
            graph.add(id(i), &[id(i - 1)]).unwrap();
        }
        let mut parent = id(FORK);
        for i in LINE..LINE + BRANCH {
            graph.add(id(i), &[parent]).unwrap();
            parent = id(i);
        }
        graph
    })
}

/// A store holding the mappings of every changeset of [`graph`].
async fn derived_line() -> Counting<MemObjects> {
    let store = Counting::new(MemObjects::new());
    for i in 0..LINE + BRANCH {
        let record = graph_record(graph(), id(i)).await;
        store
            .set_record(mapping_key::<GraphRecord>(id(i)), record.encode())
            .await
            .unwrap();
    }
    store.take();
    store
}

/// The costs measured, with their bounds.
#[derive(Default)]
struct Costs(Vec<String>);

impl Costs {
    fn check(&mut self, what: &str, count: usize, bound: u64) {
        let count = count as u64;
        assert!(count <= bound, "{what}: {count}, bound {bound}");
        self.0.push(format!("{what}: {count} (bound {bound})"));
    }

    fn print(&self) {
        for line in &self.0 {
            eprintln!("{line}");
        }
    }
}

/// Makes a new changeset with `parents` and derives its record in `store`, and checks it
/// is the record the graph gives it: returns it, with what the store saw of the derivation.
async fn new_changeset(
    store: &Counting<MemObjects>,
    history: &mut History<Counting<MemObjects>>,
    graph: &mut Graph,
    parents: &[ChangesetId],
) -> (ChangesetId, Log) {
    let new = history.commit(parents, &Changes::new()).await;
    graph.add(new, parents).unwrap();
    store.take();
    let GraphRecord(record) = derive::<GraphRecord, _>(store, new).await.unwrap();
    let log = store.take();
    assert_eq!(record, graph_record(graph, new).await);
    (new, log)
}

#[test]
fn deriving_a_new_changeset_reads_a_few_mappings() {
    run(async {
        let store = derived_line().await;
        let mut history = History::new(store.clone());
        let mut graph = graph().clone();
        let mut costs = Costs::default();

        // One parent, anywhere on the line: its own mapping, found missing; the changeset,
        // read to find its parents and kept to derive it; the parent's mapping, read to find
        // it derived and kept for its value; on a line, where the two trees are one, at most
        // one mapping more, the jump target of the parent; and its own mapping written.
        let mut worst = 0;
        for i in (0..LINE).step_by(997).chain([TIP]) {
            let (_, log) = new_changeset(&store, &mut history, &mut graph, &[id(i)]).await;
            assert_eq!(log.gets.len(), 1, "the changeset, once");
            assert_eq!((log.set_records, log.puts.len(), log.has), (1, 0, 0));
            worst = worst.max(log.records);
        }
        costs.check("one parent on the line: mappings read, at worst", worst, 3);

        // A merge of the tip and the branch: the two parents' mappings once each, and the
        // walks to their nearest common ancestor in the skip tree, the fork: the tip brought
        // down to the depth of the branch, at most 3·LOG steps of one read, then both up a
        // few steps of two reads; and the jump target of the fork.
        for parents in [[id(TIP), id(BRANCH_TIP)], [id(BRANCH_TIP), id(TIP)]] {
            let (_, log) = new_changeset(&store, &mut history, &mut graph, &parents).await;
            assert_eq!(log.gets.len(), 1, "the changeset, once");
            assert_eq!((log.set_records, log.puts.len(), log.has), (1, 0, 0));
            costs.check(
                "a merge of the tip and the branch: mappings read",
                log.records,
                3 + 2 * LOG + 8,
            );
        }

        // One parent, on a line above a merge: the merge's skip parent is the fork, not its
        // first parent, so the two trees differ above it, and a record reads at most the
        // jump target of its parent on each.
        let (mut parent, _) =
            new_changeset(&store, &mut history, &mut graph, &[id(TIP), id(BRANCH_TIP)]).await;
        let mut worst = 0;
        for _ in 0..64 {
            let (child, log) = new_changeset(&store, &mut history, &mut graph, &[parent]).await;
            assert_eq!(log.gets.len(), 1, "the changeset, once");
            worst = worst.max(log.records);
            parent = child;
        }
        costs.check(
            "one parent above a merge: mappings read, at worst",
            worst,
            4,
        );
        costs.print();
    });
}

#[test]
fn deriving_a_history_from_nothing_costs_a_few_calls_a_changeset() {
    // A line of 10,000 in which every 64th changeset merges a branch of two, forked further
    // and further back: 1, 2, 4, ... up to 2^12 changesets below, then again.
    let mut shape: Vec<Vec<usize>> = vec![vec![]];
    let mut main = 0;
    let mut forks = 0_u32;
    while shape.len() < 10_000 {
        let place = shape.len();
        if !place.is_multiple_of(64) {
            shape.push(vec![main]);
            main = place;
            continue;
        }
        let back = (1_usize << (forks % 13)).min(main);
        forks += 1;
        let fork = main - back;
        shape.push(vec![fork]);
        shape.push(vec![place]);
        shape.push(vec![main, place + 1]);
        main = place + 2;
    }
    let n = shape.len();
    run(async {
        let mut history = History::new(Counting::new(MemObjects::new()));
        let (ids, graph) = make_graph(&mut history, &shape).await;
        let store = history.store;
        store.take();
        derive::<GraphRecord, _>(&store, ids[main]).await.unwrap();
        let log = store.take();

        // Each changeset is read twice, but the 64 the walk keeps, nearest the head, read
        // once; its mapping written once. Mappings are read: each changeset's once, to find
        // it missing; each parent's once more, for its value, but a parent derived on the
        // way for one of the 64; and those that the records jump to.
        let mut costs = Costs::default();
        costs.check("changesets read", log.gets.len(), 2 * n as u64 - 64);
        costs.check("mappings written", log.set_records, n as u64);
        costs.check("mappings read", log.records, 4 * n as u64);
        assert_eq!((log.puts.len(), log.has), (0, 0));
        eprintln!(
            "{n} changesets, {forks} merges: {} mappings read",
            log.records
        );
        costs.print();

        for &id in &ids {
            let found = derived::<GraphRecord, _>(&store, id).await.unwrap();
            assert_eq!(found, Some(GraphRecord(graph_record(&graph, id).await)));
        }
    });
}

#[test]
fn queries_on_the_line_read_few_mappings() {
    run(async {
        let store = derived_line().await;
        let source = StoredRecords::new(&store);
        let (root, tip) = (id(0), id(TIP));
        let mut costs = Costs::default();

        // The two arguments, then one search along the skip tree, which on a line is the
        // line itself, from the tip to the root: jumps only, one read each.
        assert!(is_ancestor(source, root, tip).await.unwrap());
        costs.check("is_ancestor(root, tip)", store.take().records, LOG + 2);

        // The generations alone answer.
        assert!(!is_ancestor(source, tip, root).await.unwrap());
        costs.check("is_ancestor(tip, root)", store.take().records, 2);

        // A search that stops halfway: at most 3·LOG steps of two reads.
        let middle = id(LINE / 2 + 1_234);
        assert!(is_ancestor(source, middle, tip).await.unwrap());
        costs.check(
            "is_ancestor(middle, tip)",
            store.take().records,
            6 * LOG + 2,
        );

        // One search along the first-parent chain, to the root: jumps only.
        let found = first_parent_ancestor(source, tip, LINE - 1).await.unwrap();
        assert_eq!(found, Some(root));
        costs.check(
            "first_parent_ancestor(tip, LINE - 1)",
            store.take().records,
            LOG + 1,
        );

        // Three searches and the two-colour walk down the branch and the line beside it.
        let bases = merge_bases(source, tip, id(BRANCH_TIP)).await.unwrap();
        assert_eq!(bases, [id(FORK)]);
        costs.check(
            "merge_bases(tip, branch tip)",
            store.take().records,
            9 * LOG + 2 * BRANCH + 8,
        );

        // A range is lazy: the first ten of a hundred thousand cost what ten cost.
        let mut walk = range(source, &[], &[tip]).await.unwrap();
        for i in 0..10 {
            assert_eq!(walk.next(source).await.unwrap(), Some(id(TIP - i)));
        }
        costs.check("range(..tip), the first ten", store.take().records, 1 + 10);

        // Nothing else: no changeset read, nothing written.
        let log = store.take();
        assert_eq!((log.gets.len(), log.set_records, log.puts.len()), (0, 0, 0));
        costs.print();
    });
}
