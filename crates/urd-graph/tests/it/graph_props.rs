//! Properties of the graph, checked against a naive model on generated histories.
//!
//! The model answers every question by breadth-first search over a map of parents, written
//! to be obviously correct and nothing else. Histories come in several shapes, generated on
//! purpose: one long line; a line with short side branches that merge back; merge-heavy
//! graphs; criss-cross merges, which have two merge bases; merges of three or more parents;
//! and histories with several roots. Both live in the module `histories`, which other test
//! files share.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use urd_graph::{Graph, Record};
use urd_types::id::ChangesetId;

use crate::histories;

use histories::{
    Case, Model, Shape, case, criss_cross, line, merge_heavy, octopus, several_roots, side_branches,
};

/// The skip-tree ancestors of `id`, `id` included, from its records.
fn skip_chain(graph: &Graph, id: ChangesetId) -> Vec<ChangesetId> {
    let mut chain = vec![id];
    while let Some(parent) = graph.record(*chain.last().unwrap()).unwrap().skip_parent {
        chain.push(parent);
    }
    chain
}

/// The jump pointer the rule gives to a child of `parent`, in a tree whose records are
/// read with `depth` and `skew` (a node without a jump pointer is the root of its tree,
/// and points to itself).
fn expected_skew(
    graph: &Graph,
    parent: ChangesetId,
    depth: impl Fn(&Record) -> u32,
    skew: impl Fn(&Record) -> Option<ChangesetId>,
) -> ChangesetId {
    let depth_of = |id| depth(&graph.record(id).unwrap());
    let skew_of = |id| skew(&graph.record(id).unwrap()).unwrap_or(id);
    let jump = skew_of(parent);
    let jump_jump = skew_of(jump);
    if depth_of(parent) - depth_of(jump) == depth_of(jump) - depth_of(jump_jump) {
        jump_jump
    } else {
        parent
    }
}

/// Lookups and records agree with the model and with the definitions of the records.
fn check_records(case: &Case, graph: &Graph, model: &Model) -> Result<(), TestCaseError> {
    prop_assert_eq!(graph.len(), case.ids.len());
    for &id in &case.ids {
        prop_assert!(graph.contains(id));
        prop_assert_eq!(&graph.parents(id).unwrap(), &model.parents[&id]);
        prop_assert_eq!(graph.generation(id).unwrap(), model.generation[&id]);

        let record = graph.record(id).unwrap();
        prop_assert_eq!(record.generation, model.generation[&id]);
        let chain = model.first_parent_chain(id);
        prop_assert_eq!(record.p1_depth as usize, chain.len() - 1);
        let p1_skew = chain
            .get(1)
            .map(|&p| expected_skew(graph, p, |r| r.p1_depth, |r| r.p1_skew));
        prop_assert_eq!(record.p1_skew, p1_skew);

        let skip = skip_chain(graph, id);
        prop_assert_eq!(record.skip_depth as usize, skip.len() - 1);
        let skip_skew = skip
            .get(1)
            .map(|&p| expected_skew(graph, p, |r| r.skip_depth, |r| r.skip_skew));
        prop_assert_eq!(record.skip_skew, skip_skew);
    }
    let unknown = ChangesetId::of(b"not in any generated history");
    prop_assert!(!graph.contains(unknown));
    Ok(())
}

/// A node's skip-tree ancestors are exactly its dominators: every node of a small history,
/// some nodes of a larger one (the naive dominators cost a cube of its size).
fn check_dominators(case: &Case, graph: &Graph, model: &Model) -> Result<(), TestCaseError> {
    let nodes: Vec<ChangesetId> = if case.ids.len() <= 48 {
        case.ids.clone()
    } else {
        (0..8).map(|k| case.pick(k)).collect()
    };
    for id in nodes {
        prop_assert_eq!(
            skip_chain(graph, id).into_iter().collect::<BTreeSet<_>>(),
            model.dominators(id),
            "skip-tree ancestors of {:?}",
            id
        );
    }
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

/// `is_ancestor(a, b)` is whether `a` is among the ancestors of `b`.
fn check_is_ancestor(case: &Case, graph: &Graph, model: &Model) -> Result<(), TestCaseError> {
    for b in query_nodes(case) {
        let ancestors = model.ancestors(&[b]);
        for &a in &case.ids {
            prop_assert_eq!(
                graph.is_ancestor(a, b).unwrap(),
                ancestors.contains(&a),
                "is_ancestor({:?}, {:?})",
                a,
                b
            );
        }
    }
    Ok(())
}

/// `first_parent_ancestor(id, n)` follows the first parent `n` times.
fn check_first_parent_ancestor(
    case: &Case,
    graph: &Graph,
    model: &Model,
) -> Result<(), TestCaseError> {
    for id in query_nodes(case) {
        let chain = model.first_parent_chain(id);
        let len = chain.len() as u64;
        for n in (0..=len).chain([u64::from(u32::MAX), u64::MAX]) {
            let expected = usize::try_from(n).ok().and_then(|n| chain.get(n).copied());
            prop_assert_eq!(
                graph.first_parent_ancestor(id, n).unwrap(),
                expected,
                "{:?}~{}",
                id,
                n
            );
        }
    }
    Ok(())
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

/// `merge_bases(a, b)` is every maximal common ancestor, in result order.
fn check_merge_bases(case: &Case, graph: &Graph, model: &Model) -> Result<(), TestCaseError> {
    let ancestors: BTreeMap<ChangesetId, BTreeSet<ChangesetId>> = case
        .ids
        .iter()
        .map(|&id| (id, model.ancestors(&[id])))
        .collect();
    for (a, b) in query_pairs(case) {
        prop_assert_eq!(
            graph.merge_bases(a, b).unwrap(),
            model.merge_bases(&ancestors, a, b),
            "merge_bases({:?}, {:?})",
            a,
            b
        );
    }
    Ok(())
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

/// `range(exclude, include)` is every ancestor of `include` that is not an ancestor of
/// `exclude`, in result order.
fn check_range(case: &Case, graph: &Graph, model: &Model) -> Result<(), TestCaseError> {
    for (exclude, include) in query_sets(case) {
        let excluded = model.ancestors(&exclude);
        let expected = model.in_result_order(
            model
                .ancestors(&include)
                .into_iter()
                .filter(|id| !excluded.contains(id)),
        );
        let range: Vec<ChangesetId> = graph.range(&exclude, &include).unwrap().collect();
        prop_assert_eq!(range, expected, "range({:?}, {:?})", exclude, include);
    }
    Ok(())
}

/// The same history added in another valid order gives the same records and answers.
fn check_order_independence(case: &Case, graph: &Graph) -> Result<(), TestCaseError> {
    let order = case.shuffled_order(&case.picks);
    let other = case.graph_in_order(&order);
    for &id in &case.ids {
        prop_assert_eq!(graph.record(id).unwrap(), other.record(id).unwrap());
        prop_assert_eq!(graph.parents(id).unwrap(), other.parents(id).unwrap());
    }
    for k in 0..16 {
        let (a, b) = (case.pick(k), case.pick(k + 16));
        prop_assert_eq!(graph.is_ancestor(a, b), other.is_ancestor(a, b));
        prop_assert_eq!(graph.merge_bases(a, b), other.merge_bases(a, b));
        let (excluded, included) = (&[a][..], &[b, case.pick(k + 32)][..]);
        prop_assert_eq!(
            graph.range(excluded, included).unwrap().collect::<Vec<_>>(),
            other.range(excluded, included).unwrap().collect::<Vec<_>>()
        );
        let n = u64::from(case.picks[k % case.picks.len()] % 64);
        prop_assert_eq!(
            graph.first_parent_ancestor(a, n),
            other.first_parent_ancestor(a, n)
        );
    }
    Ok(())
}

/// Every check, on one generated case.
fn check(case: &Case) -> Result<(), TestCaseError> {
    let graph = case.graph();
    let model = case.model();
    check_records(case, &graph, &model)?;
    check_dominators(case, &graph, &model)?;
    check_is_ancestor(case, &graph, &model)?;
    check_first_parent_ancestor(case, &graph, &model)?;
    check_merge_bases(case, &graph, &model)?;
    check_range(case, &graph, &model)?;
    check_order_independence(case, &graph)?;
    Ok(())
}

proptest! {
    // A line has one degree of freedom, its length, and long lines cost the model a
    // square of their length: fewer cases do.
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn a_line_agrees_with_the_model(case in case(line())) {
        check(&case)?;
    }
}

proptest! {
    #[test]
    fn side_branches_agree_with_the_model(case in case(side_branches())) {
        check(&case)?;
    }

    #[test]
    fn criss_cross_merges_agree_with_the_model(case in case(criss_cross())) {
        check(&case)?;
    }

    #[test]
    fn merge_heavy_histories_agree_with_the_model(case in case(merge_heavy())) {
        check(&case)?;
    }

    #[test]
    fn octopus_merges_agree_with_the_model(case in case(octopus())) {
        check(&case)?;
    }

    #[test]
    fn several_roots_agree_with_the_model(case in case(several_roots())) {
        check(&case)?;
    }
}

#[test]
fn the_shapes_have_what_they_promise() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;

    // Over many generated cases, each shape produces what it is there for.
    let mut runner = TestRunner::deterministic();
    let mut sample = |strategy: &dyn Fn() -> BoxedStrategy<Shape>| -> Vec<Shape> {
        (0..200)
            .map(|_| strategy().new_tree(&mut runner).unwrap().current())
            .collect()
    };
    let max_parents = |shapes: &[Shape]| {
        shapes
            .iter()
            .flat_map(|s| s.iter().map(Vec::len))
            .max()
            .unwrap()
    };
    let roots = |shape: &Shape| shape.iter().filter(|p| p.is_empty()).count();

    let lines = sample(&|| line().boxed());
    assert_eq!(max_parents(&lines), 1);
    assert!(lines.iter().all(|s| roots(s) == 1));
    assert!(lines.iter().any(|s| s.len() > 150));

    let branches = sample(&|| side_branches().boxed());
    assert_eq!(max_parents(&branches), 2);
    assert!(branches.iter().all(|s| roots(s) == 1));

    assert_eq!(max_parents(&sample(&|| criss_cross().boxed())), 2);
    assert_eq!(max_parents(&sample(&|| merge_heavy().boxed())), 3);
    assert!(max_parents(&sample(&|| octopus().boxed())) >= 5);
    let several = sample(&|| several_roots().boxed());
    assert!(several.iter().filter(|s| roots(s) >= 3).count() > 50);
    for shape in lines.iter().chain(&branches).chain(&several) {
        for (i, parents) in shape.iter().enumerate() {
            assert!(parents.iter().all(|&p| p < i));
            let distinct: BTreeSet<_> = parents.iter().collect();
            assert_eq!(distinct.len(), parents.len());
        }
    }
}
