//! The queries of the graph over a source of records: ancestry, first-parent ancestors and
//! merge bases.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::Arc;

use urd_types::id::ChangesetId;

use crate::graph::Tree;
use crate::stored::frontier::Frontier;
use crate::stored::read::{Node, Reader};
use crate::stored::{QueryError, Record, Records};

/// Whether changeset `a` is `b` or an ancestor of `b`, from records read from `source`:
/// what [`Graph::is_ancestor`](crate::Graph::is_ancestor) answers.
///
/// False at once when the generation of `a` is not below that of `b`. Otherwise `{b}` is
/// lowered to the generation of `a`, which then is an ancestor exactly when the frontier
/// holds it (see the [crate documentation](crate#queries)).
///
/// # Errors
///
/// [`QueryError::Unknown`] if `a` or `b` has no record, and the other errors of a query
/// over a source: see [`QueryError`].
pub async fn is_ancestor<R: Records>(
    mut source: R,
    a: ChangesetId,
    b: ChangesetId,
) -> Result<bool, QueryError<R::Error>> {
    let source = &mut source;
    let mut reader = Reader::default();
    let a = reader.argument(source, a).await?;
    let b = reader.argument(source, b).await?;
    if a.id == b.id {
        return Ok(true);
    }
    if a.generation() >= b.generation() {
        return Ok(false);
    }
    let mut frontier = Frontier::default();
    frontier.insert(b);
    frontier.lower(&mut reader, source, a.generation()).await?;
    Ok(frontier.contains(&a))
}

/// The ancestor of changeset `id` reached by following the first parent `n` times
/// (`id~n`), or `None` if the first-parent chain is shorter, from records read from
/// `source`: what [`Graph::first_parent_ancestor`](crate::Graph::first_parent_ancestor)
/// answers.
///
/// # Errors
///
/// [`QueryError::Unknown`] if `id` has no record, and the other errors of a query over a
/// source: see [`QueryError`].
pub async fn first_parent_ancestor<R: Records>(
    mut source: R,
    id: ChangesetId,
    n: u64,
) -> Result<Option<ChangesetId>, QueryError<R::Error>> {
    let source = &mut source;
    let mut reader = Reader::default();
    let start = reader.argument(source, id).await?;
    let Some(depth) = start.record.p1_depth.checked_sub(n) else {
        return Ok(None);
    };
    let ancestor = reader
        .ancestor_at_depth(source, Tree::FirstParent, start, depth)
        .await?;
    Ok(Some(ancestor.id))
}

/// The merge bases of changesets `a` and `b`, from records read from `source`: their
/// common ancestors that are not an ancestor of another common ancestor, ordered by
/// generation, highest first, then by id. What
/// [`Graph::merge_bases`](crate::Graph::merge_bases) answers.
///
/// # Errors
///
/// [`QueryError::Unknown`] if `a` or `b` has no record, and the other errors of a query
/// over a source: see [`QueryError`].
pub async fn merge_bases<R: Records>(
    mut source: R,
    a: ChangesetId,
    b: ChangesetId,
) -> Result<Vec<ChangesetId>, QueryError<R::Error>> {
    let source = &mut source;
    let mut reader = Reader::default();
    let a = reader.argument(source, a).await?;
    let b = reader.argument(source, b).await?;
    if a.id == b.id {
        return Ok(vec![a.id]);
    }
    // The nearest common ancestor in the skip tree: the merge bases are this node alone,
    // or all above it (the second consequence in the crate documentation).
    let nearest = reader
        .nearest_common_ancestor(source, Tree::Skip, a.clone(), b.clone())
        .await?;
    if let Some(nearest) = &nearest
        && (nearest.id == a.id || nearest.id == b.id)
    {
        return Ok(vec![nearest.id]);
    }
    let floor = nearest.as_ref().map_or(0, Node::generation);

    // Common ancestors are at most as high as the lower of the two: lower each side to
    // that generation, then paint down from both.
    let top = a.generation().min(b.generation());
    let mut paint = Paint::new(floor);
    for (start, colour) in [(a, A), (b, B)] {
        let mut frontier = Frontier::default();
        frontier.insert(start);
        frontier.lower(&mut reader, source, top).await?;
        for node in frontier.nodes() {
            paint.add(node, colour);
        }
    }
    let mut found = paint.run(&mut reader, source).await?;
    if found.is_empty() {
        found.extend(nearest);
    }
    found.sort_unstable_by_key(Node::key);
    Ok(found.into_iter().map(|node| node.id).collect())
}

/// Reached from the first changeset.
const A: u8 = 1;
/// Reached from the second changeset.
const B: u8 = 2;
/// Reached from a common ancestor already found: not a merge base.
const STALE: u8 = 4;

/// The two-colour search for merge bases, as [`Graph::merge_bases`](crate::Graph::merge_bases)
/// runs it.
///
/// Nodes are taken highest generation first, so a node is taken only after every node
/// that can reach it in the search. A node taken with both colours, and not stale, is a
/// merge base: no common ancestor reaches it, or it would be stale. Each node passes its
/// colours to its parents, and a merge base passes them on as stale.
///
/// The search stops when no waiting node carries one of the colours without being stale:
/// from then on, any node reached with both colours is stale.
struct Paint {
    /// The nodes waiting, highest generation first.
    queue: BTreeMap<(Reverse<u64>, ChangesetId), Arc<Record>>,
    /// The colours of each node reached.
    colours: BTreeMap<ChangesetId, u8>,
    /// How many waiting nodes carry A and are not stale, and the same for B.
    live: [usize; 2],
    /// Nodes at or below this generation are left out.
    floor: u64,
}

impl Paint {
    fn new(floor: u64) -> Self {
        Self {
            queue: BTreeMap::new(),
            colours: BTreeMap::new(),
            live: [0; 2],
            floor,
        }
    }

    /// Adds `colours` to `node`, and queues it if it is new. Nodes taken already are never
    /// reached again: they are above every node still to come.
    fn add(&mut self, node: Node, colours: u8) {
        if node.generation() <= self.floor {
            return;
        }
        let old = self.colours.entry(node.id).or_insert(0);
        let new = *old | colours;
        if new == *old {
            return;
        }
        let was = std::mem::replace(old, new);
        if was == 0 {
            self.queue.insert(node.key(), node.record);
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
    async fn run<R: Records>(
        mut self,
        reader: &mut Reader,
        source: &mut R,
    ) -> Result<Vec<Node>, QueryError<R::Error>> {
        let mut found = Vec::new();
        while self.live.iter().all(|&live| live > 0) {
            let Some(((_, id), record)) = self.queue.pop_first() else {
                break;
            };
            let node = Node { id, record };
            let colours = self.colours.get(&id).copied().unwrap_or(0);
            self.count(colours, false);
            let mut down = colours;
            if colours & (A | B) == A | B && colours & STALE == 0 {
                found.push(node.clone());
                down |= STALE;
            }
            for parent in reader.parents(source, &node).await? {
                self.add(parent, down);
            }
        }
        Ok(found)
    }
}
