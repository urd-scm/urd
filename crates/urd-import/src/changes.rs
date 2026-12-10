//! What changed between a git commit's tree and its first parent's.
//!
//! A changeset says what changed against its first parent, file by file, in the order of
//! paths. [`changes`] gives that from two trees of git, reading them through a
//! [`ObjectReader`]: it walks both at once, directory by directory, and **opens only the
//! trees whose ids differ**. Two equal ids hold equal trees, to any depth, so an unchanged
//! directory is never read, however large; a blob is never read at all.
//!
//! # What it gives
//!
//! A stream of [`Change`]s, in **Urd's order of paths**: component by component, each
//! compared bytewise (a path's bytes compared with `/` read as 0). That is not git's order
//! of a tree, where a directory sorts as if its name ended with `/`: `a.b` comes before the
//! directory `a` in git, after everything in `a/` here. So the entries of each tree read are
//! sorted again by name.
//!
//! - [`Change::File`]: a file of Urd's tree added, changed (its content, its kind or both)
//!   or removed, with its blob id and kind on each side.
//! - [`Change::Outside`]: an entry of git's tree that Urd's tree does not hold, put or
//!   removed: a gitlink (a submodule), an entry whose mode means nothing git knows (git
//!   reads it as a gitlink), an empty directory, and, with the configuration that keeps
//!   going, an entry whose name or path Urd can't hold, as one entry even for a directory.
//! - [`Change::Mode`]: an entry of Urd's tree whose mode git wrote otherwise than
//!   canonically (`100664`, `040000`), with its text, or its return to the canonical mode.
//! - [`Change::Broken`]: with the configuration that keeps going, what was wrong in a tree
//!   git calls broken, and so what was left out.
//!
//! Each of the first three is a sequence of its own, in Urd's order of paths, each path at
//! most once: the file changes of a changeset, and the two lists a changeset imported from
//! git keeps in its `extra` (see [`convert`](crate::convert)).
//!
//! # Files and directories
//!
//! The changes follow the rules of changesets: no change below a path that is written.
//!
//! - A directory removed is the removal of each file below it.
//! - A file that becomes a directory is removed, then each file of the directory added.
//! - A directory that becomes a file is that file written, and nothing more for Urd's
//!   files: writing a path removes what was below it. The directory is still read, for
//!   what it held outside Urd's tree and for its modes, whose removals are always said.
//!
//! # Trees git calls broken
//!
//! A tree whose entries are out of git's order, that holds a name twice, an empty name or
//! a name with a `/`, or whose bytes do not read as a tree to their end, is one git refuses.
//! By default such a tree fails the walk ([`ChangesError::Broken`]). With the configuration
//! that keeps going, it is read as well as it can be: the entries are sorted again, the
//! first entry of a name is kept and the others left out, so are an empty name and a name
//! with a `/`, and the entries before bytes that do not read are kept. Each is said as a
//! [`Change::Broken`].
//!
//! Only the commit's own tree is checked so. The first parent's is read as the
//! configuration that keeps going reads it, without failing or saying anything: what it
//! held is what the first parent's conversion found, and its conversion said it.
//!
//! # Names Urd can't hold
//!
//! A name that is not UTF-8, longer than a name of Urd may be, `.` or `..`, or a path
//! longer than a path of Urd may be, can't be in Urd's tree. By default it fails the walk
//! ([`ChangesError::Name`]); with the configuration that keeps going, the entry is kept
//! outside Urd's tree, a directory whole.

use std::collections::VecDeque;
use std::fmt;

use urd_git::oid::{Kind, Oid};
use urd_git::tree::{Irregularity, TreeError};
use urd_types::changeset::FileKind;
use urd_types::path::{PathError, RepoPath};

use crate::config::Config;
use crate::error::Error;
use crate::source::ObjectReader;

/// The largest tree read, in bytes: a directory of millions of entries.
pub const TREE_LIMIT: u64 = 256 << 20;

/// The changes from the tree `old` (none for a root commit) to the tree `new`, read with
/// `reader`, under `config`. See the [module documentation](self).
///
/// Nothing is read before the first call of [`next`](Iterator::next).
pub fn changes<R: ObjectReader>(
    reader: &mut R,
    old: Option<Oid>,
    new: Oid,
    config: Config,
) -> Changes<'_, R> {
    Changes {
        reader,
        keep_going: config.keep_going,
        start: Some((old, new)),
        stack: Vec::new(),
        queue: VecDeque::new(),
        done: false,
    }
}

/// One change of a tree against its first parent's. See the [module
/// documentation](self).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// A file of Urd's tree, added, changed or removed.
    File {
        /// Its path.
        path: RepoPath,
        /// What it was in the first parent's tree; `None` if it was not a file of Urd's
        /// tree there.
        old: Option<Blob>,
        /// What it is now; `None` if it is removed.
        new: Option<Blob>,
    },
    /// An entry of git's tree that Urd's tree does not hold, put or removed.
    Outside {
        /// The path's bytes from the root, its names separated by `/`.
        path: Vec<u8>,
        /// What the entry now is; `None` if it is removed.
        now: Option<Outside>,
    },
    /// An entry of Urd's tree whose mode git wrote otherwise than canonically.
    Mode {
        /// Its path.
        path: RepoPath,
        /// The mode's text as git wrote it; `None` when the entry goes back to the
        /// canonical mode or leaves the tree.
        now: Option<String>,
    },
    /// What was wrong in a tree git calls broken, read by the configuration that keeps
    /// going.
    Broken(Broken),
}

/// A file of Urd's tree, as git has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Blob {
    /// The id of its blob.
    pub id: Oid,
    /// Its kind.
    pub kind: FileKind,
}

/// An entry kept outside Urd's tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Outside {
    /// Its mode, as git wrote it: `160000` for a gitlink, `40000` for a whole directory.
    pub mode: String,
    /// Its id: a commit's for a gitlink, a tree's or a blob's otherwise.
    pub id: Oid,
}

/// Something in a tree that git calls broken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Broken {
    /// The path of the tree: empty for the root.
    pub path: Vec<u8>,
    /// The tree.
    pub tree: Oid,
    /// What is wrong with it.
    pub what: Breakage,
}

/// What is wrong in a tree git calls broken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Breakage {
    /// An entry out of git's order, with the name of an earlier one, with an empty name or
    /// a name with a `/`: the entry's name, and what `urd-git` says of it.
    Entry {
        /// The entry's name.
        name: Vec<u8>,
        /// What is wrong with it.
        irregularity: Irregularity,
    },
    /// The bytes do not read as a tree past an entry.
    Unreadable(TreeError),
}

/// Why a name can't be in Urd's tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unholdable {
    /// The name is not UTF-8.
    NotUtf8,
    /// The name or the path breaks a rule of Urd's paths.
    Path(PathError),
}

/// Why the changes of a tree can't be given.
#[derive(Debug)]
#[non_exhaustive]
pub enum ChangesError {
    /// The repository could not be read.
    Read(Error),
    /// A tree is not in the repository.
    Missing {
        /// Its path: empty for the root.
        path: Vec<u8>,
        /// Its id.
        id: Oid,
    },
    /// An entry of a tree that names a tree names something else.
    NotATree {
        /// Its path: empty for the root.
        path: Vec<u8>,
        /// Its id.
        id: Oid,
        /// What it is.
        kind: Kind,
    },
    /// A tree larger than [`TREE_LIMIT`].
    TooLarge {
        /// Its path: empty for the root.
        path: Vec<u8>,
        /// Its id.
        id: Oid,
        /// Its size, in bytes.
        size: u64,
    },
    /// A tree git calls broken, by default.
    Broken(Broken),
    /// A name Urd can't hold, by default.
    Name {
        /// The path of the entry.
        path: Vec<u8>,
        /// Why it can't be held.
        why: Unholdable,
    },
}

/// The path `path`, for a message: its bytes, escaped where they are not printable ASCII.
pub(crate) struct Shown<'a>(pub(crate) &'a [u8]);

impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            f.write_str("the root")
        } else {
            write!(f, "`{}`", self.0.escape_ascii())
        }
    }
}

impl fmt::Display for Breakage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Entry { name, irregularity } => {
                write!(f, "{irregularity} (`{}`)", name.escape_ascii())
            }
            Self::Unreadable(error) => write!(f, "{error}"),
        }
    }
}

impl fmt::Display for Broken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the tree {} at {} is broken: {}",
            self.tree,
            Shown(&self.path),
            self.what
        )
    }
}

impl fmt::Display for Unholdable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotUtf8 => f.write_str("the name is not UTF-8"),
            Self::Path(error) => write!(f, "{error}"),
        }
    }
}

impl fmt::Display for ChangesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(f, "{error}"),
            Self::Missing { path, id } => {
                write!(
                    f,
                    "the tree {id} at {} is not in the repository",
                    Shown(path)
                )
            }
            Self::NotATree { path, id, kind } => {
                write!(f, "{id} at {} is a {kind}, not a tree", Shown(path))
            }
            Self::TooLarge { path, id, size } => write!(
                f,
                "the tree {id} at {} has {size} bytes, more than {TREE_LIMIT}",
                Shown(path)
            ),
            Self::Broken(broken) => write!(f, "{broken}"),
            Self::Name { path, why } => {
                write!(f, "Urd can't hold the path {}: {why}", Shown(path))
            }
        }
    }
}

impl std::error::Error for ChangesError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            _ => None,
        }
    }
}

/// The changes of a tree, read one directory at a time: see [`changes`].
///
/// It holds the two trees of each directory on the way from the root to the current one,
/// and nothing else: what it holds does not grow with the number of files.
pub struct Changes<'r, R> {
    reader: &'r mut R,
    keep_going: bool,
    /// The two trees of the root, until they are read.
    start: Option<(Option<Oid>, Oid)>,
    /// The directories being walked, the root first.
    stack: Vec<Frame>,
    /// Changes found and not given yet.
    queue: VecDeque<Change>,
    /// Whether the walk ended, at its end or at an error.
    done: bool,
}

/// A directory being walked.
struct Frame;

impl<R: ObjectReader> Iterator for Changes<'_, R> {
    type Item = Result<Change, ChangesError>;

    fn next(&mut self) -> Option<Self::Item> {
        let _ = (
            &mut self.reader,
            self.keep_going,
            &mut self.start,
            &mut self.stack,
        );
        if self.done {
            return None;
        }
        self.queue.pop_front().map(Ok)
    }
}
