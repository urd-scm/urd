//! The record of a new changeset, from its parents' records.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use urd_types::id::ChangesetId;

use crate::graph::Tree;
use crate::stored::read::{Node, Reader};
use crate::stored::record::jump_depth;
use crate::stored::{QueryError, Record, Records};

/// The record of a new changeset whose parents, first parent first, are `parents`, each
/// with its record.
///
/// The caller holds the parents' records already, so they are not read again. The function
/// reads from `source` only what else it needs: on each tree, at most the jump target of
/// the parent the new changeset hangs from; and for a merge, the nodes on the way to the
/// nearest common ancestor of its parents in the skip tree. It does not look at the new
/// changeset's own id.
///
/// The record is the one [`Graph::record`](crate::Graph::record) gives, with the parents:
/// so records computed this way, parents before children, are the records of the graph.
///
/// # Errors
///
/// [`NewRecordError::DuplicateParent`] if `parents` names one changeset twice; otherwise a
/// [`QueryError`]: the source failed, a record names a changeset that has none, or the
/// records contradict each other (a parent's record that contradicts itself is
/// [`QueryError::Inconsistent`] with that parent's id).
pub async fn new_record<R: Records>(
    mut source: R,
    parents: &[(ChangesetId, Record)],
) -> Result<Record, NewRecordError<R::Error>> {
    let mut seen = BTreeSet::new();
    if let Some(&(twice, _)) = parents.iter().find(|&&(parent, _)| !seen.insert(parent)) {
        return Err(NewRecordError::DuplicateParent(twice));
    }
    let mut reader = Reader::default();
    let mut nodes = Vec::with_capacity(parents.len());
    for (id, record) in parents {
        if record.check().is_err() {
            return Err(QueryError::Inconsistent { id: *id }.into());
        }
        let node = Node {
            id: *id,
            record: Arc::new(record.clone()),
        };
        reader.keep(&node);
        nodes.push(node);
    }
    let Some(first) = nodes.first() else {
        return Ok(Record::ROOT);
    };
    let source = &mut source;

    // The highest parent, and the first of them if several share its generation.
    let highest = nodes.iter().fold(first, |highest, node| {
        if node.generation() > highest.generation() {
            node
        } else {
            highest
        }
    });
    let too_deep = |node: &Node| QueryError::Inconsistent { id: node.id };
    let generation = highest
        .generation()
        .checked_add(1)
        .ok_or_else(|| too_deep(highest))?;
    let p1_depth = first
        .record
        .p1_depth
        .checked_add(1)
        .ok_or_else(|| too_deep(first))?;
    let p1_skew = child_skew(&mut reader, source, Tree::FirstParent, first).await?;

    // One parent: that parent. Several: their nearest common ancestor in the skip tree, if
    // they sit in one skip tree.
    let mut skip_parent = Some(first.clone());
    for parent in &nodes[1..] {
        let Some(nearest) = skip_parent else {
            break;
        };
        skip_parent = reader
            .nearest_common_ancestor(source, Tree::Skip, nearest, parent.clone())
            .await?;
    }
    let (skip_depth, skip_skew) = match &skip_parent {
        None => (0, None),
        Some(skip_parent) => (
            skip_parent
                .record
                .skip_depth
                .checked_add(1)
                .ok_or_else(|| too_deep(skip_parent))?,
            Some(child_skew(&mut reader, source, Tree::Skip, skip_parent).await?),
        ),
    };

    Ok(Record {
        parents: parents.iter().map(|&(id, _)| id).collect(),
        generation,
        p1_depth,
        p1_skew: Some(p1_skew),
        skip_parent: skip_parent.map(|node| node.id),
        skip_depth,
        skip_skew,
    })
}

/// The jump pointer of a new child of `parent` in `tree`:
///
/// ```text
/// skew(n) = skew(skew(p))   if depth(p) − depth(skew(p)) == depth(skew(p)) − depth(skew(skew(p)))
///           p               otherwise
/// ```
///
/// The depth of a jump target depends only on the depth, so the test needs no record: the
/// jump target of `parent` is read only when the child jumps to the jump target's own.
async fn child_skew<R: Records>(
    reader: &mut Reader,
    source: &mut R,
    tree: Tree,
    parent: &Node,
) -> Result<ChangesetId, QueryError<R::Error>> {
    let depth = parent.record.depth(tree);
    if depth == 0 {
        // The root of its tree, which points to itself: the test holds, and the child
        // points to the root.
        return Ok(parent.id);
    }
    let skew_depth = jump_depth(depth);
    if depth - skew_depth != skew_depth - jump_depth(skew_depth) {
        return Ok(parent.id);
    }
    let skew = reader.jump(source, tree, parent).await?;
    Ok(skew.record.skew(tree).unwrap_or(skew.id))
}

/// Why the record of a new changeset can't be computed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewRecordError<E> {
    /// The parents name this changeset twice: a changeset's parents are distinct.
    DuplicateParent(ChangesetId),
    /// Reading the records it needs failed.
    Query(QueryError<E>),
}

impl<E> From<QueryError<E>> for NewRecordError<E> {
    fn from(error: QueryError<E>) -> Self {
        Self::Query(error)
    }
}

impl<E: fmt::Display> fmt::Display for NewRecordError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateParent(parent) => write!(f, "the parents name {parent} twice"),
            Self::Query(error) => error.fmt(f),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for NewRecordError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DuplicateParent(_) => None,
            Self::Query(error) => Some(error),
        }
    }
}
