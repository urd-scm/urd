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

use crate::histories;
use crate::sources;

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;

use proptest::prelude::*;
use urd_graph::Graph;
use urd_graph::stored::{
    NewRecordError, Range, Record, Records, first_parent_ancestor, is_ancestor, merge_bases,
    new_record, range,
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

/// Sets of nodes to query ranges for: up to three excluded and three included nodes, from
/// the picks.
fn query_sets(case: &Case) -> Vec<(Vec<ChangesetId>, Vec<ChangesetId>)> {
    (0..16)
        .map(|k| {
            let pick = case.picks[k % case.picks.len()];
            let (excluded, included) = ((pick % 4) as usize, ((pick / 4) % 4) as usize);
            let exclude = (0..excluded).map(|j| case.pick(k * 8 + j)).collect();
            let include = (0..included).map(|j| case.pick(k * 8 + 4 + j)).collect();
            (exclude, include)
        })
        .collect()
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

/// The rest of `walk`, read from `source`.
fn drain<R: Records<Error = Infallible>>(walk: &mut Range, mut source: R) -> Vec<ChangesetId> {
    let mut ids = Vec::new();
    while let Ok(Some(id)) = now(walk.next(&mut source)) {
        ids.push(id);
    }
    ids
}

/// `range(exclude, include)` over the records is the dense graph's answer, and every
/// ancestor of `include` that is not an ancestor of `exclude`, in result order.
fn check_range(case: &Case, graph: &Graph, model: &Model, map: &Map) -> Result<(), TestCaseError> {
    for (exclude, include) in query_sets(case) {
        let mut source = Strict::new(map);
        let mut walk = now(range(&mut source, &exclude, &include)).unwrap();
        let answer = drain(&mut walk, &mut source);
        let dense: Vec<ChangesetId> = graph.range(&exclude, &include).unwrap().collect();
        prop_assert_eq!(&answer, &dense);
        let excluded = model.ancestors(&exclude);
        let expected = model.in_result_order(
            model
                .ancestors(&include)
                .into_iter()
                .filter(|id| !excluded.contains(id)),
        );
        prop_assert_eq!(&answer, &expected, "range({:?}, {:?})", exclude, include);
        check_range_resumed(case, map, &exclude, &include, &answer)?;
    }
    Ok(())
}

/// A range cut after any step and taken up again from its state gives the rest of it, and
/// passes through the same states: every cut of a short range, a few of a long one.
fn check_range_resumed(
    case: &Case,
    map: &Map,
    exclude: &[ChangesetId],
    include: &[ChangesetId],
    expected: &[ChangesetId],
) -> Result<(), TestCaseError> {
    // The state after each step, and after the step that finds the range done.
    let mut source = Strict::new(map);
    let mut walk = now(range(&mut source, exclude, include)).unwrap();
    let mut states = vec![walk.state()];
    for _ in 0..=expected.len() {
        now(walk.next(&mut source)).unwrap();
        states.push(walk.state());
    }
    prop_assert!(states.last().unwrap().is_done());
    // Each side is a set of changesets of the history; a changeset may wait on the included
    // side while the excluded side holds it too.
    let known: BTreeSet<ChangesetId> = case.ids.iter().copied().collect();
    for state in &states {
        for side in [&state.exclude, &state.include] {
            let set: BTreeSet<ChangesetId> = side.iter().copied().collect();
            prop_assert_eq!(set.len(), side.len());
            prop_assert!(set.is_subset(&known));
        }
    }

    let cuts: Vec<usize> = if expected.len() <= 24 {
        (0..=expected.len()).collect()
    } else {
        (0..4)
            .map(|k| case.picks[k % case.picks.len()] as usize % (expected.len() + 1))
            .collect()
    };
    for cut in cuts {
        let mut source = Strict::new(map);
        let mut again = now(Range::resume(&mut source, &states[cut])).unwrap();
        prop_assert_eq!(&again.state(), &states[cut]);
        for step in cut..=expected.len() {
            let next = now(again.next(&mut source)).unwrap();
            prop_assert_eq!(next, expected.get(step).copied(), "cut after {} steps", cut);
            prop_assert_eq!(&again.state(), &states[step + 1]);
        }
    }
    Ok(())
}

/// A range taken a few steps has read only the changesets it was given and the parents of
/// those it gave; two ranges on one source, step after step, each give their own.
fn check_range_steps(case: &Case, graph: &Graph, map: &Map) -> Result<(), TestCaseError> {
    let sets = query_sets(case);
    for (k, (exclude, include)) in sets.iter().enumerate() {
        // Without an excluded side, a step reads the parents of what it gives, if not read
        // already, and nothing else.
        let mut source = Strict::new(map);
        let mut walk = now(range(&mut source, &[], include)).unwrap();
        let mut needed: BTreeSet<ChangesetId> = include.iter().copied().collect();
        let steps = case.picks[k % case.picks.len()] as usize % 16;
        for _ in 0..steps {
            let Some(id) = now(walk.next(&mut source)).unwrap() else {
                break;
            };
            needed.extend(graph.parents(id).unwrap());
            prop_assert_eq!(
                source.read.iter().copied().collect::<BTreeSet<_>>(),
                needed.clone()
            );
        }

        // Two ranges, one source, steps in turn.
        let (other_exclude, other_include) = &sets[(k + 1) % sets.len()];
        let mut shared = map;
        let mut first = now(range(&mut shared, exclude, include)).unwrap();
        let mut second = now(range(&mut shared, other_exclude, other_include)).unwrap();
        let (mut one, mut two) = (Vec::new(), Vec::new());
        loop {
            let a = now(first.next(&mut shared)).unwrap();
            let b = now(second.next(&mut shared)).unwrap();
            one.extend(a);
            two.extend(b);
            if a.is_none() && b.is_none() {
                break;
            }
        }
        prop_assert_eq!(
            one,
            graph.range(exclude, include).unwrap().collect::<Vec<_>>()
        );
        prop_assert_eq!(
            two,
            graph
                .range(other_exclude, other_include)
                .unwrap()
                .collect::<Vec<_>>()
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
    check_range(case, &graph, &model, &map)?;
    check_range_steps(case, &graph, &map)?;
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
    send(&range(&map, &[id], &[id]));
    let mut walk = now(range(&graph, &[], &[])).unwrap();
    send(&walk.next(&map));
    send(&Range::resume(&graph, &walk.state()));
}
