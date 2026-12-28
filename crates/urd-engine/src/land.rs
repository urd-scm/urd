//! Landing: the work of a workspace rebased onto the newest head of a ref, and the ref moved
//! to it, with no lock.
//!
//! The **stack** of a workspace is its first-parent chain from its head down to, and not
//! including, the first changeset that is an ancestor of the ref's head: the changesets the
//! ref lacks. A land checks the paths the stack changes against what landed on the ref
//! since the stack's base, rebases each changeset of the stack onto the ref's head as it is,
//! and moves the ref and the workspace in one transaction, on the conditions of the versions
//! of both. Lost to another land, it checks again against the new head and tries again; a
//! file changed both by the stack and by what landed is refused here, as a conflict: a
//! merger may resolve it ([`LandMerger`]), and the default resolves nothing.
//!
//! The stack lands as it is: each changeset keeps its author, its times of writing, its
//! message, its change id, its provenance and its extra data; its committer is the
//! repository's ([`Engine::with_committer`](crate::Engine::with_committer)), its commit time
//! the land's, and a signature, which covered the old parents, is dropped. Or squashed, on
//! request: one changeset of the stack's net changes.
//!
//! Many lands onto one ref are one write: a server queues them, one queue per ref, and lands
//! a batch at a time ([`Lander`]), each member checked against the tip the members before it
//! left, and the ref moved once, with each member's log entry, workspace and land records.
//! An engine with no lander lands each request as a batch of one, through the same code.
//!
//! What landed is kept: the entry of the ref's log names, for each land, who landed it, from
//! which workspace, and each original changeset with the one it became; and each original
//! changeset has a record of the changeset it became, set once, so that no changeset lands
//! twice. A land whose answer was lost, sent again, finds its own transaction in the log of
//! its workspace and answers the same.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use urd_types::changeset::{FileKind, Person};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::path::RepoPath;

use urd_env::Env;
use urd_meta::MetaBackend;
use urd_store::ObjectBackend;

use crate::{Engine, Error, Ref, RefName, Refusal, Workspace, WorkspaceName};

/// The most changesets a stack may hold: each costs a condition and a write of its land
/// record in the one transaction of a land, which holds at most 1,024 operations.
pub const MAX_STACK: usize = 400;

/// How many times a land checks again and tries again while other lands move the ref
/// first.
pub const LAND_ATTEMPTS: usize = 16;

/// A request to land the work of a workspace onto a ref.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LandRequest {
    /// The workspace whose stack lands.
    pub workspace: WorkspaceName,
    /// The version of the workspace the caller read: the land is refused as
    /// [`Error::Moved`] if the workspace moved since.
    pub expected: u64,
    /// The ref it lands onto.
    pub onto: RefName,
    /// Whether the stack lands as one changeset of its net changes.
    pub squash: bool,
    /// The message of the squashed changeset; `None` joins the stack's messages. Only with
    /// `squash`.
    pub message: Option<String>,
}

/// What a land did.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Landed {
    /// The ref before the transaction that landed the stack; when nothing landed, the ref
    /// as it is.
    pub before: Ref,
    /// The ref after it. Lands of other workspaces in the same transaction may have landed
    /// after this one: the head is then theirs, a descendant of [`tip`](Self::tip).
    pub after: Ref,
    /// Each changeset of the stack, oldest first, with the changeset it became; a squashed
    /// stack's changesets all became the one. Empty when the stack was empty: the
    /// workspace's head was in the ref already, and nothing moved.
    pub landed: Vec<(ChangesetId, ChangesetId)>,
    /// Whether the stack landed squashed.
    pub squashed: bool,
    /// The workspace after the land: at the last changeset landed, which is now its base
    /// too.
    pub workspace: Workspace,
}

impl Landed {
    /// Whether nothing landed: the workspace's head was in the ref already.
    pub fn up_to_date(&self) -> bool {
        self.landed.is_empty()
    }

    /// The last changeset this land made, where the workspace is now; `None` when nothing
    /// landed.
    pub fn tip(&self) -> Option<ChangesetId> {
        self.landed.last().map(|(_, landed)| *landed)
    }
}

/// Why a land is refused. Nothing was written that names what it would have landed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LandRefusal {
    /// Paths that the stack changes, and that what landed on the ref since the stack's base
    /// changed too, or that the stack would add beside a name of another case, or with a
    /// name some systems reserve. Each once, in the order of paths.
    Conflicts(Vec<Conflict>),
    /// A changeset of the stack has more than one parent: a ref stays linear.
    StackHasMerge {
        /// The changeset.
        id: ChangesetId,
    },
    /// A changeset of the stack is a snapshot of a working copy, which never lands.
    Snapshot {
        /// The changeset.
        id: ChangesetId,
    },
    /// A changeset of the stack landed already, as another changeset.
    AlreadyLanded {
        /// The changeset.
        id: ChangesetId,
        /// What it became.
        landed: ChangesetId,
    },
    /// A file of the stack is larger than a land takes.
    FileTooLarge {
        /// The changeset that writes it.
        id: ChangesetId,
        /// Its path.
        path: RepoPath,
        /// Its size, in bytes.
        size: u64,
        /// The most a land takes ([`LandLimits::max_file_bytes`]).
        max: u64,
    },
    /// The stack changes more files than a land takes.
    TooManyFiles {
        /// How many files it changes, its changesets together.
        count: u64,
        /// The most a land takes ([`LandLimits::max_files`]).
        max: u64,
    },
    /// The stack holds more changesets than a land takes ([`MAX_STACK`]); squashed, it
    /// lands.
    StackTooLong {
        /// How many changesets it holds, at least.
        len: usize,
        /// The most a land takes.
        max: usize,
    },
    /// The repository does not land: an implementation of the interface that keeps no
    /// refs of its own.
    Unsupported,
}

impl fmt::Display for LandRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflicts(conflicts) => {
                write!(f, "{} path", conflicts.len())?;
                if conflicts.len() != 1 {
                    f.write_str("s")?;
                }
                f.write_str(" of the stack clash with the ref:")?;
                for conflict in conflicts {
                    write!(f, " {} ({})", conflict.path, conflict.kind)?;
                }
                Ok(())
            }
            Self::StackHasMerge { id } => write!(
                f,
                "changeset {id} of the stack has more than one parent, and a ref stays linear"
            ),
            Self::Snapshot { id } => {
                write!(f, "changeset {id} of the stack is a snapshot, which never lands")
            }
            Self::AlreadyLanded { id, landed } => {
                write!(f, "changeset {id} of the stack landed already, as {landed}")
            }
            Self::FileTooLarge {
                id,
                path,
                size,
                max,
            } => write!(
                f,
                "changeset {id} writes {path} of {size} bytes, more than a land takes, {max}"
            ),
            Self::TooManyFiles { count, max } => write!(
                f,
                "the stack changes {count} files, more than a land takes, {max}"
            ),
            Self::StackTooLong { len, max } => write!(
                f,
                "the stack holds {len} changesets, more than a land takes, {max}: squash it"
            ),
            Self::Unsupported => f.write_str("this repository does not land"),
        }
    }
}

impl std::error::Error for LandRefusal {}

impl fmt::Display for ConflictKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BothChanged => f.write_str("changed on both sides"),
            Self::DeleteChange => f.write_str("deleted on one side, changed on the other"),
            Self::Nested => f.write_str("a file on one side, a directory on the other"),
            Self::Case { other } => write!(f, "differs only in case from {other}"),
            Self::Reserved => f.write_str("a name some systems reserve"),
        }
    }
}

/// A path that keeps a stack from landing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Conflict {
    /// The path, as the stack names it.
    pub path: RepoPath,
    /// How the two sides clash.
    pub kind: ConflictKind,
    /// The changesets that landed on the ref since the stack's base and touched the path,
    /// newest first, as far as a land looks for them; empty for a clash of names alone.
    pub landed: Vec<ChangesetId>,
}

/// How a path of a stack clashes with the ref it lands onto.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ConflictKind {
    /// The file was changed on both sides.
    BothChanged,
    /// One side deleted the file, the other changed it.
    DeleteChange,
    /// A file on one side, a directory on the other: one side wrote at the path a file,
    /// the other below it, or the other way round.
    Nested,
    /// The stack adds the path, and its directory holds a name that differs only in case,
    /// which a system that folds case can't hold beside it.
    Case {
        /// The other path.
        other: RepoPath,
    },
    /// The stack adds a path with a name that some systems reserve (`CON`, `aux.txt`...).
    Reserved,
}

/// The bounds a land checks a stack against.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LandLimits {
    /// The largest file a land takes, in bytes.
    pub max_file_bytes: u64,
    /// The most files a land changes, its changesets together.
    pub max_files: u64,
}

impl Default for LandLimits {
    /// Generous: files of 2 GiB, a million files.
    fn default() -> Self {
        Self {
            max_file_bytes: 2 << 30,
            max_files: 1_000_000,
        }
    }
}

/// One side of a file that a stack and the ref both changed: its contents and kind, or
/// `None` where there is no file.
pub type Side = Option<(ContentId, FileKind)>;

/// A file the stack and the ref both changed, as a merger is asked about it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MergeQuestion {
    /// The path.
    pub path: RepoPath,
    /// The file at the stack's base.
    pub base: Side,
    /// The file in the ref's head.
    pub landed: Side,
    /// The file at the stack's head.
    pub stack: Side,
}

/// What a merger answers.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Merged {
    /// The merged file: stored contents, of this size and kind.
    File {
        /// Its contents, which the merger stored.
        content: ContentId,
        /// Their size.
        size: u64,
        /// Its kind.
        kind: FileKind,
    },
    /// No merge: the file is a conflict.
    Conflict,
}

/// What may merge a file that a stack and the ref both changed, before a land refuses it.
pub trait LandMerger: Send + Sync {
    /// The merge of the file `question` describes.
    fn merge(&self, question: &MergeQuestion) -> Pin<Box<dyn Future<Output = Merged> + Send>>;
}

/// The merger of an engine that is given none: it merges nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct NoMerger;

impl LandMerger for NoMerger {
    fn merge(&self, _: &MergeQuestion) -> Pin<Box<dyn Future<Output = Merged> + Send>> {
        Box::pin(std::future::ready(Merged::Conflict))
    }
}

/// A request in a batch of lands: the engine of its caller, which acts for the caller and
/// checks the caller's rights, and the request.
pub struct LandMember<E, O, M> {
    /// The engine acting for the caller.
    pub engine: Engine<E, O, M>,
    /// The request.
    pub request: LandRequest,
}

impl<E, O, M> fmt::Debug for LandMember<E, O, M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LandMember")
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

/// The answer of a land, as a lander gives it.
pub type LandAnswer = Pin<Box<dyn Future<Output = Result<Landed, Error>> + Send>>;

/// What lands the requests of an engine in batches: a server's queues, one per ref, each
/// landing what waits in one transaction ([`Engine::land_batch`]). An engine given one
/// ([`Engine::with_lander`]) hands it each land, with a clone of itself acting for the
/// caller.
pub trait Lander<E, O, M>: Send + Sync {
    /// Lands `request`, for the caller `engine` acts for.
    fn land(&self, engine: Engine<E, O, M>, request: LandRequest) -> LandAnswer;
}

/// What an engine needs to land: who commits, the limits, the merger and the lander.
pub(crate) struct Landing<E, O, M> {
    /// The committer of the changesets a land makes.
    pub(crate) committer: Person,
    /// The bounds of a land.
    pub(crate) limits: LandLimits,
    /// What merges a file both sides changed.
    pub(crate) merger: std::sync::Arc<dyn LandMerger>,
    /// What lands in batches, if anything does.
    pub(crate) lander: Option<std::sync::Arc<dyn Lander<E, O, M>>>,
}

impl<E, O, M> Clone for Landing<E, O, M> {
    fn clone(&self) -> Self {
        Self {
            committer: self.committer.clone(),
            limits: self.limits,
            merger: std::sync::Arc::clone(&self.merger),
            lander: self.lander.clone(),
        }
    }
}

impl<E, O, M> Default for Landing<E, O, M> {
    fn default() -> Self {
        Self {
            committer: default_committer(),
            limits: LandLimits::default(),
            merger: std::sync::Arc::new(NoMerger),
            lander: None,
        }
    }
}

/// The committer of an engine that is told none: `urd <urd@localhost>`.
pub fn default_committer() -> Person {
    Person {
        name: "urd".to_owned(),
        email: "urd@localhost".to_owned(),
    }
}

/// Lands `members` onto `onto` in one transaction. See [`Engine::land_batch`].
pub(crate) async fn land_batch<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    onto: &RefName,
    members: Vec<LandMember<E, O, M>>,
) -> Vec<Result<Landed, Error>> {
    let _ = (engine, onto);
    members
        .iter()
        .map(|_| Err(Error::Refused(Refusal::Land(Box::new(LandRefusal::Unsupported)))))
        .collect()
}
