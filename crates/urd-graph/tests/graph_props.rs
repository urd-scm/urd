//! Properties of the graph, checked against a naive model on generated histories.
//!
//! The model answers every question by breadth-first search over a map of parents, written
//! to be obviously correct and nothing else. Histories come in several shapes, generated on
//! purpose: one long line; a line with short side branches that merge back; merge-heavy
//! graphs; criss-cross merges, which have two merge bases; merges of three or more parents;
//! and histories with several roots.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use proptest::collection::vec;
use proptest::prelude::*;
use urd_graph::{Graph, Record};
use urd_types::id::ChangesetId;

/// A history as the parents of each node, by position. A node's parents come before it and
/// are distinct; the first is its first parent.
type Shape = Vec<Vec<usize>>;

/// A line of `len` nodes.
fn line() -> impl Strategy<Value = Shape> {
    (1usize..200).prop_map(|len| {
        (0..len)
            .map(|i| if i == 0 { vec![] } else { vec![i - 1] })
            .collect()
    })
}

/// A main line with short side branches that merge back into it. While a branch grows,
/// the main line may grow too, or not; the merge usually has the main line as its first
/// parent.
fn side_branches() -> impl Strategy<Value = Shape> {
    vec((0usize..4, 0usize..3, any::<bool>()), 1..24).prop_map(|steps| {
        let mut shape: Shape = vec![vec![]];
        let mut main = 0;
        let push = |shape: &mut Shape, parents: Vec<usize>| {
            shape.push(parents);
            shape.len() - 1
        };
        for (branch_len, main_len, branch_first) in steps {
            let mut tip = main;
            for _ in 0..branch_len {
                tip = push(&mut shape, vec![tip]);
            }
            for _ in 0..main_len {
                main = push(&mut shape, vec![main]);
            }
            main = if branch_len == 0 {
                push(&mut shape, vec![main])
            } else if branch_first {
                push(&mut shape, vec![tip, main])
            } else {
                push(&mut shape, vec![main, tip])
            };
        }
        shape
    })
}

/// Two lines that merge each other again and again, so their tips have two merge bases.
fn criss_cross() -> impl Strategy<Value = Shape> {
    vec(0u8..4, 1..16).prop_map(|steps| {
        let mut shape: Shape = vec![vec![], vec![0], vec![0]];
        let (mut a, mut b) = (1, 2);
        for step in steps {
            match step {
                0 => {
                    shape.push(vec![a]);
                    a = shape.len() - 1;
                }
                1 => {
                    shape.push(vec![b]);
                    b = shape.len() - 1;
                }
                _ => {
                    shape.push(vec![a, b]);
                    shape.push(vec![b, a]);
                    (a, b) = (shape.len() - 2, shape.len() - 1);
                }
            }
        }
        shape
    })
}

/// A random history: each node is a new root with probability `root_percent`, else it has
/// a number of parents drawn from `parent_counts`, picked among the `window` nodes before
/// it. Picks that repeat a parent are dropped, so parents stay distinct.
fn dag(
    max_len: usize,
    root_percent: u8,
    parent_counts: &'static [usize],
    window: usize,
) -> impl Strategy<Value = Shape> {
    vec((0u8..100, any::<u8>(), any::<[u16; 6]>()), 1..max_len).prop_map(move |nodes| {
        let mut shape: Shape = Vec::new();
        for (i, (root, count, picks)) in nodes.into_iter().enumerate() {
            if i == 0 || root < root_percent {
                shape.push(vec![]);
                continue;
            }
            let count = parent_counts[usize::from(count) % parent_counts.len()];
            let low = i.saturating_sub(window);
            let mut parents = Vec::new();
            for pick in picks.into_iter().take(count) {
                let parent = low + usize::from(pick) % (i - low);
                if !parents.contains(&parent) {
                    parents.push(parent);
                }
            }
            shape.push(parents);
        }
        shape
    })
}

fn merge_heavy() -> impl Strategy<Value = Shape> {
    dag(48, 0, &[1, 2, 2, 3], 8)
}

fn octopus() -> impl Strategy<Value = Shape> {
    dag(48, 0, &[1, 1, 3, 4, 5, 6], 12)
}

fn several_roots() -> impl Strategy<Value = Shape> {
    dag(48, 15, &[1, 1, 2, 3], 20)
}

/// A generated case: a history, a salt for its ids, and numbers to pick query arguments
/// and insertion orders from.
#[derive(Debug, Clone)]
struct Case {
    shape: Shape,
    ids: Vec<ChangesetId>,
    picks: Vec<u32>,
}

impl Case {
    fn new((shape, salt, picks): (Shape, u64, Vec<u32>)) -> Self {
        let ids = (0..shape.len())
            .map(|i| {
                let mut bytes = salt.to_le_bytes().to_vec();
                bytes.extend_from_slice(&i.to_le_bytes());
                ChangesetId::of(&bytes)
            })
            .collect();
        Self { shape, ids, picks }
    }

    fn parents_of(&self, i: usize) -> Vec<ChangesetId> {
        self.shape[i].iter().map(|&p| self.ids[p]).collect()
    }

    /// The graph, with nodes added in the order of the shape.
    fn graph(&self) -> Graph {
        self.graph_in_order(&(0..self.shape.len()).collect::<Vec<_>>())
    }

    fn graph_in_order(&self, order: &[usize]) -> Graph {
        let mut graph = Graph::new();
        for &i in order {
            assert!(graph.add(self.ids[i], &self.parents_of(i)).unwrap());
        }
        graph
    }

    /// Another order that adds parents before children, chosen with `picks`.
    fn shuffled_order(&self, picks: &[u32]) -> Vec<usize> {
        let len = self.shape.len();
        let mut placed = vec![false; len];
        let mut order = Vec::with_capacity(len);
        for k in 0..len {
            let ready: Vec<usize> = (0..len)
                .filter(|&i| !placed[i] && self.shape[i].iter().all(|&p| placed[p]))
                .collect();
            let pick = picks.get(k % picks.len().max(1)).copied().unwrap_or(0);
            let next = ready[pick as usize % ready.len()];
            placed[next] = true;
            order.push(next);
        }
        order
    }

    /// The `k`th node picked for a query.
    fn pick(&self, k: usize) -> ChangesetId {
        let pick = self
            .picks
            .get(k % self.picks.len().max(1))
            .copied()
            .unwrap_or(0);
        self.ids[pick as usize % self.ids.len()]
    }

    fn model(&self) -> Model {
        Model::new(self)
    }
}

fn case(shape: impl Strategy<Value = Shape>) -> impl Strategy<Value = Case> {
    (shape, any::<u64>(), vec(any::<u32>(), 1..48)).prop_map(Case::new)
}

/// The naive model.
struct Model {
    parents: BTreeMap<ChangesetId, Vec<ChangesetId>>,
    generation: BTreeMap<ChangesetId, u32>,
}

impl Model {
    fn new(case: &Case) -> Self {
        let mut parents = BTreeMap::new();
        let mut generation = BTreeMap::new();
        for (i, &id) in case.ids.iter().enumerate() {
            let own = case.parents_of(i);
            let highest = own.iter().map(|p| generation[p]).max().unwrap_or(0);
            generation.insert(id, highest + 1);
            parents.insert(id, own);
        }
        Self {
            parents,
            generation,
        }
    }

    /// `from` and every node reachable from it through parents.
    fn ancestors(&self, from: &[ChangesetId]) -> BTreeSet<ChangesetId> {
        let mut seen: BTreeSet<ChangesetId> = from.iter().copied().collect();
        let mut queue: VecDeque<ChangesetId> = from.iter().copied().collect();
        while let Some(node) = queue.pop_front() {
            for &parent in &self.parents[&node] {
                if seen.insert(parent) {
                    queue.push_back(parent);
                }
            }
        }
        seen
    }

    /// `ids` ordered as results are: generation descending, then id ascending.
    fn in_result_order(&self, ids: impl IntoIterator<Item = ChangesetId>) -> Vec<ChangesetId> {
        let mut ids: Vec<ChangesetId> = ids.into_iter().collect();
        ids.sort_by_key(|id| (Reverse(self.generation[id]), *id));
        ids
    }

    /// The common ancestors of `a` and `b` that are not an ancestor of another common
    /// ancestor, given the ancestors of every node.
    fn merge_bases(
        &self,
        ancestors: &BTreeMap<ChangesetId, BTreeSet<ChangesetId>>,
        a: ChangesetId,
        b: ChangesetId,
    ) -> Vec<ChangesetId> {
        let common: BTreeSet<ChangesetId> = ancestors[&a]
            .intersection(&ancestors[&b])
            .copied()
            .collect();
        let maximal = common
            .iter()
            .copied()
            .filter(|&c| !common.iter().any(|&d| d != c && ancestors[&d].contains(&c)));
        self.in_result_order(maximal)
    }

    /// The first-parent chain from `id` down to its root, `id` first.
    fn first_parent_chain(&self, id: ChangesetId) -> Vec<ChangesetId> {
        let mut chain = vec![id];
        while let Some(&parent) = self.parents[chain.last().unwrap()].first() {
            chain.push(parent);
        }
        chain
    }

    /// Whether a breadth-first search from `from` that never enters `avoid` reaches a root.
    fn reaches_a_root_avoiding(&self, from: ChangesetId, avoid: ChangesetId) -> bool {
        let mut seen = BTreeSet::from([from]);
        let mut queue = VecDeque::from([from]);
        while let Some(node) = queue.pop_front() {
            if self.parents[&node].is_empty() {
                return true;
            }
            for &parent in &self.parents[&node] {
                if parent != avoid && seen.insert(parent) {
                    queue.push_back(parent);
                }
            }
        }
        false
    }

    /// The nodes that every path from `id` down to a root passes through, `id` included.
    fn dominators(&self, id: ChangesetId) -> BTreeSet<ChangesetId> {
        self.ancestors(&[id])
            .into_iter()
            .filter(|&d| d == id || !self.reaches_a_root_avoiding(id, d))
            .collect()
    }
}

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
