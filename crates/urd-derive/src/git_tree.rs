//! Git's tree of a changeset: its id, computed from Urd's tree, the git blob id of each
//! content, and what the changeset keeps outside Urd's tree; kept per directory, so that a
//! changeset reads what differs from its first parent, not the whole tree. See the [crate
//! documentation](crate#gits-tree-of-a-changeset).

use std::fmt;
use std::future::Future;

use urd_git::oid::Oid;
use urd_store::ObjectBackend;
use urd_types::changeset::Changeset;
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::path::RepoPath;

use crate::kept::{Kept, KeptDamage};
use crate::{DeriveError, Derived};

/// What the key of the record of git's id of a directory starts with: the 32 bytes of the
/// directory's [`TreeId`] follow.
pub const GIT_TREE_PREFIX: &[u8] = b"tree/git/1/";

/// The most bytes of what is kept outside Urd's tree that a value holds itself: more is
/// stored apart, as a content, and the value holds its id.
pub const MAX_HELD: usize = 1024;

/// The key of the record of git's id of the directory `tree`: [`GIT_TREE_PREFIX`], then the
/// 32 bytes of its id.
pub fn git_tree_key(tree: TreeId) -> Vec<u8> {
    [GIT_TREE_PREFIX, tree.hash().as_bytes()].concat()
}

/// Git's tree of a changeset, as a derived value: its id, or why it has none, and what the
/// changeset keeps outside Urd's tree. See the [crate
/// documentation](crate#gits-tree-of-a-changeset).
///
/// Its mapping is named `git-tree`, version 1.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GitTree {
    /// Git's id of the changeset's tree, or why it has none.
    pub id: Result<Oid, NoGitTree>,
    /// What the changeset keeps outside Urd's tree.
    pub kept: KeptValue,
}

/// What a changeset keeps outside Urd's tree, as its [`GitTree`] holds it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum KeptValue {
    /// Nothing is kept; or, when the id says that what is kept is damaged, it is not known.
    Nothing,
    /// What is kept, held in the value: at most [`MAX_HELD`] bytes.
    Held(Kept),
    /// What is kept, stored apart as the content of this id, whose bytes are those of
    /// [`Kept::to_bytes`]: more than [`MAX_HELD`] bytes.
    Stored(ContentId),
}

/// Why a changeset's tree has no git id.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum NoGitTree {
    /// The file at `path` has contents that have no git blob id: SHA-1's detection of
    /// collision attacks refuses their bytes, as git does.
    NoBlobId {
        /// The path of the file.
        path: RepoPath,
        /// Its contents.
        content: ContentId,
    },
    /// The tree git would write for the directory at `path` (empty for the root) is
    /// refused by SHA-1's detection of collision attacks.
    Collision {
        /// The bytes of the directory's path; empty for the root.
        path: Vec<u8>,
    },
    /// An entry kept outside Urd's tree, at `outside`, where Urd's tree has an entry at
    /// `path`: at the same path, below it, or a file above it.
    Clash {
        /// The bytes of the path of the entry kept outside.
        outside: Vec<u8>,
        /// The path of the entry of Urd's tree.
        path: RepoPath,
    },
    /// What changeset `changeset` keeps outside Urd's tree is not known: a key of its
    /// `extra` does not decode, or does not apply to what its first parent keeps. Every
    /// descendant on its line of first parents says the same.
    Damaged {
        /// The changeset whose key is damaged.
        changeset: ChangesetId,
        /// Which key, and what is wrong with it.
        damage: KeptDamage,
    },
}

impl Derived for GitTree {
    const NAME: &'static str = "git-tree";
    const VERSION: u32 = 1;

    fn derive<B: ObjectBackend>(
        store: &B,
        id: ChangesetId,
        changeset: &Changeset,
        parents: &[Self],
    ) -> impl Future<Output = Result<Self, DeriveError>> + Send {
        let _ = (store, id, changeset, parents);
        async move {
            Err(DeriveError::Missing {
                what: crate::What::Mapping,
                id: urd_types::Hash::from_bytes([0; 32]),
            })
        }
    }

    fn to_bytes(&self) -> Vec<u8> {
        Vec::new()
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let _ = bytes;
        None
    }
}

impl fmt::Display for NoGitTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoBlobId { path, content } => write!(
                f,
                "the contents {content} of `{path}` have no git blob id: SHA-1's detection of \
                 collision attacks refuses them"
            ),
            Self::Collision { path } if path.is_empty() => {
                f.write_str("the root tree is refused by SHA-1's detection of collision attacks")
            }
            Self::Collision { path } => write!(
                f,
                "the tree of `{}` is refused by SHA-1's detection of collision attacks",
                path.escape_ascii()
            ),
            Self::Clash { outside, path } => write!(
                f,
                "the entry kept outside Urd's tree at `{}` clashes with `{path}` in Urd's tree",
                outside.escape_ascii()
            ),
            Self::Damaged { changeset, damage } => write!(
                f,
                "what changeset {changeset} keeps outside Urd's tree is not known: {damage}"
            ),
        }
    }
}

impl std::error::Error for NoGitTree {}
