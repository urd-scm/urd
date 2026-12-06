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

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use urd_graph::Graph;
use urd_graph::stored::{
    NewRecordError, Record, Records, first_parent_ancestor, is_ancestor, merge_bases, new_record,
};
use urd_types::id::ChangesetId;

use histories::{
    Case, Model, case, criss_cross, line, merge_heavy, octopus, several_roots, side_branches,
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

/// The nodes to query for: all of a small history, some of a larger one.
fn query_nodes(case: &Case) -> Vec<ChangesetId> {
    if case.ids.len() <= 64 {
        case.ids.clone()
    } else {
        (0..16).map(|k| case.pick(k)).collect()
    }
}

/// Pairs of nodes to query for: all pairs of a small history, some of a larger one.
fn query_pairs(case: &Case) -> Vec<(ChangesetId, ChangesetId)> {
    if case.ids.len() <= 20 {
        let ids = &case.ids;
        ids.iter()
            .flat_map(|&a| ids.iter().map(move |&b| (a, b)))
            .collect()
    } else {
        (0..32).map(|k| (case.pick(k), case.pick(k + 32))).collect()
    }
}

/// `is_ancestor(a, b)` over the records is the dense graph's answer, and whether `a` is
/// among the ancestors of `b`.
fn check_is_ancestor(
    case: &Case,
    graph: &Graph,
    model: &Model,
    map: &Map,
) -> Result<(), TestCaseError> {
    for b in query_nodes(case) {
        let ancestors = model.ancestors(&[b]);
        for &a in &case.ids {
            let answer = now(is_ancestor(Strict::new(map), a, b)).unwrap();
            prop_assert_eq!(answer, graph.is_ancestor(a, b).unwrap());
            prop_assert_eq!(
                answer,
                ancestors.contains(&a),
                "is_ancestor({:?}, {:?})",
                a,
                b
            );
        }
    }
    Ok(())
}

/// `first_parent_ancestor(id, n)` over the records is the dense graph's answer, and the
/// node `n` steps down the first-parent chain.
fn check_first_parent_ancestor(
    case: &Case,
    graph: &Graph,
    model: &Model,
    map: &Map,
) -> Result<(), TestCaseError> {
    for id in query_nodes(case) {
        let chain = model.first_parent_chain(id);
        let len = chain.len() as u64;
        for n in (0..=len).chain([u64::from(u32::MAX), u64::MAX]) {
            let answer = now(first_parent_ancestor(Strict::new(map), id, n)).unwrap();
            prop_assert_eq!(answer, graph.first_parent_ancestor(id, n).unwrap());
            let expected = usize::try_from(n).ok().and_then(|n| chain.get(n).copied());
            prop_assert_eq!(answer, expected, "{:?}~{}", id, n);
        }
    }
    Ok(())
}

/// `merge_bases(a, b)` over the records is the dense graph's answer, and every maximal
/// common ancestor, in result order.
fn check_merge_bases(
    case: &Case,
    graph: &Graph,
    model: &Model,
    map: &Map,
) -> Result<(), TestCaseError> {
    let ancestors: BTreeMap<ChangesetId, BTreeSet<ChangesetId>> = case
        .ids
        .iter()
        .map(|&id| (id, model.ancestors(&[id])))
        .collect();
    for (a, b) in query_pairs(case) {
        let answer = now(merge_bases(Strict::new(map), a, b)).unwrap();
        prop_assert_eq!(&answer, &graph.merge_bases(a, b).unwrap());
        prop_assert_eq!(
            &answer,
            &model.merge_bases(&ancestors, a, b),
            "merge_bases({:?}, {:?})",
            a,
            b
        );
    }
    Ok(())
}

/// Every check, on one generated case.
fn check(case: &Case) -> Result<(), TestCaseError> {
    let graph = case.graph();
    let model = case.model();
    check_graph_source(case, &graph)?;
    let map = check_new_records(case, &graph)?;
    check_is_ancestor(case, &graph, &model, &map)?;
    check_first_parent_ancestor(case, &graph, &model, &map)?;
    check_merge_bases(case, &graph, &model, &map)?;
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
    let map = Map::default();
    let id = ChangesetId::of(b"any");
    send(&new_record(&graph, &[]));
    send(&new_record(Strict::new(&map), &[]));
    send(&is_ancestor(&graph, id, id));
    send(&first_parent_ancestor(&map, id, 1));
    send(&merge_bases(&graph, id, id));
}
