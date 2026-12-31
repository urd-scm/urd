//! Failures, their codes and the exit codes: what a command gives when it can't do what it
//! was asked.
//!
//! A failure is data, not text: a [`Code`] a program can match on, a message for a person,
//! maybe a hint, and [`Details`] a program can act on. [`run`](crate::run) prints it once
//! the command is done, for a person on standard error and, with `--json`, as the document
//! `urd.error.v1` on standard output. The table of codes and exit codes is in the crate
//! documentation.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Serialize, Serializer};

use crate::commands::status::ProblemEntry;

/// How the process ends: the outcome as a script reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Exit {
    /// Done.
    Ok = 0,
    /// Failed.
    Error = 1,
    /// A conflict that the user must resolve.
    Conflict = 2,
    /// Refused by a rule of the repository.
    Rejected = 3,
    /// Worth trying again as it is: the repository was in use, or something was overloaded.
    Retry = 4,
}

impl Exit {
    /// The number the process exits with.
    pub const fn code(self) -> u8 {
        self as u8
    }
}

/// What went wrong, in a word that a program can match on.
///
/// Codes are stable: once released, a code keeps its name and its meaning, and its exit
/// code. Each has one exit code (see the table in the crate documentation).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Code {
    /// The command line does not parse.
    Usage,
    /// No repository where one was looked for.
    NotARepository,
    /// A file of configuration is not valid.
    InvalidConfig,
    /// The command records who made a change, and nobody is configured.
    NoIdentity,
    /// A revision does not follow the grammar of revisions.
    InvalidRevision,
    /// A revision names no changeset.
    UnknownRevision,
    /// A revision names several changesets: its digits start the ids of several, or it is a
    /// name of a ref and of a tag, or hex digits that are a name and start an id.
    AmbiguousRevision,
    /// A changeset has nothing at the path asked for.
    NoSuchPath,
    /// The path asked for is a directory, where a file is needed.
    NotAFile,
    /// The system failed to read or write something.
    Io,
    /// The repository's making did not finish.
    IncompleteRepository,
    /// `init` was asked to make a repository where a whole one is already.
    AlreadyARepository,
    /// Another command holds the repository's lock, for longer than a command waits.
    InUse,
    /// The repository was made by a later version: its format is not one this version
    /// reads.
    UnknownFormat,
    /// The repository holds something wrong, or lacks a part that it must have.
    DamagedRepository,
    /// A commit was given a message with nothing in it.
    EmptyMessage,
    /// The working copy holds what can't be tracked, so it can't be recorded.
    Problems,
    /// A commit found no change to record.
    NothingToCommit,
    /// A file changed between the status of a command and its read of the file.
    ChangedDuringRead,
    /// The workspace moved between the status of a commit and its creation.
    WorkspaceMoved,
    /// The repository refused what a command sent it.
    Rejected,
    /// The path given as a repository of git is none.
    NotAGitRepository,
    /// Git could not be run, or could not read the repository of git, or broke off.
    GitFailed,
    /// The source of an import was imported with another configuration.
    OtherConfiguration,
    /// A branch or a tag named on the command line is not there.
    NoSuchReference,
    /// Nothing was imported from the source named.
    UnknownSource,
    /// A commit or a tag of the history can't be imported as it is.
    ImportFailed,
    /// A commit checked again does not give its tree.
    NotVerified,
    /// An export asked to be exact would give back a commit, a ref or a tag with another id.
    NotExact,
    /// A changeset can't be written in the stream of an export.
    ExportFailed,
    /// A stream says what an import can't take.
    StreamRefused,
    /// A file of marks does not read as marks.
    InvalidMarks,
    /// A URL can't name a repository on a server.
    InvalidUrl,
    /// A remote named is not one the repository's configuration gives.
    UnknownRemote,
    /// A remote is added under a name given already.
    RemoteExists,
    /// Standard input holds no token to keep.
    InvalidToken,
    /// A sign-in found no SSH key that signs, or `ssh-keygen` could not sign.
    CannotSign,
    /// The server could not be reached, or the connection broke, or no answer came in time.
    Unreachable,
    /// The server takes no call without a good token, and the call had none.
    Unauthenticated,
    /// The token is good, and does not allow the call.
    Denied,
    /// The server has no such repository, refused the call for a reason of its own, or gave an answer the command can't read.
    ServerFailed,
    /// A repository that has a server already is published.
    AlreadyRemote,
    /// A command that works through a server, in a repository that has none.
    NotRemote,
    /// The check that ends a publish found a ref the server does not hold as here.
    NotPublished,
    /// The working copy holds changes, which a sync would overwrite.
    UncommittedChanges,
    /// The working copy and the ref it follows went separate ways.
    Diverged,
    /// A clone into a directory that holds files.
    NotEmpty,
    /// A workspace named is not there.
    NoSuchWorkspace,
    /// A workspace made where one of that name is.
    WorkspaceExists,
    /// A workspace that was dropped, deleted or past its expiry.
    WorkspaceDropped,
    /// A ref promoted to a changeset that does not descend from its head.
    NotForward,
    /// Another moved the ref while a promotion ran.
    RefMoved,
    /// A version that the log of the workspace does not hold.
    NoSuchVersion,
    /// An undo of a workspace whose log holds nothing before its making.
    NothingToUndo,
    /// A command on the workspace of a working copy that follows a ref.
    NotAWorkspace,
    /// A deletion of the workspace the working copy follows.
    Followed,
    /// A region named is not there.
    NoSuchRegion,
    /// The repository changed under a call each time it was tried.
    ChangedDuringCall,
    /// A commit made for regions that changed on the server since the working copy
    /// followed them.
    RegionsChanged,
    /// A command that does not run yet in a virtual working copy.
    VirtualWorkingCopy,
    /// No daemon of the machine runs to mount a virtual working copy.
    NoDaemon,
    /// A command in a virtual working copy that is not mounted.
    NotMounted,
    /// A redirection of a path that may not be redirected, or a removal of one of a path
    /// that is not.
    RedirectRefused,
    /// A land whose stack changes paths that changed on the ref since its base.
    Conflict,
    /// A revert or a graft whose merge does not settle files.
    MergeConflicts,
    /// A parent past the parents of a changeset.
    NoSuchParent,
    /// A merge reverted or grafted without the parent its changes are taken against.
    MergeNeedsParent,
    /// An amend of a changeset that is not in the workspace's stack.
    NotInStack,
    /// An amend lower in a stack whose rebase of the changesets above does not settle files.
    RebaseConflict,
    /// A commit or an amend of a path that holds a conflict of the head.
    Conflicted,
    /// A resolution that left conflicts in the head.
    ConflictsLeft,
}

impl Code {
    /// Every code, in the order of the table in the crate documentation.
    pub const ALL: [Self; 71] = [
        Self::Usage,
        Self::NotARepository,
        Self::InvalidConfig,
        Self::NoIdentity,
        Self::InvalidRevision,
        Self::UnknownRevision,
        Self::AmbiguousRevision,
        Self::NoSuchPath,
        Self::NotAFile,
        Self::Io,
        Self::IncompleteRepository,
        Self::AlreadyARepository,
        Self::InUse,
        Self::UnknownFormat,
        Self::DamagedRepository,
        Self::EmptyMessage,
        Self::Problems,
        Self::NothingToCommit,
        Self::ChangedDuringRead,
        Self::WorkspaceMoved,
        Self::Rejected,
        Self::NotAGitRepository,
        Self::GitFailed,
        Self::OtherConfiguration,
        Self::NoSuchReference,
        Self::UnknownSource,
        Self::ImportFailed,
        Self::NotVerified,
        Self::NotExact,
        Self::ExportFailed,
        Self::StreamRefused,
        Self::InvalidMarks,
        Self::InvalidUrl,
        Self::UnknownRemote,
        Self::RemoteExists,
        Self::InvalidToken,
        Self::CannotSign,
        Self::Unreachable,
        Self::Unauthenticated,
        Self::Denied,
        Self::ServerFailed,
        Self::AlreadyRemote,
        Self::NotRemote,
        Self::NotPublished,
        Self::UncommittedChanges,
        Self::Diverged,
        Self::NotEmpty,
        Self::NoSuchWorkspace,
        Self::WorkspaceExists,
        Self::WorkspaceDropped,
        Self::NotForward,
        Self::RefMoved,
        Self::NoSuchVersion,
        Self::NothingToUndo,
        Self::NotAWorkspace,
        Self::Followed,
        Self::NoSuchRegion,
        Self::ChangedDuringCall,
        Self::RegionsChanged,
        Self::VirtualWorkingCopy,
        Self::NoDaemon,
        Self::NotMounted,
        Self::RedirectRefused,
        Self::Conflict,
        Self::MergeConflicts,
        Self::NoSuchParent,
        Self::MergeNeedsParent,
        Self::NotInStack,
        Self::RebaseConflict,
        Self::Conflicted,
        Self::ConflictsLeft,
    ];

    /// Its name: lowercase words joined by dashes.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Usage => "usage",
            Self::NotARepository => "not-a-repository",
            Self::InvalidConfig => "invalid-config",
            Self::NoIdentity => "no-identity",
            Self::InvalidRevision => "invalid-revision",
            Self::UnknownRevision => "unknown-revision",
            Self::AmbiguousRevision => "ambiguous-revision",
            Self::NoSuchPath => "no-such-path",
            Self::NotAFile => "not-a-file",
            Self::Io => "io",
            Self::IncompleteRepository => "incomplete-repository",
            Self::AlreadyARepository => "already-a-repository",
            Self::InUse => "in-use",
            Self::UnknownFormat => "unknown-format",
            Self::DamagedRepository => "damaged-repository",
            Self::EmptyMessage => "empty-message",
            Self::Problems => "problems",
            Self::NothingToCommit => "nothing-to-commit",
            Self::ChangedDuringRead => "changed-during-read",
            Self::WorkspaceMoved => "workspace-moved",
            Self::Rejected => "rejected",
            Self::NotAGitRepository => "not-a-git-repository",
            Self::GitFailed => "git-failed",
            Self::OtherConfiguration => "other-configuration",
            Self::NoSuchReference => "no-such-reference",
            Self::UnknownSource => "unknown-source",
            Self::ImportFailed => "import-failed",
            Self::NotVerified => "not-verified",
            Self::NotExact => "not-exact",
            Self::ExportFailed => "export-failed",
            Self::StreamRefused => "stream-refused",
            Self::InvalidMarks => "invalid-marks",
            Self::InvalidUrl => "invalid-url",
            Self::UnknownRemote => "unknown-remote",
            Self::RemoteExists => "remote-exists",
            Self::InvalidToken => "invalid-token",
            Self::CannotSign => "cannot-sign",
            Self::Unreachable => "unreachable",
            Self::Unauthenticated => "unauthenticated",
            Self::Denied => "denied",
            Self::ServerFailed => "server-failed",
            Self::AlreadyRemote => "already-remote",
            Self::NotRemote => "not-remote",
            Self::NotPublished => "not-published",
            Self::UncommittedChanges => "uncommitted-changes",
            Self::Diverged => "diverged",
            Self::NotEmpty => "not-empty",
            Self::NoSuchWorkspace => "no-such-workspace",
            Self::WorkspaceExists => "workspace-exists",
            Self::WorkspaceDropped => "workspace-dropped",
            Self::NotForward => "not-forward",
            Self::RefMoved => "ref-moved",
            Self::NoSuchVersion => "no-such-version",
            Self::NothingToUndo => "nothing-to-undo",
            Self::NotAWorkspace => "not-a-workspace",
            Self::Followed => "followed",
            Self::NoSuchRegion => "no-such-region",
            Self::ChangedDuringCall => "changed-during-call",
            Self::RegionsChanged => "regions-changed",
            Self::VirtualWorkingCopy => "virtual-working-copy",
            Self::NoDaemon => "no-daemon",
            Self::NotMounted => "not-mounted",
            Self::RedirectRefused => "redirect-refused",
            Self::Conflict => "conflict",
            Self::MergeConflicts => "merge-conflicts",
            Self::NoSuchParent => "no-such-parent",
            Self::MergeNeedsParent => "merge-needs-parent",
            Self::NotInStack => "not-in-stack",
            Self::RebaseConflict => "rebase-conflict",
            Self::Conflicted => "conflicted",
            Self::ConflictsLeft => "conflicts-left",
        }
    }

    /// The exit code of a failure with this code.
    pub const fn exit(self) -> Exit {
        match self {
            Self::Usage
            | Self::NotARepository
            | Self::InvalidConfig
            | Self::NoIdentity
            | Self::InvalidRevision
            | Self::UnknownRevision
            | Self::AmbiguousRevision
            | Self::NoSuchPath
            | Self::NotAFile
            | Self::Io
            | Self::IncompleteRepository
            | Self::AlreadyARepository
            | Self::UnknownFormat
            | Self::DamagedRepository
            | Self::EmptyMessage
            | Self::Problems
            | Self::NothingToCommit
            | Self::NotAGitRepository
            | Self::GitFailed
            | Self::NoSuchReference
            | Self::UnknownSource
            | Self::ImportFailed
            | Self::NotVerified
            | Self::NotExact
            | Self::ExportFailed
            | Self::StreamRefused
            | Self::InvalidMarks
            | Self::InvalidUrl
            | Self::UnknownRemote
            | Self::RemoteExists
            | Self::InvalidToken
            | Self::CannotSign
            | Self::Unauthenticated
            | Self::ServerFailed
            | Self::AlreadyRemote
            | Self::NotRemote
            | Self::NotPublished
            | Self::UncommittedChanges
            | Self::VirtualWorkingCopy
            | Self::NoDaemon
            | Self::NotMounted
            | Self::RedirectRefused
            | Self::NotEmpty
            | Self::NoSuchWorkspace
            | Self::WorkspaceExists
            | Self::WorkspaceDropped
            | Self::NoSuchVersion
            | Self::NothingToUndo
            | Self::NotAWorkspace
            | Self::Followed
            | Self::NoSuchRegion
            | Self::NoSuchParent
            | Self::MergeNeedsParent
            | Self::NotInStack => Exit::Error,
            Self::WorkspaceMoved
            | Self::Diverged
            | Self::RefMoved
            | Self::RegionsChanged
            | Self::Conflict
            | Self::MergeConflicts
            | Self::RebaseConflict
            | Self::Conflicted
            | Self::ConflictsLeft => Exit::Conflict,
            Self::Rejected | Self::OtherConfiguration | Self::Denied | Self::NotForward => {
                Exit::Rejected
            }
            Self::InUse | Self::ChangedDuringRead | Self::Unreachable | Self::ChangedDuringCall => {
                Exit::Retry
            }
        }
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Code {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Why a command could not do what it was asked.
///
/// Make one with [`Failure::new`], which takes the code from the [`Details`], so that the
/// two always match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// What went wrong, for a program.
    pub code: Code,
    /// What went wrong, for a person: one line.
    pub message: String,
    /// What to do about it, when there is something to do. It may have several lines.
    pub hint: Option<String>,
    /// What a program can act on: paths, positions, what was found. Boxed, so that a
    /// `Result` that may hold a failure stays small.
    pub details: Box<Details>,
}

/// What a program can act on, by code: the `details` of the document `urd.error.v1`.
///
/// Each variant is written as a JSON object with the keys of its fields, in their order.
/// Paths are written as text; a path that is not valid Unicode is written with U+FFFD in
/// place of what is not.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Details {
    /// Of `usage`.
    Usage {
        /// What is wrong with the line, as a word: `unknown-command`, `unknown-argument`,
        /// `missing-value`, `invalid-value`, `missing-argument`, `missing-command`,
        /// `wrong-number-of-values`, `conflict`, `not-utf8`, `terminal` (a stream would be
        /// written to a terminal) or `other`.
        problem: &'static str,
        /// The argument or command at fault, as the parser names it, if it names one.
        argument: Option<String>,
        /// The value at fault, if there is one.
        value: Option<String>,
        /// What may have been meant, most likely first.
        suggestions: Vec<String>,
    },
    /// Of `not-a-repository`.
    NotARepository {
        /// Where the search started: the working directory, or the directory named.
        #[serde(serialize_with = "path_text")]
        start: PathBuf,
        /// What named it: `working-directory` (searched up from there), `--repository` or
        /// `URD_REPOSITORY` (only there); `unmount` for the folder of `urd unmount`, where no
        /// virtual working copy is; `redirect` for the top of a materialized working copy,
        /// where `urd redirect` serves nothing.
        from: &'static str,
    },
    /// Of `invalid-config`.
    InvalidConfig {
        /// The file.
        #[serde(serialize_with = "path_text")]
        file: PathBuf,
        /// The line of the fault, from 1, if it is at one place.
        line: Option<usize>,
        /// The column of the fault, in characters from 1, if it is at one place.
        column: Option<usize>,
        /// The key whose value is wrong, if it is a value's fault.
        key: Option<String>,
    },
    /// Of `no-identity`.
    NoIdentity {
        /// The keys that are not set, or not set to one line of text.
        missing: Vec<&'static str>,
        /// The user's file of configuration, where an identity belongs; `None` if the
        /// variables name none.
        #[serde(serialize_with = "optional_path_text")]
        file: Option<PathBuf>,
    },
    /// Of `invalid-revision`.
    InvalidRevision {
        /// The text given.
        text: String,
        /// Where it goes wrong: how many characters come before the one at fault (the
        /// length of the text if it ends too early).
        position: usize,
        /// What was expected there, for a person.
        expected: String,
    },
    /// Of `unknown-revision`.
    UnknownRevision {
        /// The revision, as it was written.
        text: String,
        /// Why it names nothing, as a word: `no-history` (`@` in a repository without
        /// history), `no-match` (no changeset's id starts with its digits), `no-name` (no
        /// ref or tag has its name), `no-ref` and `no-tag` (no ref, no tag of the name after
        /// `ref#` or `tag#`), `unknown-source` (nothing was imported from the source before
        /// `#`), `not-mapped` (no commit imported from the source has an id that starts with
        /// its digits) or `past-root` (its `~` goes back past the first changeset of its line
        /// of first parents).
        reason: &'static str,
        /// Of `past-root`: the changeset that the `~` counted back from.
        from: Option<String>,
    },
    /// Of `ambiguous-revision`.
    AmbiguousRevision {
        /// The revision, as it was written.
        text: String,
        /// The first ids that its digits start, in the order of ids: at most ten. Ids of
        /// changesets, or for `source#id` the ids of the source's commits; none for a name
        /// that is no hex digits.
        matches: Vec<String>,
        /// Whether more ids than these start with its digits.
        more: bool,
        /// The revisions that name alone each ref and tag it may name: `ref#NAME`,
        /// `tag#NAME`.
        forms: Vec<String>,
    },
    /// Of `no-such-path`.
    NoSuchPath {
        /// The changeset whose tree was looked in.
        changeset: String,
        /// The path, from the top.
        path: String,
    },
    /// Of `not-a-file`.
    NotAFile {
        /// The changeset whose tree was looked in.
        changeset: String,
        /// The path of the directory, from the top; `None` for the top itself.
        path: Option<String>,
    },
    /// Of `io`.
    Io {
        /// What was read or written, if it is a path.
        #[serde(serialize_with = "optional_path_text")]
        path: Option<PathBuf>,
        /// The system's kind of error, in lowercase words joined by dashes, as
        /// `not-found` or `permission-denied`.
        kind: String,
    },
    /// Of `incomplete-repository`.
    IncompleteRepository {
        /// The repository's directory, `.urd`.
        #[serde(serialize_with = "path_text")]
        dir: PathBuf,
    },
    /// Of `already-a-repository`.
    AlreadyARepository {
        /// The top of its working copy.
        #[serde(serialize_with = "path_text")]
        top: PathBuf,
    },
    /// Of `in-use`.
    InUse {
        /// The lock file that another holds.
        #[serde(serialize_with = "path_text")]
        lock: PathBuf,
    },
    /// Of `unknown-format`.
    UnknownFormat {
        /// The file that holds the mark of the format, if a file does.
        #[serde(serialize_with = "optional_path_text")]
        file: Option<PathBuf>,
        /// What it holds, its first bytes at most, with what is not printable ASCII
        /// escaped as in Rust: `\n`, `\x00`.
        found: String,
    },
    /// Of `damaged-repository`.
    DamagedRepository {
        /// What is wrong or missing, if it is a path; else the repository's store.
        #[serde(serialize_with = "path_text")]
        path: PathBuf,
    },
    /// Of `empty-message`: nothing.
    EmptyMessage {},
    /// Of `problems`.
    Problems {
        /// Each, as a status lists it.
        problems: Vec<ProblemEntry>,
    },
    /// Of `nothing-to-commit`.
    NothingToCommit {
        /// The head of the workspace, which the working copy is the same as; `None` in a
        /// repository without history.
        head: Option<String>,
    },
    /// Of `changed-during-read`.
    ChangedDuringRead {
        /// The file, as a repository path.
        path: String,
    },
    /// Of `workspace-moved`.
    WorkspaceMoved {
        /// The workspace.
        workspace: String,
        /// The version the command read, and expected to find.
        expected: u64,
        /// The workspace as it is now; `None` if there is none.
        now: Option<WorkspaceEntry>,
    },
    /// Of `rejected`.
    Rejected {
        /// The rule broken, as a word: one of the engine's refusals (`missing-content`,
        /// `wrong-size`, `unknown-parent`, `tree`, `bad-provenance` and others), `changeset-rules` when the
        /// changes break a rule of changesets before they are sent, a rule of lands
        /// (`stack-has-merge`, `snapshot`, `already-landed`, `file-too-large`,
        /// `too-many-files`, `stack-too-long`, `unsupported`), a rule a ref sets for its
        /// lands (`squash-required`, `unapproved` with the first changeset that lacks
        /// approvals, `untested`), rules of a ref refused (`approvals`, `too-many-paths`,
        /// `no-testers`, `too-many-users`, `bad-user`, `twice-in-approve-by`,
        /// `too-many-models`, `models-for-person`, `lands-only`, `rules-not-kept`), or a
        /// rule of amends (`stack-has-merge`, `snapshot`, `stack-too-long`, `unsupported`,
        /// with the changeset at fault); `unknown-tree` for a tree named by an id the
        /// repository does not hold.
        reason: &'static str,
        /// The id of the changeset refused, if the refusal is of one.
        changeset: Option<String>,
        /// The repository path at fault, if there is one.
        path: Option<String>,
    },
    /// Of `not-a-git-repository`.
    NotAGitRepository {
        /// The path given.
        #[serde(serialize_with = "path_text")]
        path: PathBuf,
    },
    /// Of `git-failed`.
    GitFailed {
        /// The repository of git, as it was given.
        #[serde(serialize_with = "path_text")]
        path: PathBuf,
        /// What went wrong, as a word: `not-found` (no program `git`), `too-old`,
        /// `refused` (git refuses to read the repository), `unsupported` (a repository
        /// that can't be read whole: shallow, grafted, or of ids other than SHA-1),
        /// `missing` (an object is not there), `corrupt` (an object is not what it must
        /// be, or does not hash to its id), `failed` (a command of git failed or broke
        /// off), `bad-answer` or `io`.
        problem: &'static str,
    },
    /// Of `other-configuration`.
    OtherConfiguration {
        /// The source.
        source: String,
        /// The hash of the configuration it was imported with.
        recorded: String,
    },
    /// Of `no-such-reference`.
    NoSuchReference {
        /// What was looked for: `branch` or `tag` of a repository of git; `ref` or `tag`
        /// of this repository.
        kind: &'static str,
        /// The name, as it was given.
        name: String,
    },
    /// Of `unknown-source`.
    UnknownSource {
        /// The source.
        source: String,
    },
    /// Of `import-failed`.
    ImportFailed {
        /// What went wrong, as a word: `convert` (a commit can't be converted as it is),
        /// `tag` (a tag can't be read), `blob` (a blob can't be stored as its tree names
        /// it), `not-verified` (a commit's changeset does not give its tree) or `stopped`
        /// (a task of the import stopped).
        problem: &'static str,
        /// The commit at fault, if there is one.
        commit: Option<String>,
    },
    /// Of `not-verified`.
    NotVerified {
        /// The source checked.
        source: String,
        /// The commits checked.
        checked: u64,
        /// Of them, those that do not verify.
        mismatched: u64,
        /// The first of them, at most 100, in the order checked.
        mismatches: Vec<MismatchEntry>,
    },
    /// Of `not-exact`.
    NotExact {
        /// The commits imported from git that would come back with another id.
        commits: u64,
        /// The refs whose branches would hold another id.
        refs: u64,
        /// The tags whose references would hold another id.
        tags: u64,
    },
    /// Of `export-failed`.
    ExportFailed {
        /// What went wrong, as a word: `no-git-tree` (the changeset's tree has no id of
        /// git, as a file whose contents SHA-1 refuses), `too-large` (a message or a
        /// signature longer than the stream holds) or `stream` (the stream refused what was
        /// written to it).
        problem: &'static str,
        /// The changeset at fault, if there is one.
        changeset: Option<String>,
    },
    /// Of `stream-refused`.
    StreamRefused {
        /// The line of the stream the command starts at, from 1.
        line: u64,
        /// The command: `commit`, `M`, `feature`…; `None` where the stream does not read
        /// as commands.
        command: Option<&'static str>,
        /// What is wrong, as a word: `unreadable`, `cut-short`, `input`, `feature`,
        /// `option`, `unknown-mark`, `mark-kind`, `not-held`, `unknown-commit`,
        /// `unknown-blob`, `mode`, `path`, `no-source`, `notes`, `too-large`,
        /// `too-many-marks`, `signatures`, `time`, `original-id`, `map-conflict` or
        /// `other`.
        problem: &'static str,
    },
    /// Of `invalid-marks`.
    InvalidMarks {
        /// The file, as given.
        #[serde(serialize_with = "path_text")]
        path: PathBuf,
        /// The line that does not read, from 1.
        line: u64,
    },
    /// Of `invalid-url`.
    InvalidUrl {
        /// The URL, as given.
        url: String,
        /// What is wrong with it, for a person.
        why: String,
    },
    /// Of `unknown-remote`.
    UnknownRemote {
        /// The name, as given; `None` where none was given and the repository has no remote,
        /// or several of which none is its server.
        name: Option<String>,
        /// The remotes the configuration gives, in the order of names.
        known: Vec<String>,
    },
    /// Of `remote-exists`.
    RemoteExists {
        /// The name.
        name: String,
        /// The URL it has.
        url: String,
    },
    /// Of `invalid-token`.
    InvalidToken {
        /// What is wrong, as a word: `empty` (nothing on standard input) or `not-a-token`
        /// (text that does not read as a token).
        problem: &'static str,
    },
    /// Of `cannot-sign`.
    CannotSign {
        /// What is wrong, as a word: `no-key` (no key to sign in with), `no-public-key` (a
        /// key given has no public key beside it), `unsupported-key` (a key of a type that
        /// does not sign in), `no-ssh-keygen` (no `ssh-keygen` to sign with) or
        /// `signing-failed` (`ssh-keygen` failed: a passphrase, a key the agent does not
        /// hold, a security key not touched).
        problem: &'static str,
    },
    /// Of `unreachable`.
    Unreachable {
        /// What failed, as a word: `unreachable` (no connection could be made: the call
        /// did not happen), `broken` (the connection broke during the call) or `timed-out`
        /// (no answer came in time); after the last two, the call may or may not have
        /// happened.
        kind: &'static str,
        /// What the network said, after the server's URL: for a person, not to act on.
        detail: String,
    },
    /// Of `unauthenticated`.
    Unauthenticated {
        /// What the server said, after its URL.
        detail: String,
    },
    /// Of `denied`.
    Denied {
        /// What the server said, after its URL.
        detail: String,
    },
    /// Of `server-failed`.
    ServerFailed {
        /// What failed, as a word: `no-repository` (the server has no repository of the
        /// name of the URL), `rejected` (the server refused the call before a repository
        /// saw it) or `malformed` (an answer the command can't read: a server of another
        /// version, or no server of repositories).
        kind: &'static str,
        /// What the server said, after its URL.
        detail: String,
    },
    /// Of `already-remote`.
    AlreadyRemote {
        /// The remote that is the repository's server.
        remote: String,
        /// Its URL.
        url: String,
    },
    /// Of `not-remote`: nothing.
    NotRemote {},
    /// Of `not-published`.
    NotPublished {
        /// The refs whose head or tree differ on the server, in the order of names.
        refs: Vec<String>,
    },
    /// Of `uncommitted-changes`.
    UncommittedChanges {
        /// How many files differ from the head of the working copy.
        changes: u64,
        /// The paths of the first of them, for a command that names them.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        paths: Vec<String>,
    },
    /// Of `diverged`.
    Diverged {
        /// The ref the working copy follows.
        reference: String,
        /// The changeset the working copy is at.
        base: Option<String>,
        /// The ref's head on the server.
        head: String,
    },
    /// Of `not-empty`.
    NotEmpty {
        /// The directory.
        #[serde(serialize_with = "path_text")]
        dir: PathBuf,
    },
    /// Of `no-such-workspace`.
    NoSuchWorkspace {
        /// The workspace.
        workspace: String,
    },
    /// Of `workspace-exists`.
    WorkspaceExists {
        /// The workspace.
        workspace: String,
        /// Its owner, if it has one.
        owner: Option<String>,
    },
    /// Of `workspace-dropped`.
    WorkspaceDropped {
        /// The workspace.
        workspace: String,
        /// Whether the trash no longer holds its work.
        removed: bool,
    },
    /// Of `not-forward`.
    NotForward {
        /// The ref.
        reference: String,
        /// Its head.
        head: String,
        /// The changeset it was to move to.
        to: String,
    },
    /// Of `ref-moved`.
    RefMoved {
        /// The ref.
        reference: String,
        /// Its head as it is now; `None` if it is gone.
        head: Option<String>,
    },
    /// Of `no-such-version`.
    NoSuchVersion {
        /// The workspace.
        workspace: String,
        /// The version asked for.
        version: u64,
    },
    /// Of `nothing-to-undo`.
    NothingToUndo {
        /// The workspace.
        workspace: String,
    },
    /// Of `not-a-workspace`.
    NotAWorkspace {
        /// The ref the working copy follows.
        reference: String,
    },
    /// Of `followed`.
    Followed {
        /// The workspace.
        workspace: String,
    },
    /// Of `no-such-region`.
    NoSuchRegion {
        /// The region.
        region: String,
    },
    /// Of `changed-during-call`.
    ChangedDuringCall {},
    /// Of `regions-changed`.
    RegionsChanged {},
    /// Of `virtual-working-copy`.
    VirtualWorkingCopy {
        /// The top of the working copy.
        #[serde(serialize_with = "path_text")]
        top: PathBuf,
    },
    /// Of `no-daemon`.
    NoDaemon {
        /// The daemon's folder, if one is named: `None` if the daemon is turned off.
        #[serde(serialize_with = "optional_path_text")]
        dir: Option<PathBuf>,
    },
    /// Of `not-mounted`.
    NotMounted {
        /// The top of the working copy: its folder, which the daemon mounts.
        #[serde(serialize_with = "path_text")]
        top: PathBuf,
        /// The folder of the daemon that keeps it, which mounts it again when it starts.
        #[serde(serialize_with = "path_text")]
        dir: PathBuf,
        /// Why that daemon, which runs, has it not mounted, in its words; `None` if it does
        /// not run.
        error: Option<String>,
    },
    /// Of `redirect-refused`.
    RedirectRefused {
        /// The path, from the top of the working copy.
        path: String,
        /// Why: `tracked` (the working copy's changeset holds it, or files below it),
        /// `untracked` (the working copy holds what its changeset doesn't there), `overlaps`
        /// (inside or above another redirected path), `reserved` (`.urd`, or a path in it),
        /// or `not-redirected` (a removal of a path that is not).
        reason: &'static str,
        /// The other redirected path, for `overlaps`.
        other: Option<String>,
    },
    /// Of `conflict`.
    Conflict {
        /// The workspace whose stack was landed.
        workspace: String,
        /// The ref it was landed onto.
        reference: String,
        /// The paths of the stack that clash with the ref, in the order of paths.
        conflicts: Vec<LandConflictEntry>,
    },
    /// Of `merge-conflicts`.
    MergeConflicts {
        /// The files the merge does not settle, the first 1,000, in the order of paths.
        conflicts: Vec<MergeConflictEntry>,
        /// Whether more follow.
        more: bool,
    },
    /// Of `no-such-parent`.
    NoSuchParent {
        /// The changeset.
        changeset: String,
        /// The parent asked for, counted from 1.
        parent: u32,
        /// How many parents it has.
        parents: u32,
    },
    /// Of `merge-needs-parent`.
    MergeNeedsParent {
        /// The merge.
        changeset: String,
        /// How many parents it has.
        parents: u32,
    },
    /// Of `not-in-stack`.
    NotInStack {
        /// The workspace.
        workspace: String,
        /// The changeset asked for.
        changeset: String,
        /// The ref whose changesets are not amended, if one was named.
        reference: Option<String>,
    },
    /// Of `rebase-conflict`.
    RebaseConflict {
        /// The workspace.
        workspace: String,
        /// The changeset amended.
        amended: String,
        /// The changeset above it whose rebase does not settle, as the repository names it;
        /// `None` where the command found, before asking, that changesets above changed
        /// the files.
        above: Option<String>,
        /// The paths, in the order of paths, as a land names them: `landed` lists the
        /// changesets above that changed each, newest first.
        conflicts: Vec<LandConflictEntry>,
    },
    /// Of `conflicted`.
    Conflicted {
        /// The paths that hold a conflict of the head, the first 10, in the order of paths.
        paths: Vec<String>,
    },
    /// Of `conflicts-left`.
    ConflictsLeft {
        /// The paths resolved, whose changesets were amended, in the order of paths.
        resolved: Vec<String>,
        /// The paths that still hold a conflict of the head, in the order of paths.
        left: Vec<String>,
    },
}

/// A path of a land's stack that clashes with the ref, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LandConflictEntry {
    /// The path.
    pub path: String,
    /// How: `both-changed` (the stack and the ref changed the file, and a merge did not
    /// settle it), `delete-change` (one deleted it, the other changed it), `nested` (a file
    /// on one side, a folder on the other), `case` (a name beside another that differs only
    /// in case: `other`), `reserved` (a name some systems can't hold), `binary` (both
    /// changed a file that is not text), `kind` (both changed its kind, or a link),
    /// `too-large` (both changed a file too large to merge), `time-limit` (left when the
    /// land's time to merge ran out), or `needs-command` (both changed a file that its rule
    /// makes again with a command, which a server never runs).
    pub kind: &'static str,
    /// For `case`, the other path.
    pub other: Option<String>,
    /// The changesets that landed on the ref and touched it, newest first.
    pub landed: Vec<String>,
    /// The steps of the merge the repository tried on the file, in their order: none but
    /// where it merged lines.
    pub tried: Vec<&'static str>,
}

/// A file a merge does not settle, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MergeConflictEntry {
    /// Its path, from the top.
    pub path: String,
    /// Why, as a word: `content` (both sides changed the same lines), `binary` (not text),
    /// `too-large` (too long to merge), `removed` (removed on one side, changed on the
    /// other), `kind` (its kind changed) or `directory` (a file where a directory is, or
    /// below a file).
    pub kind: &'static str,
}

/// A commit that does not verify, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MismatchEntry {
    /// The commit, in git.
    pub commit: String,
    /// The changeset the map names for it.
    pub changeset: String,
    /// The commit's tree.
    pub tree: String,
    /// Git's id of the tree of the changeset; `None` if it has none.
    pub found: Option<String>,
    /// Why the changeset's tree has no git id, when it has none.
    pub why: Option<String>,
}

/// A workspace, as a document writes it: its head and its version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WorkspaceEntry {
    /// The changeset it is at; `None` without history.
    pub head: Option<String>,
    /// The version of the workspace: what a creation expects.
    pub version: u64,
}

pub(crate) fn path_text<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&path.to_string_lossy())
}

#[expect(
    clippy::ref_option,
    reason = "serde gives a reference to the field, which is an `Option`"
)]
pub(crate) fn optional_path_text<S: Serializer>(
    path: &Option<PathBuf>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match path {
        Some(path) => path_text(path, serializer),
        None => serializer.serialize_none(),
    }
}

impl Details {
    /// The code of a failure with these details.
    pub const fn code(&self) -> Code {
        match self {
            Self::Usage { .. } => Code::Usage,
            Self::NotARepository { .. } => Code::NotARepository,
            Self::InvalidConfig { .. } => Code::InvalidConfig,
            Self::NoIdentity { .. } => Code::NoIdentity,
            Self::InvalidRevision { .. } => Code::InvalidRevision,
            Self::UnknownRevision { .. } => Code::UnknownRevision,
            Self::AmbiguousRevision { .. } => Code::AmbiguousRevision,
            Self::NoSuchPath { .. } => Code::NoSuchPath,
            Self::NotAFile { .. } => Code::NotAFile,
            Self::Io { .. } => Code::Io,
            Self::IncompleteRepository { .. } => Code::IncompleteRepository,
            Self::AlreadyARepository { .. } => Code::AlreadyARepository,
            Self::InUse { .. } => Code::InUse,
            Self::UnknownFormat { .. } => Code::UnknownFormat,
            Self::DamagedRepository { .. } => Code::DamagedRepository,
            Self::EmptyMessage {} => Code::EmptyMessage,
            Self::Problems { .. } => Code::Problems,
            Self::NothingToCommit { .. } => Code::NothingToCommit,
            Self::ChangedDuringRead { .. } => Code::ChangedDuringRead,
            Self::WorkspaceMoved { .. } => Code::WorkspaceMoved,
            Self::Rejected { .. } => Code::Rejected,
            Self::NotAGitRepository { .. } => Code::NotAGitRepository,
            Self::GitFailed { .. } => Code::GitFailed,
            Self::OtherConfiguration { .. } => Code::OtherConfiguration,
            Self::NoSuchReference { .. } => Code::NoSuchReference,
            Self::UnknownSource { .. } => Code::UnknownSource,
            Self::ImportFailed { .. } => Code::ImportFailed,
            Self::NotVerified { .. } => Code::NotVerified,
            Self::NotExact { .. } => Code::NotExact,
            Self::ExportFailed { .. } => Code::ExportFailed,
            Self::StreamRefused { .. } => Code::StreamRefused,
            Self::InvalidMarks { .. } => Code::InvalidMarks,
            Self::InvalidUrl { .. } => Code::InvalidUrl,
            Self::UnknownRemote { .. } => Code::UnknownRemote,
            Self::RemoteExists { .. } => Code::RemoteExists,
            Self::InvalidToken { .. } => Code::InvalidToken,
            Self::CannotSign { .. } => Code::CannotSign,
            Self::Unreachable { .. } => Code::Unreachable,
            Self::Unauthenticated { .. } => Code::Unauthenticated,
            Self::Denied { .. } => Code::Denied,
            Self::ServerFailed { .. } => Code::ServerFailed,
            Self::AlreadyRemote { .. } => Code::AlreadyRemote,
            Self::NotRemote {} => Code::NotRemote,
            Self::NotPublished { .. } => Code::NotPublished,
            Self::UncommittedChanges { .. } => Code::UncommittedChanges,
            Self::Diverged { .. } => Code::Diverged,
            Self::NotEmpty { .. } => Code::NotEmpty,
            Self::NoSuchWorkspace { .. } => Code::NoSuchWorkspace,
            Self::WorkspaceExists { .. } => Code::WorkspaceExists,
            Self::WorkspaceDropped { .. } => Code::WorkspaceDropped,
            Self::NotForward { .. } => Code::NotForward,
            Self::RefMoved { .. } => Code::RefMoved,
            Self::NoSuchVersion { .. } => Code::NoSuchVersion,
            Self::NothingToUndo { .. } => Code::NothingToUndo,
            Self::NotAWorkspace { .. } => Code::NotAWorkspace,
            Self::Followed { .. } => Code::Followed,
            Self::NoSuchRegion { .. } => Code::NoSuchRegion,
            Self::ChangedDuringCall {} => Code::ChangedDuringCall,
            Self::RegionsChanged {} => Code::RegionsChanged,
            Self::VirtualWorkingCopy { .. } => Code::VirtualWorkingCopy,
            Self::NoDaemon { .. } => Code::NoDaemon,
            Self::NotMounted { .. } => Code::NotMounted,
            Self::RedirectRefused { .. } => Code::RedirectRefused,
            Self::Conflict { .. } => Code::Conflict,
            Self::MergeConflicts { .. } => Code::MergeConflicts,
            Self::NoSuchParent { .. } => Code::NoSuchParent,
            Self::MergeNeedsParent { .. } => Code::MergeNeedsParent,
            Self::NotInStack { .. } => Code::NotInStack,
            Self::RebaseConflict { .. } => Code::RebaseConflict,
            Self::Conflicted { .. } => Code::Conflicted,
            Self::ConflictsLeft { .. } => Code::ConflictsLeft,
        }
    }
}

impl Failure {
    /// A failure with `details`, whose code it takes.
    pub fn new(message: impl Into<String>, hint: Option<String>, details: Details) -> Self {
        Self {
            code: details.code(),
            message: message.into(),
            hint,
            details: Box::new(details),
        }
    }

    /// A failure of the system at `path`, or at no path; `what` says what was being done, as
    /// in "can't read" followed by the path.
    pub fn io(what: &str, path: Option<&Path>, error: &io::Error) -> Self {
        let message = match path {
            Some(path) => format!("{what} {}: {error}", path.display()),
            None => format!("{what}: {error}"),
        };
        Self::new(
            message,
            None,
            Details::Io {
                path: path.map(Path::to_path_buf),
                kind: kind_name(error.kind()),
            },
        )
    }

    /// An `io` failure at `path`, said by `message`, whose cause is `error`: its kind is
    /// that of the first error of the system among `error` and its sources, `other` if
    /// none is one.
    pub(crate) fn system(
        message: String,
        path: &Path,
        error: &(dyn std::error::Error + 'static),
    ) -> Self {
        let kind = io_kind(error).unwrap_or(io::ErrorKind::Other);
        Self::new(
            message,
            None,
            Details::Io {
                path: Some(path.to_path_buf()),
                kind: kind_name(kind),
            },
        )
    }
}

/// The kind of the first error of the system among `error` and its sources, if one is.
pub(crate) fn io_kind(error: &(dyn std::error::Error + 'static)) -> Option<io::ErrorKind> {
    let mut next = Some(error);
    while let Some(error) = next {
        if let Some(found) = error.downcast_ref::<io::Error>() {
            return Some(found.kind());
        }
        next = error.source();
    }
    None
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

/// The name of an error kind in lowercase words joined by dashes: `NotFound` is `not-found`.
fn kind_name(kind: io::ErrorKind) -> String {
    let mut name = String::new();
    for c in format!("{kind:?}").chars() {
        if c.is_ascii_uppercase() {
            if !name.is_empty() {
                name.push('-');
            }
            name.push(c.to_ascii_lowercase());
        } else {
            name.push(c);
        }
    }
    name
}

/// The document `urd.error.v1`.
#[derive(Serialize)]
pub(crate) struct ErrorDocument<'a> {
    code: Code,
    exit: u8,
    message: &'a str,
    hint: Option<&'a str>,
    details: &'a Details,
}

impl<'a> ErrorDocument<'a> {
    /// The schema of failures.
    pub(crate) const SCHEMA: &'static str = "urd.error.v1";

    pub(crate) fn of(failure: &'a Failure) -> Self {
        Self {
            code: failure.code,
            exit: failure.code.exit().code(),
            message: &failure.message,
            hint: failure.hint.as_deref(),
            details: &failure.details,
        }
    }
}
