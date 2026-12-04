//! Frontiers: sets of nodes that stand for themselves and all their ancestors, lowered
//! through the skip tree.

use std::cmp::Reverse;
use std::collections::BTreeSet;

use crate::graph::{Graph, Tree};

/// A set of nodes, kept highest generation first, that stands for the nodes and all their
/// ancestors.
#[derive(Clone, Debug, Default)]
pub(crate) struct Frontier {
    nodes: BTreeSet<(Reverse<u32>, u32)>,
}

impl Frontier {
    /// Adds the node at `index`, of generation `generation`.
    pub(crate) fn insert(&mut self, generation: u32, index: u32) {
        self.nodes.insert((Reverse(generation), index));
    }

    /// Whether the node at `index`, of generation `generation`, is in the frontier itself.
    pub(crate) fn contains(&self, generation: u32, index: u32) -> bool {
        self.nodes.contains(&(Reverse(generation), index))
    }

    /// The nodes, as `(generation, index)`, highest generation first.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.nodes
            .iter()
            .map(|&(Reverse(generation), index)| (generation, index))
    }

    /// Lowers the frontier to `generation`: afterwards no node is above it, and the
    /// ancestors of the frontier at or below it are the same as before.
    ///
    /// Each node above `generation`, highest first, is replaced by its farthest skip-tree
    /// ancestor whose generation is still at least `generation`; if that is the node
    /// itself, by its parents. The first consequence in the [crate documentation](crate)
    /// is why this keeps the ancestors at or below `generation`.
    pub(crate) fn lower(&mut self, graph: &Graph, generation: u32) {
        while let Some(&(Reverse(top), index)) = self.nodes.first() {
            if top <= generation {
                return;
            }
            self.nodes.pop_first();
            let (far, far_node) =
                graph.climb_while(Tree::Skip, index, |node| node.generation >= generation);
            if far == index {
                for parent in graph.parent_indexes(index) {
                    self.insert(graph.node(parent).generation, parent);
                }
            } else {
                self.insert(far_node.generation, far);
            }
        }
    }
}
