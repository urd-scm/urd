//! Ancestry: whether one changeset is an ancestor of another, and first-parent
//! ancestors.

use urd_types::id::ChangesetId;

use crate::frontier::Frontier;
use crate::graph::Tree;
use crate::{Graph, GraphError};

impl Graph {
    /// Whether changeset `a` is `b` or an ancestor of `b`: reachable from `b` through
    /// parents.
    ///
    /// # Errors
    ///
    /// [`GraphError::UnknownChangeset`] if `a` or `b` is not in the graph.
    pub fn is_ancestor(&self, a: ChangesetId, b: ChangesetId) -> Result<bool, GraphError> {
        let a = self.find(a)?;
        let b = self.find(b)?;
        Ok(self.is_ancestor_index(a, b))
    }

    /// [`Self::is_ancestor`] on indexes.
    pub(crate) fn is_ancestor_index(&self, a: u32, b: u32) -> bool {
        if a == b {
            return true;
        }
        let generation = self.node(a).generation;
        let b_generation = self.node(b).generation;
        if generation >= b_generation {
            return false;
        }
        let mut frontier = Frontier::default();
        frontier.insert(b_generation, b);
        frontier.lower(self, generation);
        frontier.contains(generation, a)
    }

    /// The ancestor of changeset `id` reached by following the first parent `n` times
    /// (`id~n`), or `None` if the first-parent chain is shorter.
    ///
    /// # Errors
    ///
    /// [`GraphError::UnknownChangeset`] if `id` is not in the graph.
    pub fn first_parent_ancestor(
        &self,
        id: ChangesetId,
        n: u64,
    ) -> Result<Option<ChangesetId>, GraphError> {
        let start = self.find(id)?;
        let depth = self.node(start).depth(Tree::FirstParent);
        let target = u32::try_from(n).ok().and_then(|n| depth.checked_sub(n));
        Ok(target.map(|target| self.id(self.ancestor_at_depth(Tree::FirstParent, start, target))))
    }
}
