//! Merge bases: the maximal common ancestors of two changesets.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};

use urd_types::id::ChangesetId;

use crate::frontier::Frontier;
use crate::graph::Tree;
use crate::{Graph, GraphError};

/// Reached from the first changeset.
const A: u8 = 1;
/// Reached from the second changeset.
const B: u8 = 2;
/// Reached from a common ancestor already found: not a merge base.
const STALE: u8 = 4;

impl Graph {
    /// The merge bases of changesets `a` and `b`: their common ancestors that are not an
    /// ancestor of another common ancestor. A changeset counts as its own ancestor, so if
    /// `a` is an ancestor of `b` the result is `[a]`. Empty if they have no common
    /// ancestor.
    ///
    /// The result is ordered by generation, highest first, then by id.
    ///
    /// # Errors
    ///
    /// [`GraphError::UnknownChangeset`] if `a` or `b` is not in the graph.
    pub fn merge_bases(
        &self,
        a: ChangesetId,
        b: ChangesetId,
    ) -> Result<Vec<ChangesetId>, GraphError> {
        let a = self.find(a)?;
        let b = self.find(b)?;
        let mut bases: Vec<(Reverse<u32>, ChangesetId)> = self
            .merge_base_indexes(a, b)
            .into_iter()
            .map(|index| (Reverse(self.node(index).generation), self.id(index)))
            .collect();
        bases.sort_unstable();
        Ok(bases.into_iter().map(|(_, id)| id).collect())
    }

    /// [`Self::merge_bases`] on indexes, in no particular order.
    fn merge_base_indexes(&self, a: u32, b: u32) -> Vec<u32> {
        if a == b {
            return vec![a];
        }
        // The nearest common ancestor in the skip tree: the merge bases are this node
        // alone, or all above it (the second consequence in the crate documentation).
        let nearest = self.nearest_common_ancestor(Tree::Skip, a, b);
        if let Some(nearest) = nearest
            && (nearest == a || nearest == b)
        {
            return vec![nearest];
        }
        let floor = nearest.map_or(0, |nearest| self.node(nearest).generation);

        // Common ancestors are at most as high as the lower of the two: lower each side to
        // that generation, then paint down from both.
        let top = self.node(a).generation.min(self.node(b).generation);
        let mut paint = Paint::new(floor);
        for (start, colour) in [(a, A), (b, B)] {
            let mut frontier = Frontier::default();
            frontier.insert(self.node(start).generation, start);
            frontier.lower(self, top);
            for (generation, index) in frontier.iter() {
                paint.add(generation, index, colour);
            }
        }
        let found = paint.run(self);
        if found.is_empty() {
            nearest.into_iter().collect()
        } else {
            found
        }
    }
}

/// The two-colour search for merge bases.
///
/// Nodes are taken highest generation first, so a node is taken only after every node
/// that can reach it in the search. A node taken with both colours, and not stale, is a
/// merge base: no common ancestor reaches it, or it would be stale. Each node passes its
/// colours to its parents, and a merge base passes them on as stale.
///
/// The search stops when the next node is at or below the floor, or when no waiting node
/// carries one of the colours without being stale: from then on, any node reached with
/// both colours is stale.
struct Paint {
    /// The nodes waiting, highest generation first.
    queue: BTreeSet<(Reverse<u32>, u32)>,
    /// The colours of each node reached. Only probed, never iterated: no result depends
    /// on its order.
    colours: HashMap<u32, u8>,
    /// How many waiting nodes carry A and are not stale, and the same for B.
    live: [usize; 2],
    /// Nodes at or below this generation are left out.
    floor: u32,
}

impl Paint {
    fn new(floor: u32) -> Self {
        Self {
            queue: BTreeSet::new(),
            colours: HashMap::new(),
            live: [0; 2],
            floor,
        }
    }

    /// Adds `colours` to the node at `index`, and queues it if it is new. Nodes taken
    /// already are never reached again: they are above every node still to come.
    fn add(&mut self, generation: u32, index: u32, colours: u8) {
        if generation <= self.floor {
            return;
        }
        let old = self.colours.entry(index).or_insert(0);
        let new = *old | colours;
        if new == *old {
            return;
        }
        let was = std::mem::replace(old, new);
        if was == 0 {
            self.queue.insert((Reverse(generation), index));
        }
        self.count(was, false);
        self.count(new, true);
    }

    /// Counts a waiting node with `colours` in or out of [`Self::live`].
    fn count(&mut self, colours: u8, waiting: bool) {
        if colours & STALE != 0 {
            return;
        }
        for (live, colour) in self.live.iter_mut().zip([A, B]) {
            if colours & colour != 0 {
                *live = if waiting {
                    *live + 1
                } else {
                    live.saturating_sub(1)
                };
            }
        }
    }

    /// Runs the search, and returns the merge bases above the floor.
    fn run(mut self, graph: &Graph) -> Vec<u32> {
        let mut found = Vec::new();
        while self.live.iter().all(|&live| live > 0) {
            let Some((_, index)) = self.queue.pop_first() else {
                break;
            };
            let colours = self.colours.get(&index).copied().unwrap_or(0);
            self.count(colours, false);
            let mut down = colours;
            if colours & (A | B) == A | B && colours & STALE == 0 {
                found.push(index);
                down |= STALE;
            }
            for parent in graph.parent_indexes(index) {
                self.add(graph.node(parent).generation, parent, down);
            }
        }
        found
    }
}
