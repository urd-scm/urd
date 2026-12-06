//! A history as a map of parents, and the questions on it answered by their definitions:
//! ancestors by a search, merge bases from the sets of common ancestors, ranges as sets,
//! ordered as a dense graph of the same history orders them.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use urd_graph::Graph;
use urd_types::id::ChangesetId;

/// The changesets of a history and their parents, added parents first.
#[derive(Clone, Debug, Default)]
pub struct History {
    parents: BTreeMap<ChangesetId, Vec<ChangesetId>>,
    /// The same history, for the generations that order a range.
    graph: Graph,
}

impl History {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `id` with `parents`, if every parent is in the history: returns whether it is
    /// there now.
    pub fn add(&mut self, id: ChangesetId, parents: &[ChangesetId]) -> bool {
        if self.parents.contains_key(&id) {
            return true;
        }
        if !parents.iter().all(|p| self.parents.contains_key(p)) {
            return false;
        }
        self.graph.add(id, parents).unwrap();
        self.parents.insert(id, parents.to_vec());
        true
    }

    pub fn contains(&self, id: ChangesetId) -> bool {
        self.parents.contains_key(&id)
    }

    pub fn parents(&self, id: ChangesetId) -> &[ChangesetId] {
        &self.parents[&id]
    }

    pub fn len(&self) -> usize {
        self.parents.len()
    }

    /// Every changeset of the history, in the order of ids.
    pub fn ids(&self) -> impl Iterator<Item = ChangesetId> + '_ {
        self.parents.keys().copied()
    }

    /// `ids` and all their ancestors, by a search.
    pub fn ancestors(&self, ids: &[ChangesetId]) -> BTreeSet<ChangesetId> {
        let mut seen = BTreeSet::new();
        let mut next = ids.to_vec();
        while let Some(id) = next.pop() {
            if seen.insert(id) {
                next.extend(self.parents(id));
            }
        }
        seen
    }

    /// Whether `a` is `b` or an ancestor of it.
    pub fn is_ancestor(&self, a: ChangesetId, b: ChangesetId) -> bool {
        self.ancestors(&[b]).contains(&a)
    }

    /// The common ancestors of `a` and `b` that are no proper ancestor of another one, in
    /// the order of a range.
    pub fn merge_bases(&self, a: ChangesetId, b: ChangesetId) -> Vec<ChangesetId> {
        let common: BTreeSet<_> = self
            .ancestors(&[a])
            .intersection(&self.ancestors(&[b]))
            .copied()
            .collect();
        let below_another: BTreeSet<_> = common
            .iter()
            .flat_map(|&c| self.ancestors(self.parents(c)))
            .collect();
        self.ordered(common.difference(&below_another).copied())
    }

    /// The changeset `n` first parents down from `id`, if the chain is that long.
    pub fn first_parent_ancestor(&self, id: ChangesetId, n: u64) -> Option<ChangesetId> {
        let mut at = id;
        for _ in 0..n {
            at = *self.parents(at).first()?;
        }
        Some(at)
    }

    /// The changesets of `include` and their ancestors that are not in `exclude` nor
    /// ancestors of one, in the order of a range.
    pub fn range(&self, include: &[ChangesetId], exclude: &[ChangesetId]) -> Vec<ChangesetId> {
        let excluded = self.ancestors(exclude);
        let included = self.ancestors(include);
        self.ordered(included.difference(&excluded).copied())
    }

    /// `ids` in the order of a range: the highest generation of the dense graph first, then
    /// the smaller id.
    pub fn ordered(&self, ids: impl IntoIterator<Item = ChangesetId>) -> Vec<ChangesetId> {
        let mut ids: Vec<_> = ids.into_iter().collect();
        ids.sort_by_key(|&id| (Reverse(self.graph.generation(id).unwrap()), id));
        ids
    }
}
