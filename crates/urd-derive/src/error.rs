//! Why a value could not be derived.

use std::error::Error;
use std::fmt;
use std::sync::Arc;

use urd_store::StoreError;
use urd_types::Hash;
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;

/// Why a value could not be derived.
///
/// Each variant is a kind of failure a caller handles in its own way:
///
/// - [`Store`](Self::Store): the store failed. Worth a retry: the same call again finishes
///   the work.
/// - [`Missing`](Self::Missing): an object or a mapping that must be in the store is not.
///   [`MissingNamed`](Self::MissingNamed) is the same, for the mapping of a changeset that
///   the value of another one names.
/// - [`Damaged`](Self::Damaged): an object or a mapping is in the store, but it does not
///   decode, or a stored map is not laid out as the rule of
///   [`shard`](urd_types::shard) says, or values contradict each other.
/// - [`Refused`](Self::Refused): the changeset is refused. This is a fact about the
///   changeset and its ancestors, the same on every machine: asking again gives the same
///   refusal.
/// - [`Conflict`](Self::Conflict): the store holds another value for a mapping. Two
///   computations of one fact disagree, which is a bug somewhere.
///
/// Whatever the error, the store holds no mapping without its data (rule 1 of the [crate
/// documentation](crate)).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum DeriveError {
    /// The store failed, with this error.
    Store(StoreError),
    /// An object or a mapping that must be in the store is not.
    Missing {
        /// What it is.
        what: What,
        /// Its id: for a mapping, the id of its changeset.
        id: Hash,
    },
    /// The mapping of changeset `id` is not in the store, though the value of changeset
    /// `needed_by`, which a derivation reads, names it.
    ///
    /// A value that names other changesets than the parents, as a graph record names
    /// ancestors further down, is written only after theirs (rule 1 of the [crate
    /// documentation](crate)). So a mapping was lost, or a value names a changeset that is
    /// not one of its ancestors.
    MissingNamed {
        /// The changeset whose mapping is missing.
        id: ChangesetId,
        /// The changeset whose value names it.
        needed_by: ChangesetId,
    },
    /// An object or a mapping is in the store, but is wrong.
    Damaged {
        /// What it is.
        what: What,
        /// Its id: for a mapping, the id of its changeset.
        id: Hash,
        /// What is wrong with it.
        cause: Arc<dyn Error + Send + Sync>,
    },
    /// The changeset is refused: its file changes don't apply to the tree of its first
    /// parent.
    Refused(Refusal),
    /// The store holds another value for the mapping of `changeset` than the one derived.
    /// It is kept: a mapping is never overwritten.
    Conflict {
        /// The name of the type of derived value ([`Derived::NAME`](crate::Derived::NAME)).
        name: &'static str,
        /// Its version ([`Derived::VERSION`](crate::Derived::VERSION)).
        version: u32,
        /// The changeset.
        changeset: ChangesetId,
        /// The value the store holds.
        stored: Vec<u8>,
        /// The value derived.
        derived: Vec<u8>,
    },
}

/// What is missing or damaged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum What {
    /// A changeset.
    Changeset,
    /// A node of a stored tree: the root of a directory, or one of its shards.
    Tree,
    /// A node of a sharded list of file changes.
    FileChanges,
    /// The mapping of a changeset to a derived value.
    Mapping,
    /// A content, or the record of its info.
    Content,
    /// The record of git's id of a directory, by its tree's id.
    GitTreeRecord,
}

/// Why the file changes of a changeset don't apply to the tree of its first parent. Each
/// names the path at fault: the first in the order of the changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A deletion of `path`, where the first parent has no file and no directory.
    DeleteMissing {
        /// The path deleted.
        path: RepoPath,
    },
    /// A deletion of `path`, where the first parent has a directory: a deletion names a
    /// file.
    DeleteDirectory {
        /// The path deleted.
        path: RepoPath,
    },
    /// A file written at `path`, below `file`, which is a file of the first parent that the
    /// changeset does not delete.
    BelowFile {
        /// The path written.
        path: RepoPath,
        /// The file of the first parent above it.
        file: RepoPath,
    },
    /// `path` is changed, not deleted, and so is `descendant`, inside it. A decoded
    /// changeset never holds this pair, but a sharded list read node by node can.
    Nested {
        /// The outer path.
        path: RepoPath,
        /// A changed path inside it.
        descendant: RepoPath,
    },
}

impl DeriveError {
    /// An object or a mapping that is wrong.
    pub(crate) fn damaged(what: What, id: Hash, cause: impl Error + Send + Sync + 'static) -> Self {
        Self::Damaged {
            what,
            id,
            cause: Arc::new(cause),
        }
    }
}

impl fmt::Display for DeriveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => error.fmt(f),
            Self::Missing { what, id } => write!(f, "{what} {id} is missing"),
            Self::MissingNamed { id, needed_by } => write!(
                f,
                "the mapping of changeset {id}, which the value of changeset {needed_by} \
                 names, is missing"
            ),
            Self::Damaged { what, id, cause } => write!(f, "{what} {id} is damaged: {cause}"),
            Self::Refused(refusal) => write!(f, "the changeset is refused: {refusal}"),
            Self::Conflict {
                name,
                version,
                changeset,
                stored,
                derived,
            } => write!(
                f,
                "the mapping of changeset {changeset} to `{name}` version {version} holds {}, \
                 but deriving it gives {}: two derivations disagree",
                Hex(stored),
                Hex(derived)
            ),
        }
    }
}

impl Error for DeriveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Damaged { cause, .. } => Some(&**cause),
            Self::Refused(refusal) => Some(refusal),
            Self::Missing { .. } | Self::MissingNamed { .. } | Self::Conflict { .. } => None,
        }
    }
}

impl fmt::Display for What {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Changeset => "changeset",
            Self::Tree => "tree node",
            Self::FileChanges => "file change list node",
            Self::Mapping => "the mapping of changeset",
            Self::Content => "contents",
            Self::GitTreeRecord => "the record of the git id of tree",
        })
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DeleteMissing { path } => {
                write!(
                    f,
                    "`{path}` is deleted, but the first parent has no file there"
                )
            }
            Self::DeleteDirectory { path } => write!(
                f,
                "`{path}` is deleted, but the first parent has a directory there: a deletion \
                 names a file"
            ),
            Self::BelowFile { path, file } => write!(
                f,
                "`{path}` is written below `{file}`, a file of the first parent that the \
                 changeset does not delete"
            ),
            Self::Nested { path, descendant } => write!(
                f,
                "`{path}` is changed and so is `{descendant}` inside it; only a deleted path \
                 can contain changes"
            ),
        }
    }
}

impl Error for Refusal {}

/// Bytes as lowercase hex.
struct Hex<'a>(&'a [u8]);

impl fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_str("nothing");
        }
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}
