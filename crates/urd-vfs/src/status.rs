//! What a status answers: the files that differ from the base.

use urd_types::changeset::FileKind;
use urd_types::id::ContentId;
use urd_types::path::RepoPath;

use crate::journal::JournalToken;

/// A file as a status sees it: its kind, content and size. A link's content is its target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileInfo {
    /// What kind of file it is: regular, executable (the owner may execute it) or a link.
    pub kind: FileKind,
    /// Its content.
    pub content: ContentId,
    /// Its size in bytes.
    pub size: u64,
}

/// A path whose file differs from the base's.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Change {
    /// The path.
    pub path: RepoPath,
    /// The base's file there, if any.
    pub before: Option<FileInfo>,
    /// The workspace's file there, if any.
    pub after: Option<FileInfo>,
}

/// The files of the workspace that differ from the base's, in the order of their paths.
///
/// Only files and links count: a directory is only the way to them, and an empty one is
/// nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    /// Each path whose file differs.
    pub changes: Vec<Change>,
    /// The point of the journal the status saw.
    pub token: JournalToken,
}

/// The changes of the files that changed since a token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusSince {
    /// The changes of the paths that the journal names since the token, and of the paths
    /// below them: of every path when not [`complete`](Self::complete).
    pub changes: Vec<Change>,
    /// Whether the journal knew every change since the token: when not, `changes` is the
    /// whole status.
    pub complete: bool,
    /// The point of the journal the answer saw.
    pub token: JournalToken,
}
