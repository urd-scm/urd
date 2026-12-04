//! Ranges of history: the changesets reachable from some heads and not from others.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::iter::FusedIterator;

use urd_types::id::ChangesetId;

use crate::frontier::Frontier;
use crate::{Graph, GraphError};

impl Graph {
    /// Every changeset that is in `include` or an ancestor of one, and is neither in
    /// `exclude` nor an ancestor of one, as a lazy iterator.
    ///
    /// `range(&[], &[b])` is `b` and all its ancestors; `range(&[a], &[b])` is what `a..b`
    /// means. The changesets come by generation, highest first, then by id. Each is
    /// computed when the iterator gets to it, so taking the first few of a long range
    /// costs little.
    ///
    /// # Errors
    ///
    /// [`GraphError::UnknownChangeset`] if a changeset of `exclude` or `include` is not in
    /// the graph.
    pub fn range(
        &self,
        exclude: &[ChangesetId],
        include: &[ChangesetId],
    ) -> Result<Range<'_>, GraphError> {
        let mut range = Range {
            graph: self,
            include: BTreeSet::new(),
            exclude: Frontier::default(),
        };
        for &id in exclude {
            let index = self.find(id)?;
            range.exclude.insert(self.node(index).generation, index);
        }
        for &id in include {
            let index = self.find(id)?;
            range
                .include
                .insert((Reverse(self.node(index).generation), id, index));
        }
        Ok(range)
    }
}

/// The changesets of a range of history, from [`Graph::range`].
///
/// The included side is a queue ordered like the result: generation descending, then id
/// ascending. The excluded side is a [frontier](crate#queries), lowered to the generation
/// of each node the queue gives, so that its work stays near the result. A node of the
/// queue is excluded exactly when the lowered frontier holds it; an excluded node is
/// skipped and its parents are not queued, since they are all excluded too. An included
/// node is yielded and its parents are queued.
#[derive(Clone, Debug)]
pub struct Range<'g> {
    graph: &'g Graph,
    /// The included nodes waiting, in the order of the result.
    include: BTreeSet<(Reverse<u32>, ChangesetId, u32)>,
    /// The excluded nodes, standing for their ancestors.
    exclude: Frontier,
}

impl Iterator for Range<'_> {
    type Item = ChangesetId;

    fn next(&mut self) -> Option<ChangesetId> {
        while let Some((Reverse(generation), id, index)) = self.include.pop_first() {
            self.exclude.lower(self.graph, generation);
            if self.exclude.contains(generation, index) {
                continue;
            }
            for parent in self.graph.parent_indexes(index) {
                let generation = self.graph.node(parent).generation;
                self.include
                    .insert((Reverse(generation), self.graph.id(parent), parent));
            }
            return Some(id);
        }
        None
    }
}

impl FusedIterator for Range<'_> {}
