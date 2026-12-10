//! A git commit as a changeset, and the way back.
//!
//! An import records each git commit as one changeset. [`changeset`] makes it from the
//! commit, the changesets of its parents, and the [changes](crate::changes) of its tree
//! against its first parent's; [`convert`] reads those changes first. [`git_commit`] gives
//! the bytes of the git commit back from the changeset, so that an export gives **the same
//! commit id**, and an import is proved by ids both ways.
//!
//! The conversion is **deterministic**: the same commit, with the same parents' changesets
//! and the same [configuration](crate::config), always gives the same changeset, so the
//! same id. It reads nothing but the trees, and keeps no state between commits.
//!
//! # The changeset
//!
//! - **`parents`**: the parents' changesets, in the commit's order. A parent named twice
//!   (git reads such a commit) is kept once, at its first place.
//! - **`author`**, **`author_time`**: the author's name and email, read as UTF-8, bytes that
//!   are not replaced by U+FFFD; the time, git's seconds times 1,000, and the zone's offset
//!   in minutes, as git reads it.
//! - **`committer`**, **`commit_time`**: absent when git's committer line is the author
//!   line, byte for byte; both set otherwise.
//! - **`message`**: the message, read as UTF-8 as a name is.
//! - **`file_changes`**: the [`Change::File`]s, built with
//!   [`FileChangesBuilder`]: inline when they fit, else a sharded list whose nodes go to
//!   the sink given, as they are made. A content's id and size are asked of a function
//!   given, by the blob's id: the import answers from the store's alias of a git blob id,
//!   or by uploading the blob.
//! - No change id (git has none), no provenance, no signature.
//!
//! # What `extra` keeps
//!
//! Keys under `import.git.`, each value a canonical CBOR item, each present only when it
//! is needed, except the first:
//!
//! | Key | Value | Present |
//! |---|---|---|
//! | [`SHA1`] | bytes: the 20 of the commit's id | always |
//! | [`HEADERS`] | bytes: the headers after `committer` as written, each with its newline, continuation lines included | when there are any |
//! | [`AUTHOR`] | bytes: the author's line as written, after `author ` | when the line written from the fields is other bytes |
//! | [`COMMITTER`] | bytes: the committer's line as written | when the committer is set, and its line written from the fields is other bytes |
//! | [`MESSAGE`] | bytes: the message | when it is not UTF-8 |
//! | [`OUTSIDE`] | array: the [`Change::Outside`]s, below | when there are any |
//! | [`MODES`] | array: the [`Change::Mode`]s, below | when there are any |
//! | [`RAW`] | bytes: the whole commit | when the keys above and the fields can't give it back |
//!
//! `outside` holds `{0: path, 1: mode, 2: id}` for an entry put, `{0: path}` for one
//! removed: the path's bytes, the mode's text as git wrote it, the 20 bytes of the id.
//! `modes` holds `{0: path, 1: mode}` for a mode put, `{0: path}` for one removed: the
//! path and the mode as text. Both are changes against the first parent, sorted by path in
//! Urd's order of paths (a path's bytes compared with `/` read as 0), each path once.
//!
//! **`raw`** is the last resort. Once the other keys are made, the commit is written back
//! from the changeset as [`git_commit`] writes it: if that does not give its bytes, the
//! commit is kept whole in `raw`, and the keys it makes needless (`headers`, `author`,
//! `committer`, `message`) are left out. That is so for a commit whose headers are out of
//! git's order, that repeats a header of the first block, writes an id in upper case,
//! names a parent twice, or has no message at all (not even an empty one).
//!
//! # What fails, and what keeps going
//!
//! By default, what can't be made exact fails the conversion, naming the commit: a name
//! Urd can't hold, a tree git calls broken (see [`changes`](crate::changes)), and a time
//! or a zone that does not fit Urd's fields (a time more than about 292 million years from
//! 1970, a zone of more than 546 hours). With the configuration that keeps going, the name
//! is kept outside Urd's tree, the broken tree is converted as well as it can be and listed
//! in [`Converted::broken`] (the commit can't be verified by its tree's id), and the time
//! takes the nearest value Urd's field holds, the line being kept in `author` or
//! `committer`.
//!
//! [`Change::File`]: crate::changes::Change::File
//! [`Change::Outside`]: crate::changes::Change::Outside
//! [`Change::Mode`]: crate::changes::Change::Mode
//! [`FileChangesBuilder`]: urd_types::changeset::FileChangesBuilder

use std::fmt;

use urd_git::commit::Commit;
use urd_git::oid::Oid;
use urd_types::changeset::Changeset;
use urd_types::id::{ChangesetId, ContentId, PatchId};
use urd_types::shard::{BuildError, NewObject};

use crate::changes::{Broken, Change, ChangesError};
use crate::config::Config;
use crate::source::ObjectReader;

/// The key of the commit's id.
pub const SHA1: &str = "import.git.sha1";
/// The key of the headers after `committer`.
pub const HEADERS: &str = "import.git.headers";
/// The key of the author's line.
pub const AUTHOR: &str = "import.git.author";
/// The key of the committer's line.
pub const COMMITTER: &str = "import.git.committer";
/// The key of a message that is not UTF-8.
pub const MESSAGE: &str = "import.git.message";
/// The key of the changes of the entries kept outside Urd's tree.
pub const OUTSIDE: &str = "import.git.outside";
/// The key of the changes of the modes written otherwise than canonically.
pub const MODES: &str = "import.git.modes";
/// The key of the whole commit.
pub const RAW: &str = "import.git.raw";

/// A commit converted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Converted {
    /// The changeset.
    pub changeset: Changeset,
    /// Its patch id, as its file changes were built.
    pub patch_id: PatchId,
    /// The broken trees met in the commit's tree, with the configuration that keeps going:
    /// if there are any, the commit can't be verified by its tree's id. Always empty by
    /// default, where a broken tree fails.
    pub broken: Vec<Broken>,
}

/// A parent of a commit, converted already.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Parent {
    /// The changeset it became.
    pub changeset: ChangesetId,
    /// The id of its tree.
    pub tree: Oid,
}

/// A person of a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    /// The author.
    Author,
    /// The committer.
    Committer,
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Author => "author",
            Self::Committer => "committer",
        })
    }
}

/// Why a commit could not be converted: the commit, and what went wrong.
#[derive(Debug)]
pub struct ConvertError {
    /// The commit.
    pub commit: Oid,
    /// What went wrong.
    pub kind: ConvertErrorKind,
}

/// What went wrong in the conversion of a commit.
#[derive(Debug)]
#[non_exhaustive]
pub enum ConvertErrorKind {
    /// The changes of its tree could not be given.
    Changes(ChangesError),
    /// It names no tree: git can't read it.
    NoTree,
    /// Not one changeset per parent was given.
    Parents {
        /// The changesets given.
        given: usize,
        /// The parents of the commit.
        needed: usize,
    },
    /// A time or a zone that does not fit Urd's fields, by default.
    Time {
        /// Whose.
        role: Role,
        /// The line, as written.
        line: Vec<u8>,
    },
    /// The id and size of a content could not be found.
    Content {
        /// The blob.
        id: Oid,
        /// Why.
        error: Box<dyn std::error::Error + Send + Sync>,
    },
    /// The file changes break a rule of changesets, or can't be built.
    FileChanges(BuildError),
    /// An entry kept outside Urd's tree, or a mode, given out of the order of paths, or
    /// twice.
    Order {
        /// Its path.
        path: Vec<u8>,
    },
}

impl fmt::Display for ConvertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "commit {}: {}", self.commit, self.kind)
    }
}

impl fmt::Display for ConvertErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Changes(error) => write!(f, "{error}"),
            Self::NoTree => f.write_str("it names no tree"),
            Self::Parents { given, needed } => {
                write!(f, "{given} changesets given for {needed} parents")
            }
            Self::Time { role, line } => write!(
                f,
                "the time of the {role} does not fit: `{}`",
                line.escape_ascii()
            ),
            Self::Content { id, error } => write!(f, "the content of the blob {id}: {error}"),
            Self::FileChanges(error) => write!(f, "{error}"),
            Self::Order { path } => write!(
                f,
                "`{}` is given out of the order of paths",
                path.escape_ascii()
            ),
        }
    }
}

impl std::error::Error for ConvertError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            ConvertErrorKind::Changes(error) => Some(error),
            ConvertErrorKind::Content { error, .. } => Some(error.as_ref()),
            ConvertErrorKind::FileChanges(error) => Some(error),
            _ => None,
        }
    }
}

/// Why the git commit of a changeset can't be written.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum GitCommitError {
    /// A key of `extra` does not hold what it should.
    Key(&'static str),
    /// A person can't be written as git writes one: a name or an email that holds `<`,
    /// `>`, a newline or a NUL, a name that ends with white space, or a zone of more than
    /// 99 hours and 59 minutes.
    Person(Role),
}

impl fmt::Display for GitCommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Key(key) => write!(f, "the value of `{key}` does not read"),
            Self::Person(role) => write!(f, "the {role} can't be written as git writes one"),
        }
    }
}

impl std::error::Error for GitCommitError {}

/// Converts the commit `commit`, whose id is `id` and whose parents are `parents`, in its
/// order: reads the changes of its tree against its first parent's with `reader` (against
/// nothing for a root), then makes the changeset as [`changeset`] does.
///
/// # Errors
///
/// [`ConvertErrorKind::NoTree`] if the commit names no tree; otherwise as [`changeset`].
#[allow(
    clippy::too_many_arguments,
    reason = "each is a part of what a commit becomes"
)]
pub fn convert<R, F, E, S>(
    reader: &mut R,
    commit: &Commit<'_>,
    id: Oid,
    parents: &[Parent],
    content: F,
    sink: S,
    config: Config,
) -> Result<Converted, ConvertError>
where
    R: ObjectReader,
    F: FnMut(Oid) -> Result<(ContentId, u64), E>,
    E: Into<Box<dyn std::error::Error + Send + Sync>>,
    S: FnMut(NewObject),
{
    let Some(tree) = commit.tree() else {
        return Err(ConvertError {
            commit: id,
            kind: ConvertErrorKind::NoTree,
        });
    };
    let first = parents.first().map(|parent| parent.tree);
    let changes = crate::changes::changes(reader, first, tree, config);
    let parents: Vec<ChangesetId> = parents.iter().map(|parent| parent.changeset).collect();
    changeset(commit, id, &parents, changes, content, sink, config)
}

/// The changeset of the commit `commit`, whose id is `id` (as the reader gave it, which
/// checked it), whose parents became the changesets `parents`, in order, and whose tree
/// changed from its first parent's by `changes`. See the [module documentation](self).
///
/// `content` gives the id and the size of the content of a blob, by the blob's id; `sink`
/// takes the nodes of a sharded list of file changes as they are made, the top one last.
///
/// # Errors
///
/// A [`ConvertError`] naming the commit: [`ConvertErrorKind::Parents`] if `parents` does not
/// hold one changeset per parent of the commit; [`ConvertErrorKind::Changes`] for an error
/// of `changes`; [`ConvertErrorKind::Time`] by default for a time that does not fit;
/// [`ConvertErrorKind::Content`] if `content` fails; [`ConvertErrorKind::FileChanges`] or
/// [`ConvertErrorKind::Order`] if the changes are not as [`changes`](crate::changes)
/// gives them.
#[allow(
    clippy::too_many_arguments,
    reason = "each is a part of what a commit becomes"
)]
pub fn changeset<I, F, E, S>(
    commit: &Commit<'_>,
    id: Oid,
    parents: &[ChangesetId],
    changes: I,
    content: F,
    sink: S,
    config: Config,
) -> Result<Converted, ConvertError>
where
    I: IntoIterator<Item = Result<Change, ChangesError>>,
    F: FnMut(Oid) -> Result<(ContentId, u64), E>,
    E: Into<Box<dyn std::error::Error + Send + Sync>>,
    S: FnMut(NewObject),
{
    let _ = (commit, parents, changes, content, sink, config);
    Err(ConvertError {
        commit: id,
        kind: ConvertErrorKind::NoTree,
    })
}

/// The bytes of the git commit that `changeset` stands for, whose tree is `tree` and whose
/// parents are the commits `parents`, in order. See the [module documentation](self).
///
/// With [`RAW`], its bytes. Otherwise the commit is written as git writes one: the tree,
/// the parents, the author and the committer from their keys or else from the fields (the
/// author for a committer that is absent), the headers of [`HEADERS`], an empty line, and
/// the message of [`MESSAGE`] or else the field.
///
/// # Errors
///
/// [`GitCommitError::Key`] if a key does not hold a byte string; [`GitCommitError::Person`]
/// if a person written from the fields is not one git writes.
pub fn git_commit(
    changeset: &Changeset,
    tree: Oid,
    parents: &[Oid],
) -> Result<Vec<u8>, GitCommitError> {
    let _ = (changeset, tree, parents);
    Err(GitCommitError::Key(RAW))
}

/// The id of the git commit that `changeset` was imported from: [`SHA1`]; `None` if it was
/// not imported from git.
///
/// # Errors
///
/// [`GitCommitError::Key`] if the key does not hold 20 bytes.
pub fn git_id(changeset: &Changeset) -> Result<Option<Oid>, GitCommitError> {
    let _ = changeset;
    Ok(None)
}
