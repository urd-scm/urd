//! Errors of the graph.

use std::fmt;

use urd_types::id::ChangesetId;

/// Why the graph can't add a changeset or answer a query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphError {
    /// A query names a changeset that is not in the graph.
    UnknownChangeset(ChangesetId),
    /// A changeset's parent is not in the graph: parents are added before their children.
    MissingParent {
        /// The changeset being added.
        changeset: ChangesetId,
        /// Its first parent that is not in the graph.
        parent: ChangesetId,
    },
    /// A changeset names the same parent twice: a changeset's parents are distinct.
    DuplicateParent {
        /// The changeset being added.
        changeset: ChangesetId,
        /// The parent it names more than once.
        parent: ChangesetId,
    },
    /// The changeset is already in the graph, with other parents or the same ones in
    /// another order.
    ParentsDiffer {
        /// The changeset being added.
        changeset: ChangesetId,
    },
    /// The graph holds as many changesets, or as many parents of merges, as its indexes
    /// can count.
    Full,
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownChangeset(id) => write!(f, "unknown changeset {id}"),
            Self::MissingParent { changeset, parent } => write!(
                f,
                "changeset {changeset} has parent {parent}, which is not in the graph"
            ),
            Self::DuplicateParent { changeset, parent } => {
                write!(f, "changeset {changeset} names parent {parent} twice")
            }
            Self::ParentsDiffer { changeset } => write!(
                f,
                "changeset {changeset} is already in the graph with other parents"
            ),
            Self::Full => f.write_str("the graph holds as many changesets as it can"),
        }
    }
}

impl std::error::Error for GraphError {}
