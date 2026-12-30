//! Generated histories and a naive model of them, shared by the test files.
//!
//! Histories come in several shapes, generated on purpose: one long line; a line with short
//! side branches that merge back; merge-heavy graphs; criss-cross merges, which have two
//! merge bases; merges of three or more parents; and histories with several roots.
//!
//! The model answers every question by breadth-first search over a map of parents, written
//! to be obviously correct and nothing else.

#![allow(
    dead_code,
    reason = "each test file uses its own part of the shared helpers"
)]
#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use proptest::collection::vec;
use proptest::prelude::*;
use urd_graph::Graph;
use urd_types::id::ChangesetId;

/// A history as the parents of each node, by position. A node's parents come before it and
/// are distinct; the first is its first parent.
pub(crate) type Shape = Vec<Vec<usize>>;

/// A line of `len` nodes.
pub(crate) fn line() -> impl Strategy<Value = Shape> {
    (1usize..200).prop_map(|len| {
        (0..len)
            .map(|i| if i == 0 { vec![] } else { vec![i - 1] })
            .collect()
    })
}

/// A main line with short side branches that merge back into it. While a branch grows,
/// the main line may grow too, or not; the merge usually has the main line as its first
/// parent.
pub(crate) fn side_branches() -> impl Strategy<Value = Shape> {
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
pub(crate) fn criss_cross() -> impl Strategy<Value = Shape> {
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

pub(crate) fn merge_heavy() -> impl Strategy<Value = Shape> {
    dag(48, 0, &[1, 2, 2, 3], 8)
}

pub(crate) fn octopus() -> impl Strategy<Value = Shape> {
    dag(48, 0, &[1, 1, 3, 4, 5, 6], 12)
}

pub(crate) fn several_roots() -> impl Strategy<Value = Shape> {
    dag(48, 15, &[1, 1, 2, 3], 20)
}

/// A generated case: a history, a salt for its ids, and numbers to pick query arguments
/// and insertion orders from.
#[derive(Debug, Clone)]
pub(crate) struct Case {
    pub(crate) shape: Shape,
    pub(crate) ids: Vec<ChangesetId>,
    pub(crate) picks: Vec<u32>,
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

    pub(crate) fn parents_of(&self, i: usize) -> Vec<ChangesetId> {
        self.shape[i].iter().map(|&p| self.ids[p]).collect()
    }

    /// The graph, with nodes added in the order of the shape.
    pub(crate) fn graph(&self) -> Graph {
        self.graph_in_order(&(0..self.shape.len()).collect::<Vec<_>>())
    }

    pub(crate) fn graph_in_order(&self, order: &[usize]) -> Graph {
        let mut graph = Graph::new();
        for &i in order {
            assert!(graph.add(self.ids[i], &self.parents_of(i)).unwrap());
        }
        graph
    }

    /// Another order that adds parents before children, chosen with `picks`.
    pub(crate) fn shuffled_order(&self, picks: &[u32]) -> Vec<usize> {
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
    pub(crate) fn pick(&self, k: usize) -> ChangesetId {
        let pick = self
            .picks
            .get(k % self.picks.len().max(1))
            .copied()
            .unwrap_or(0);
        self.ids[pick as usize % self.ids.len()]
    }

    pub(crate) fn model(&self) -> Model {
        Model::new(self)
    }
}

pub(crate) fn case(shape: impl Strategy<Value = Shape>) -> impl Strategy<Value = Case> {
    (shape, any::<u64>(), vec(any::<u32>(), 1..48)).prop_map(Case::new)
}

/// The naive model.
pub(crate) struct Model {
    pub(crate) parents: BTreeMap<ChangesetId, Vec<ChangesetId>>,
    pub(crate) generation: BTreeMap<ChangesetId, u32>,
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
    pub(crate) fn ancestors(&self, from: &[ChangesetId]) -> BTreeSet<ChangesetId> {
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
    pub(crate) fn in_result_order(
        &self,
        ids: impl IntoIterator<Item = ChangesetId>,
    ) -> Vec<ChangesetId> {
        let mut ids: Vec<ChangesetId> = ids.into_iter().collect();
        ids.sort_by_key(|id| (Reverse(self.generation[id]), *id));
        ids
    }

    /// The common ancestors of `a` and `b` that are not an ancestor of another common
    /// ancestor, given the ancestors of every node.
    pub(crate) fn merge_bases(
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
    pub(crate) fn first_parent_chain(&self, id: ChangesetId) -> Vec<ChangesetId> {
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
    pub(crate) fn dominators(&self, id: ChangesetId) -> BTreeSet<ChangesetId> {
        self.ancestors(&[id])
            .into_iter()
            .filter(|&d| d == id || !self.reaches_a_root_avoiding(id, d))
            .collect()
    }
}
