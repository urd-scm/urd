//! What a move of the base answers: the files merged, and the conflicts, each with the three
//! sides a conflicted changeset can carry.

use urd_text::{Command, Settled};
use urd_types::id::TreeId;
use urd_types::path::RepoPath;

use crate::journal::JournalToken;
use crate::status::FileInfo;

/// Why a path couldn't be merged when the base moved, and what the workspace kept there.
///
/// `local` is the workspace, `base` the base it moved from, `other` the base it moved to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConflictKind {
    /// Both sides changed the lines of a text file in different ways (or both made it,
    /// with different lines): the file holds the merge, each clash between conflict
    /// markers.
    Markers,
    /// Both sides changed a file, and one side is not text: the workspace keeps its own.
    Binary,
    /// Both sides changed a file, and one side is larger than the bound of the line merge
    /// ([`Options::max_merge_bytes`](crate::Options::max_merge_bytes)): the workspace keeps
    /// its own.
    TooLarge,
    /// Both sides changed what kind of file it is (regular, executable, link) in different
    /// ways: the workspace keeps its own.
    Kind,
    /// Both sides changed a link, or one side a link and the other a file, in different
    /// ways: the workspace keeps its own.
    Link,
    /// The workspace removed the file and the other side changed it: it stays removed.
    RemovedLocally,
    /// The workspace changed the file and the other side removed it: the workspace keeps
    /// its own.
    RemovedInOther,
    /// The workspace has a file where the other side has a directory: the workspace keeps
    /// its file, and the other side's directory is not there.
    LocalFileOtherDir,
    /// The workspace has a directory, with changes of its own, where the other side has a
    /// file: the workspace keeps its directory, and the other side's file is not there.
    LocalDirOtherFile,
    /// Both sides changed the lines of a file that the repository's attributes say is made
    /// again by a command (`regenerate`), and conflicts were left: the file holds the other
    /// side's, for the command, which the client may run, to make again
    /// ([`MoveReport::regenerate`]).
    Regenerate,
}

/// A path a move of the base couldn't merge.
///
/// A side that has no file at the path (removed, never made, or a directory) is `None`.
/// `local` is what the workspace held before the move.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Conflict {
    /// The path.
    pub path: RepoPath,
    /// What clashed, and what the workspace kept.
    pub kind: ConflictKind,
    /// The file of the base the workspace moved from.
    pub base: Option<FileInfo>,
    /// The workspace's file.
    pub local: Option<FileInfo>,
    /// The file of the base the workspace moved to.
    pub other: Option<FileInfo>,
}

/// The names written after the conflict markers of a file the move couldn't merge cleanly.
/// A name must not hold a line break.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MoveLabels {
    /// After the marker before the workspace's lines.
    pub local: String,
    /// After the marker before the lines of the base the workspace moved from.
    pub base: String,
    /// After the marker after the lines of the base the workspace moved to.
    pub other: String,
}

impl Default for MoveLabels {
    /// `workspace`, `base` and `incoming`.
    fn default() -> Self {
        Self {
            local: "workspace".to_owned(),
            base: "base".to_owned(),
            other: "incoming".to_owned(),
        }
    }
}

/// A file whose conflicts the ladder of the merge settled, in part or all: which step
/// settled how many.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Resolved {
    /// The file.
    pub path: RepoPath,
    /// What each step settled, in the order of the steps.
    pub settled: Vec<Settled>,
}

/// A file to make again by a command, once the move is done: see
/// [`ConflictKind::Regenerate`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Regenerate {
    /// The file.
    pub path: RepoPath,
    /// The command, as the repository's attributes declare it.
    pub command: Command,
}

/// A command the repository's attributes declare for a file whose conflicts reached its
/// step, which the caller's commands do not allow: the step was skipped, as if no command
/// were declared (see [`urd_text::Resolution::refused`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Refused {
    /// The file.
    pub path: RepoPath,
    /// The command.
    pub command: Command,
}

/// What a move of the base did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveReport {
    /// The base the workspace moved from.
    pub from: TreeId,
    /// The base it moved to.
    pub to: TreeId,
    /// The files whose changes in the workspace were merged with the other side's
    /// cleanly, in the order of their paths.
    pub merged: Vec<RepoPath>,
    /// The paths that couldn't be merged, in the order of their paths.
    pub conflicts: Vec<Conflict>,
    /// The token of the journal once the move is in it.
    pub token: JournalToken,
    /// The paths whose entries the move changed, in the order of their paths, each once:
    /// a file, a link or an entry of a directory the workspace had in memory by its path,
    /// a directory it didn't go into for everything below it. The journal names the same,
    /// as long as it holds them. A daemon whose kernel keeps attributes it never hears are
    /// stale, as an NFS client, touches each, and every directory above it.
    pub changed: Vec<RepoPath>,
    /// The files whose conflicts the ladder settled, in part or all, in the order of their
    /// paths: a file all settled is among [`MoveReport::merged`] too.
    pub resolved: Vec<Resolved>,
    /// The files to make again by a command, in the order of their paths, each a conflict
    /// of the kind [`ConflictKind::Regenerate`].
    pub regenerate: Vec<Regenerate>,
    /// The commands its merges did not run, as the caller's commands do not allow them, in
    /// the order of their paths.
    pub refused: Vec<Refused>,
    /// How many resolutions the move learned: from files the workspace held, settled, that
    /// the tree moved to holds alike, as after a commit, where an earlier move left
    /// conflicts.
    pub learned: usize,
}
