//! The graph record of a changeset, by hand: the records of roots, lines and merges are the
//! graph's, the frozen bytes of three mappings, and the store as a source of records, which
//! the queries read one mapping at a time and which derives nothing.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use common::{Counting, History, graph_record, hex, make_graph, run};
use urd_derive::{GraphRecord, StoredRecords, derive, derived, mapping_key};
use urd_graph::Graph;
use urd_graph::stored::{
    QueryError, Record, Records, first_parent_ancestor, is_ancestor, merge_bases, range,
};
use urd_store::{MemObjects, ObjectBackend};
use urd_types::id::ChangesetId;

/// A history with two roots, a line, a merge of a branch, a merge of unrelated histories and
/// a merge of three parents, two of them merges. Its first-parent line is 0, 1, 2, 4, 7, 8,
/// 10, 11. `3`, a child of `0`, is merged by `4`; `6`, a child of the second root `5`, by
/// `7`; `9` is a child of `3`; `10` merges `8`, `9` and `6`.
fn shape() -> Vec<Vec<usize>> {
    vec![
        vec![],
        vec![0],
        vec![1],
        vec![0],
        vec![2, 3],
        vec![],
        vec![5],
        vec![4, 6],
        vec![7],
        vec![3],
        vec![8, 9, 6],
        vec![10],
    ]
}

/// The history of [`shape`] in a store, not derived, and its dense graph.
async fn made() -> (MemObjects, Vec<ChangesetId>, Graph) {
    let mut history = History::new(MemObjects::new());
    let (ids, graph) = make_graph(&mut history, &shape()).await;
    (history.store, ids, graph)
}

/// The bytes of the mapping of `id` to its graph record.
async fn value<B: ObjectBackend>(store: &B, id: ChangesetId) -> String {
    hex(&store
        .record(&mapping_key::<GraphRecord>(id))
        .await
        .unwrap()
        .unwrap())
}

#[test]
fn the_record_of_every_changeset_is_the_graphs() {
    run(async {
        let (store, ids, graph) = made().await;
        let head = *ids.last().unwrap();
        let GraphRecord(record) = derive::<GraphRecord, _>(&store, head).await.unwrap();
        assert_eq!(record, graph_record(&graph, head).await);
        for &id in &ids {
            let found = derived::<GraphRecord, _>(&store, id).await.unwrap();
            assert_eq!(found, Some(GraphRecord(graph_record(&graph, id).await)));
        }
        // The merge of unrelated histories sits in no skip tree; the merge of three has the
        // first root as its skip parent.
        let unrelated = derived::<GraphRecord, _>(&store, ids[7]).await.unwrap();
        assert_eq!(unrelated.unwrap().0.skip_parent, None);
        let three = derived::<GraphRecord, _>(&store, ids[10]).await.unwrap();
        let three = three.unwrap().0;
        assert_eq!(three.parents, [ids[8], ids[9], ids[6]]);
        assert_eq!((three.generation, three.p1_depth), (7, 6));
    });
}

#[test]
fn the_mappings_of_a_root_a_child_and_a_merge_are_frozen() {
    run(async {
        let mut history = History::new(MemObjects::new());
        let (ids, _) = make_graph(&mut history, &[vec![], vec![0], vec![0], vec![1, 2]]).await;
        let [root, child, other, merge] = ids[..] else {
            panic!("four changesets");
        };
        let store = history.store;
        derive::<GraphRecord, _>(&store, merge).await.unwrap();

        // The changesets, made the same way on every machine.
        let names = ["root", "child", "other", "merge"];
        let frozen = [
            "63b3547552543785ca200768fb4fd7c2f321f85fdf0e5d08e569c43bc78774ad",
            "0aa14d1124664f16df96f224c18e06891fefbeeaafbcf37ce9350219c06c07b0",
            "3ab4e29aefd942340fc25ca012d16f311b4f7876e975db99dd8e276304fba64c",
            "543c81cf91791aec98ad763bbb1e9ad71d70b10279dc136fa96774a2110962f1",
        ];
        for ((name, id), frozen) in names.iter().zip(&ids).zip(frozen) {
            assert_eq!(id.to_string(), frozen, "{name}");
        }
        // Each id as CBOR: 32 bytes.
        let [r, c, o] = [root, child, other].map(|id| format!("5820{id}"));

        // The ASCII bytes `derived/graph/1/`, then the changeset's id.
        assert_eq!(
            hex(&mapping_key::<GraphRecord>(root)),
            format!("646572697665642f67726170682f312f{root}")
        );
        assert_eq!(
            hex(&mapping_key::<GraphRecord>(merge)),
            format!("646572697665642f67726170682f312f{merge}")
        );
        // A map of one entry: generation 1.
        assert_eq!(value(&store, root).await, "a10101");
        // A map of seven entries, by key.
        let child_value = [
            "a7", // 0, the parents: a list of one.
            "00", "81", &r, // 1, the generation: 2; 2, the first-parent depth: 1.
            "0102", "0201", // 3, the jump along the first-parent tree: to the parent.
            "03", &r,
            // 4, the skip parent: the parent; 5, the skip depth: 1; 6, the jump: the parent.
            "04", &r, "0501", "06", &r,
        ]
        .concat();
        assert_eq!(value(&store, child).await, child_value);
        let merge_value = [
            "a7", // The two parents, in order.
            "00", "82", &c, &o,
            // Generation 3, first-parent depth 2, and the jump to the first parent, one
            // level down.
            "0103", "0202", "03", &c,
            // The root as skip parent, skip depth 1, the jump to the root.
            "04", &r, "0501", "06", &r,
        ]
        .concat();
        assert_eq!(value(&store, merge).await, merge_value);
    });
}

#[test]
fn queries_run_on_the_store_as_they_are() {
    run(async {
        let (store, ids, graph) = made().await;
        derive::<GraphRecord, _>(&store, ids[11]).await.unwrap();
        let source = StoredRecords::new(&store);

        assert!(is_ancestor(source, ids[0], ids[11]).await.unwrap());
        assert!(is_ancestor(source, ids[5], ids[11]).await.unwrap());
        assert!(!is_ancestor(source, ids[9], ids[8]).await.unwrap());
        assert!(!is_ancestor(source, ids[11], ids[0]).await.unwrap());

        let chain: Vec<Option<ChangesetId>> = [10, 8, 7, 4, 2, 1, 0]
            .iter()
            .map(|&i| Some(ids[i]))
            .chain([None])
            .collect();
        for (n, expected) in (1..).zip(chain) {
            let found = first_parent_ancestor(source, ids[11], n).await.unwrap();
            assert_eq!(found, expected, "the {n}th first parent");
        }

        for (a, b, expected) in [
            (2, 3, vec![0]),
            (4, 9, vec![3]),
            (7, 6, vec![6]),
            (2, 6, vec![]),
            (8, 9, vec![3]),
        ] {
            let bases = merge_bases(source, ids[a], ids[b]).await.unwrap();
            let expected: Vec<ChangesetId> = expected.iter().map(|&i| ids[i]).collect();
            assert_eq!(bases, expected, "the merge bases of {a} and {b}");
            assert_eq!(bases, graph.merge_bases(ids[a], ids[b]).unwrap());
        }

        // What 8 has that 4 has not, by generation, highest first.
        let mut walk = range(source, &[ids[4]], &[ids[8]]).await.unwrap();
        let mut given = Vec::new();
        while let Some(id) = walk.next(source).await.unwrap() {
            given.push(id);
        }
        assert_eq!(given, [8, 7, 6, 5].map(|i| ids[i]));
    });
}

#[test]
fn the_source_reads_one_mapping_for_each_record_and_derives_nothing() {
    run(async {
        let mut history = History::new(Counting::new(MemObjects::new()));
        let (ids, graph) = make_graph(&mut history, &shape()).await;
        let store = history.store;
        derive::<GraphRecord, _>(&store, ids[4]).await.unwrap();
        store.take();

        let mut source = StoredRecords::new(&store);
        let record = source.record(ids[4]).await.unwrap();
        assert_eq!(record, Some(graph_record(&graph, ids[4]).await));
        let log = store.take();
        assert_eq!((log.records, log.gets.len(), log.set_records), (1, 0, 0));

        // Not derived: no record, and none is derived.
        assert_eq!(source.record(ids[8]).await.unwrap(), None);
        let log = store.take();
        assert_eq!((log.records, log.gets.len(), log.set_records), (1, 0, 0));
        assert_eq!(log.puts.len(), 0);
    });
}

#[test]
fn a_query_over_changesets_not_derived_says_which() {
    run(async {
        let mut history = History::new(Counting::new(MemObjects::new()));
        let (ids, _) = make_graph(&mut history, &shape()).await;
        let store = history.store;
        derive::<GraphRecord, _>(&store, ids[4]).await.unwrap();
        store.take();
        let source = StoredRecords::new(&store);

        let error = is_ancestor(source, ids[0], ids[8]).await.unwrap_err();
        assert!(
            matches!(error, QueryError::Unknown(id) if id == ids[8]),
            "{error:?}"
        );
        let error = merge_bases(source, ids[11], ids[4]).await.unwrap_err();
        assert!(
            matches!(error, QueryError::Unknown(id) if id == ids[11]),
            "{error:?}"
        );
        let error = range(source, &[ids[4]], &[ids[9]]).await.unwrap_err();
        assert!(
            matches!(error, QueryError::Unknown(id) if id == ids[9]),
            "{error:?}"
        );

        // Nothing was derived on the way, and no changeset read.
        let log = store.take();
        assert_eq!((log.gets.len(), log.set_records, log.puts.len()), (0, 0, 0));
        assert_eq!(
            derived::<GraphRecord, _>(&store, ids[8]).await.unwrap(),
            None
        );
    });
}

#[test]
fn the_value_is_the_bytes_of_the_record_and_nothing_around_them() {
    run(async {
        let (store, ids, _) = made().await;
        let record = Record {
            parents: vec![ids[0]],
            ..Record::ROOT
        };
        // A mapping is the bytes of a record, nothing around them.
        let GraphRecord(root) = derive::<GraphRecord, _>(&store, ids[0]).await.unwrap();
        assert_eq!(root, Record::ROOT);
        let bytes = store
            .record(&mapping_key::<GraphRecord>(ids[0]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, Record::ROOT.encode());
        assert_eq!(
            <GraphRecord as urd_derive::Derived>::from_bytes(&bytes),
            Some(GraphRecord(Record::ROOT))
        );
        // Bytes that a record refuses are no value.
        assert_eq!(
            <GraphRecord as urd_derive::Derived>::from_bytes(&record.encode()),
            None
        );
        assert_eq!(<GraphRecord as urd_derive::Derived>::from_bytes(b""), None);
        // And so are the bytes of a record with one byte before or after them.
        let child = graph_record_bytes(&store, ids[1]).await;
        assert!(<GraphRecord as urd_derive::Derived>::from_bytes(&child).is_some());
        for around in [
            [&child[..], &[0][..]].concat(),
            [&[0][..], &child[..]].concat(),
        ] {
            assert_eq!(
                <GraphRecord as urd_derive::Derived>::from_bytes(&around),
                None
            );
        }
    });
}

/// The bytes of the mapping of `graph` for `id`, derived first.
async fn graph_record_bytes(store: &MemObjects, id: ChangesetId) -> Vec<u8> {
    derive::<GraphRecord, _>(store, id).await.unwrap();
    store
        .record(&mapping_key::<GraphRecord>(id))
        .await
        .unwrap()
        .unwrap()
}
