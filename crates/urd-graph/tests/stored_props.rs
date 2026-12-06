//! Records computed one changeset at a time, and queries over them, against the dense graph
//! and the naive model, on generated histories.
//!
//! The source of the queries is a map filled with the records computed by
//! [`new_record`], parents before children: so the records are checked against the dense
//! graph's, and the queries over them against the dense graph's answers, each through the
//! other. Every source here fails the test on a second read of one record in one query.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod histories;
mod sources;

use proptest::prelude::*;
use urd_graph::Graph;
use urd_graph::stored::{NewRecordError, Record, Records, new_record};
use urd_types::id::ChangesetId;

use histories::{
    Case, case, criss_cross, line, merge_heavy, octopus, several_roots, side_branches,
};
use sources::{Map, Strict, now, stored};

/// ⌈log2(n + 1)⌉: the number of bits of `n`.
fn bits(n: u64) -> u64 {
    u64::from(n.bit_width())
}

/// The most records [`new_record`] reads for a changeset with `parents`: none beyond the
/// parents' own for a root; for one parent, the jump target of the parent on each tree;
/// for a merge, the walks to the nearest common ancestor of the parents in the skip tree,
/// for each parent after the first: at most `3 · bits` steps of one read down one side,
/// then as many steps of two reads for both sides together, where `bits` is the number of
/// bits of the deepest skip depth among the parents.
fn new_record_bound(parents: &[(ChangesetId, Record)]) -> u64 {
    let deepest = parents.iter().map(|(_, record)| record.skip_depth).max();
    let merged = parents.len().saturating_sub(1) as u64;
    match deepest {
        None => 0,
        Some(depth) => 2 + merged * (9 * bits(depth) + 2),
    }
}

/// The records of the graph of `case`, each computed by [`new_record`] from its parents'
/// records and the records computed before it, in `order`. Each computation reads each
/// record at most once, and no more than [`new_record_bound`].
fn computed(case: &Case, order: &[usize]) -> Result<Map, TestCaseError> {
    let mut map = Map::default();
    for &i in order {
        let parents: Vec<(ChangesetId, Record)> = case
            .parents_of(i)
            .into_iter()
            .map(|parent| (parent, map.0[&parent].clone()))
            .collect();
        let mut source = Strict::new(&mut map);
        let record = now(new_record(&mut source, &parents)).unwrap();
        let bound = new_record_bound(&parents);
        prop_assert!(
            source.count() <= bound,
            "{} records read for a changeset with {} parents, bound {}",
            source.count(),
            parents.len(),
            bound
        );
        map.0.insert(case.ids[i], record);
    }
    Ok(map)
}

/// The records computed one at a time, in the order of the shape and in another valid
/// order, are the records of the dense graph, with the parents.
fn check_new_records(case: &Case, graph: &Graph) -> Result<Map, TestCaseError> {
    let map = computed(case, &(0..case.ids.len()).collect::<Vec<_>>())?;
    let shuffled = computed(case, &case.shuffled_order(&case.picks))?;
    for &id in &case.ids {
        let expected = stored(graph, id);
        prop_assert_eq!(&map.0[&id], &expected, "the record of {:?}", id);
        prop_assert_eq!(&shuffled.0[&id], &expected, "the record of {:?}", id);
    }
    Ok(map)
}

/// The dense graph, as a source, gives its records with their parents, and nothing for a
/// changeset it doesn't hold.
fn check_graph_source(case: &Case, graph: &Graph) -> Result<(), TestCaseError> {
    let mut source = graph;
    for &id in &case.ids {
        let Ok(record) = now(Records::record(&mut source, id));
        let record = record.unwrap();
        let dense = graph.record(id).unwrap();
        prop_assert_eq!(&record.parents, &graph.parents(id).unwrap());
        prop_assert_eq!(record.generation, u64::from(dense.generation));
        prop_assert_eq!(record.p1_depth, u64::from(dense.p1_depth));
        prop_assert_eq!(record.p1_skew, dense.p1_skew);
        prop_assert_eq!(record.skip_parent, dense.skip_parent);
        prop_assert_eq!(record.skip_depth, u64::from(dense.skip_depth));
        prop_assert_eq!(record.skip_skew, dense.skip_skew);
    }
    let unknown = ChangesetId::of(b"not in any generated history");
    prop_assert_eq!(now(Records::record(&mut source, unknown)), Ok(None));
    Ok(())
}

/// Every check, on one generated case.
fn check(case: &Case) -> Result<(), TestCaseError> {
    let graph = case.graph();
    check_graph_source(case, &graph)?;
    check_new_records(case, &graph)?;
    Ok(())
}

proptest! {
    // As in the tests of the dense graph: long lines cost more, fewer cases do.
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn a_line_agrees_with_the_graph(case in case(line())) {
        check(&case)?;
    }
}

proptest! {
    #[test]
    fn side_branches_agree_with_the_graph(case in case(side_branches())) {
        check(&case)?;
    }

    #[test]
    fn criss_cross_merges_agree_with_the_graph(case in case(criss_cross())) {
        check(&case)?;
    }

    #[test]
    fn merge_heavy_histories_agree_with_the_graph(case in case(merge_heavy())) {
        check(&case)?;
    }

    #[test]
    fn octopus_merges_agree_with_the_graph(case in case(octopus())) {
        check(&case)?;
    }

    #[test]
    fn several_roots_agree_with_the_graph(case in case(several_roots())) {
        check(&case)?;
    }
}

#[test]
fn duplicate_parents_are_refused() {
    let (root, child) = (ChangesetId::of(b"root"), ChangesetId::of(b"child"));
    let mut map = Map::default();
    map.0.insert(root, Record::ROOT);
    let record = now(new_record(&mut map, &[(root, Record::ROOT)])).unwrap();
    map.0.insert(child, record.clone());
    for parents in [
        vec![(root, Record::ROOT), (root, Record::ROOT)],
        vec![
            (child, record.clone()),
            (root, Record::ROOT),
            (child, record),
        ],
    ] {
        let twice = parents[0].0;
        assert_eq!(
            now(new_record(&mut map, &parents)),
            Err(NewRecordError::DuplicateParent(twice))
        );
    }
    // No parents: a root, and nothing read.
    let mut source = Strict::new(&mut map);
    assert_eq!(now(new_record(&mut source, &[])), Ok(Record::ROOT));
    assert_eq!(source.count(), 0);
}

#[test]
fn the_futures_are_send_when_the_source_is() {
    fn send<T: Send>(_: &T) {}
    let graph = Graph::new();
    let mut map = Map::default();
    send(&new_record(&graph, &[]));
    send(&new_record(&mut map, &[]));
    send(&new_record(Strict::new(&map), &[]));
}
