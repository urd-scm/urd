//! Ranges of history over a source of records: the changesets reachable from some heads and
//! not from others, one at a time, with a state that can be put down and taken up again.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::Arc;

use urd_types::id::ChangesetId;

use crate::stored::frontier::Frontier;
use crate::stored::read::{Node, Reader};
use crate::stored::{QueryError, Record, Records};

/// Every changeset that is in `include` or an ancestor of one, and is neither in `exclude`
/// nor an ancestor of one, from records read from `source`, as a lazy [`Range`]: what
/// [`Graph::range`](crate::Graph::range) gives, in the same order.
///
/// This reads the records of the changesets given, and nothing else.
///
/// # Errors
///
/// [`QueryError::Unknown`] if a changeset of `exclude` or `include` has no record, and the
/// other errors of a query over a source: see [`QueryError`].
pub async fn range<R: Records>(
    mut source: R,
    exclude: &[ChangesetId],
    include: &[ChangesetId],
) -> Result<Range, QueryError<R::Error>> {
    let source = &mut source;
    let mut range = Range {
        reader: Reader::default(),
        include: BTreeMap::new(),
        exclude: Frontier::default(),
    };
    for &id in exclude {
        let node = range.reader.argument(source, id).await?;
        range.exclude.insert(node);
    }
    for &id in include {
        let node = range.reader.argument(source, id).await?;
        range.include.insert(node.key(), node.record);
    }
    Ok(range)
}

/// The changesets of a range of history, from [`range`], one at a time: each call of
/// [`Range::next`] does only the work its changeset needs.
///
/// The included side is a queue ordered like the result: generation descending, then id
/// ascending. The excluded side is a [frontier](crate#queries), lowered to the generation
/// of each changeset the queue gives. A changeset of the queue is excluded exactly when the
/// lowered frontier holds it: it is then skipped and its parents are not queued, since they
/// are all excluded too. Otherwise it is given and its parents are queued.
///
/// A range does not hold the source: each step takes one, so that several ranges can share
/// a source, and a step after a failed one can take another source. A step that fails
/// gives nothing and loses nothing: the range still stands for the same rest, its excluded
/// side perhaps partly lowered, and the next step tries again.
///
/// A range reads each record at most once while it lives, and forgets the records it can no
/// longer need: those above the generation it has reached.
///
/// # Putting a range down and taking it up again
///
/// [`Range::state`] gives the range's state as plain data: the changesets waiting on the
/// included side and the frontier of the excluded side. It is the two lists of a new range
/// that gives the rest of this one, in the same order, as if it had never stopped:
/// [`Range::resume`] makes it. The state after some steps is a function of the graph and
/// the arguments alone, and its size is that of the two frontiers, not of what the range
/// gave so far: on a line, one changeset a side.
#[derive(Clone, Debug)]
pub struct Range {
    reader: Reader,
    /// The included changesets waiting, in the order of the result.
    include: BTreeMap<(Reverse<u64>, ChangesetId), Arc<Record>>,
    /// The excluded changesets, standing for their ancestors.
    exclude: Frontier,
}

impl Range {
    /// The range whose state is `state`: it gives the rest of the range `state` came from.
    ///
    /// # Errors
    ///
    /// [`QueryError::Unknown`] if a changeset of `state` has no record, and the other errors
    /// of a query over a source: see [`QueryError`].
    pub async fn resume<R: Records>(
        source: R,
        state: &RangeState,
    ) -> Result<Self, QueryError<R::Error>> {
        range(source, &state.exclude, &state.include).await
    }

    /// The next changeset of the range, or `None` when it has given them all.
    ///
    /// # Errors
    ///
    /// The errors of a query over a source, as [`QueryError`] lists them. The range then
    /// still gives the same rest: the step can be taken again.
    pub async fn next<R: Records>(
        &mut self,
        mut source: R,
    ) -> Result<Option<ChangesetId>, QueryError<R::Error>> {
        let source = &mut source;
        while let Some((&key, record)) = self.include.first_key_value() {
            let node = Node {
                id: key.1,
                record: Arc::clone(record),
            };
            let generation = node.generation();
            self.exclude
                .lower(&mut self.reader, source, generation)
                .await?;
            let excluded = self.exclude.contains(&node);
            let parents = if excluded {
                Vec::new()
            } else {
                self.reader.parents(source, &node).await?
            };
            self.include.remove(&key);
            for parent in parents {
                self.include.insert(parent.key(), parent.record);
            }
            // Every changeset still to come, and every one the frontier still has to reach,
            // is at or below this generation.
            self.reader.forget_above(generation);
            if !excluded {
                return Ok(Some(node.id));
            }
        }
        Ok(None)
    }

    /// The state of the range: what [`Range::resume`] takes to give the rest of it.
    pub fn state(&self) -> RangeState {
        RangeState {
            exclude: self.exclude.nodes().map(|node| node.id).collect(),
            include: self.include.keys().map(|&(_, id)| id).collect(),
        }
    }
}

/// The state of a [`Range`], as plain data: the two lists of a range that gives the rest
/// of it. Each list is ordered by generation, highest first, then by id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct RangeState {
    /// The excluded side: changesets that stand for themselves and all their ancestors.
    pub exclude: Vec<ChangesetId>,
    /// The included side: the changesets waiting to be given, or skipped if excluded.
    pub include: Vec<ChangesetId>,
}

impl RangeState {
    /// Whether the range has given every changeset: no changeset waits on the included
    /// side.
    pub fn is_done(&self) -> bool {
        self.include.is_empty()
    }
}
