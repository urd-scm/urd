//! Landing: the work of a workspace rebased onto the newest head of a ref, and the ref moved
//! to it, with no lock.
//!
//! The **stack** of a workspace is its first-parent chain from its head down to, and not
//! including, the first changeset that is an ancestor of the ref's head: the changesets the
//! ref lacks. A land checks the paths the stack changes against what landed on the ref
//! since the stack's base, rebases each changeset of the stack onto the ref's head as it is,
//! and moves the ref and the workspace in one transaction, on the conditions of the versions
//! of both. Lost to another land, it checks again against the new head and tries again; a
//! file changed both by the stack and by what landed is refused here, as a conflict, unless
//! the engine merges ([`LandMerger`]).
//!
//! **Merging.** An engine given a merger ([`Engine::with_merger`]) merges such a file as a
//! working copy that moves merges it, with the steps of the ladder that run no command:
//! the lines that align again, the rules of the attributes file of the ref's head (never
//! the stack's, which could otherwise declare that its side wins), and the syntax-tree
//! merge the merger gives, one for each land. The merge runs outside the round of the
//! ref's lands, so that a slow one holds back no other land: the round sends a member that
//! needs one back to its caller, which merges against the ref's head as it reads it, then
//! lands again with its files merged; the round then checks only what landed since that
//! head. A file of the stack that changed since, as a file many lands change does, the
//! round merges again itself, against its tip, when that is cheap: with the steps that run
//! no command and parse nothing, within a time for each file and one for the round
//! ([`LandLimits::round_merge`]); else it sends the member back to be merged again, at
//! most [`MERGE_ATTEMPTS`] times ([`LandRefusal::Busy`] past them). A member back from its
//! merge lands before the members of its round that are not ([`LandMember::came_back`]),
//! never behind the lands that came while it merged. A file of
//! more than 100,000 lines or [`MAX_MERGE_BYTES`] is not merged, and each land has a time
//! to merge its files ([`LandLimits::merge_time`]): past it, the files left are
//! conflicts. Each file merged lands, and is named in the answer and in the ref's log with
//! the highest step that settled it ([`LandMergedFile`]).
//!
//! **Step 5.** The conflicts those steps leave are looked up among the resolutions the ref
//! keeps, learned from its own landed history alone: a file a land was refused for, which
//! the same workspace then landed settled onto the same ref, teaches what took each
//! conflict's place ([`Engine::learn`], [`KnownLimits`]). Remembering a refusal is one read
//! and one transaction in the refusal's path; the records ride along with a land's own read
//! and transaction, so a land makes no call more for them; and the learning runs after the
//! answer, in a task of its own.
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
//! The changesets a land makes are stored, with their trees and their graph records, before
//! its transaction; their index entries, which make them known, are written in it, with the
//! move of the ref that names them: a land that loses its race leaves them unknown, as
//! harmless as contents no changeset names.
//!
//! What landed is kept: the entry of the ref's log names, for each land, who landed it, from
//! which workspace, and each original changeset with the one it became; and each original
//! changeset has a record of the changeset it became, set once, so that no changeset lands
//! twice; the change of each records the version the land made of it
//! ([`RepoApi::change_versions`](crate::RepoApi::change_versions)), in the same transaction.
//! A land whose answer was lost, sent again, finds its own transaction in the log of its
//! workspace and answers the same; one sent again while the first is still on its way, in
//! its round or merging, waits for the first's answer and answers it.

pub(crate) mod above;
pub(crate) mod context;
mod flights;
pub(crate) mod known;
mod merge;
mod overlay;
mod rules;
pub(crate) mod sync;

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use urd_text::{Step as LadderStep, SyntaxMerge};
use urd_types::changeset::Person;
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use urd_derive::{GraphRecord, RootTree, info_key, mapping_key};
use urd_env::Env;
use urd_meta::{Cond, Entry as MetaEntry, KeyRange, MetaBackend, Outcome, Txn, Write, append_key};
use urd_store::{
    BubbleId, MAX_RECORDS_READ, ObjectBackend, ObjectBackendExt, StoreError, StoreFetch,
};
use urd_types::Hash;
use urd_types::changeset::{Changeset, FileChange, FileChanges, Timestamp, file_changes_async};
use urd_types::id::{ChangeId, FileChangeListId, PatchId, TreeId};
use urd_types::object::{Object, ObjectError, ObjectType};
use urd_types::shard::{
    BuildError, Change, Checked as CheckedNode, CheckedNodes, Fetch, FetchError,
};
use urd_types::tree::{self, Entry, File};

use crate::bubbles::promote;
use crate::create::Batch;
use crate::engine::tree_error;
use crate::join::join_all;
use crate::query::is_ancestor;
use crate::scope::{Scope, Scoped};
use crate::state::{
    Cause, INDEX_VALUE, KNOWN_KEY, LandEntry, Move, REGIONS_KEY, RecordedVersion, RefLand,
    RefLogEntry, RefusedFile, WorkspaceRecord, decode_land_conflicts, decode_landed,
    decode_regions, decode_workspace, encode_landed, encode_ref, encode_workspace, index_key,
    land_conflicts_key, landed_key, log_prefix, ref_key, ref_log_prefix, workspace_key,
};
use crate::{
    AttestationKind, ChangesetRefusal, Damage, Engine, Error, MAX_PAGE, Ref, RefName, Refusal,
    RegionMap, VersionCause, Workspace, WorkspaceName,
};
use overlay::{Kept, Overlay};

pub use context::{
    ConflictContext, ConflictHunk, MAX_CONTEXT_FILES, MAX_CONTEXT_HUNKS, MAX_HUNK_TEXT,
    MAX_WHY_MESSAGE, OtherChange,
};
pub use known::{
    KnownLimits, LEARN_TIME, Learnt, MAX_KNOWN, MAX_KNOWN_BYTES, MAX_KNOWN_RESOLUTION, MAX_LESSONS,
    MAX_REFUSED_FILES,
};

/// The most changesets a stack may hold: each costs a condition and a write of its land
/// record, the index entry of the changeset it became and the record of that version of its
/// change, in the one transaction of a land, which holds at most 1,024 operations.
pub const MAX_STACK: usize = 250;

/// How many times a land checks again and tries again while other lands move the ref
/// first.
pub const LAND_ATTEMPTS: usize = 16;

/// How many times a land merges its files outside the round of the ref's lands: once, and
/// again each time what landed meanwhile changed a file of its stack, until it is refused
/// as [`LandRefusal::Busy`].
pub const MERGE_ATTEMPTS: usize = 3;

/// The largest version of a file a land merges, in bytes: the most the syntax-tree merge
/// takes of a side. A file larger on any side is a conflict
/// ([`ConflictKind::TooLarge`]), as one of more than
/// [`MAX_MERGE_LINES`](crate::MAX_MERGE_LINES) lines is.
pub const MAX_MERGE_BYTES: u64 = 4 << 20;

/// How long a land may take to merge its files unless its engine is told otherwise
/// ([`LandLimits::merge_time`]): ten seconds.
pub const DEFAULT_MERGE_TIME: Duration = Duration::from_secs(10);

/// How long the files a round merges again may take together, unless its engine is told
/// otherwise ([`LandLimits::round_merge`]): twenty milliseconds.
pub const DEFAULT_ROUND_MERGE: Duration = Duration::from_millis(20);

/// How long one file a round merges again may take, unless its engine is told otherwise
/// ([`LandLimits::round_merge_file`]): two milliseconds.
pub const DEFAULT_ROUND_MERGE_FILE: Duration = Duration::from_millis(2);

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
    /// The agent that lands it for the caller, as it names itself: kept with the land in the
    /// ref's log ([`LandEntry::agent`](crate::state::LandEntry::agent)). The changesets
    /// landed keep their own provenance. Boxed: a request is held by every future of a
    /// land, and most have no agent.
    pub agent: Option<Box<urd_types::agent::Agent>>,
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
    /// The files the land merged, both its stack and the ref having changed them, in the
    /// order of paths.
    pub merged: Vec<LandMergedFile>,
}

/// A file a land merged, both its stack and the ref having changed it: what lands, and
/// what the ref's log keeps.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LandMergedFile {
    /// Its path.
    pub path: RepoPath,
    /// The highest step of the ladder that settled it; `None` when the merge by lines
    /// settled it alone, or a side's whole file was taken.
    pub step: Option<LadderStep>,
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
    /// What landed on the ref while the land merged its files changed a file of its stack,
    /// each of the [`MERGE_ATTEMPTS`] times: nothing landed, and sent again, it may.
    Busy,
    /// The ref's lands are squashed ([`RefRules::squash`](crate::RefRules::squash)), and
    /// this one is not.
    SquashRequired,
    /// Changesets of the stack lack approvals that the ref's rules ask for
    /// ([`RefRules::approvals`](crate::RefRules::approvals)).
    Unapproved {
        /// The kind of attestation that counts.
        kind: AttestationKind,
        /// Each changeset that lacks some, in the order of the stack.
        changesets: Vec<Unapproved>,
    },
    /// The ref needs an attestation of the tree it moves to
    /// ([`RefRules::tested`](crate::RefRules::tested)), and none of that kind, by a user its
    /// rule names, holds of the tree this land would move it to. Its changesets stay stored, so the tree is read by
    /// its id ([`list_tree`](crate::RepoApi::list_tree)); once attested
    /// ([`attest_tree`](crate::RepoApi::attest_tree)), the same land sent again makes the
    /// same tree and lands, if the ref has not moved.
    Untested {
        /// The tree.
        tree: TreeId,
        /// The kind of attestation that counts.
        kind: AttestationKind,
    },
    /// A changeset of the stack, or the stack's head, holds conflicts in its tree: a ref
    /// takes none. The changeset named is the head if its tree holds them, else the nearest
    /// ancestor whose tree does.
    Conflicted {
        /// The changeset.
        changeset: ChangesetId,
        /// The paths of the conflicts of its tree, in order.
        paths: Vec<RepoPath>,
    },
}

/// A changeset of a stack that lacks approvals.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Unapproved {
    /// The changeset, as the stack holds it.
    pub id: ChangesetId,
    /// Its patch id: what its approvals are of.
    pub patch: PatchId,
    /// The approvals that count, as the rule counts them.
    pub approvals: u32,
    /// How many it needs.
    pub needed: u32,
    /// The approvals given that did not count, with why: the first
    /// [`MAX_UNCOUNTED`](crate::MAX_UNCOUNTED).
    pub uncounted: Vec<crate::Uncounted>,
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
                write!(
                    f,
                    "changeset {id} of the stack is a snapshot, which never lands"
                )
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
            Self::Busy => write!(
                f,
                "the ref moved under the files the land merged, {MERGE_ATTEMPTS} times: send it \
                 again"
            ),
            Self::SquashRequired => f.write_str("the ref takes only squashed lands"),
            Self::Conflicted { changeset, paths } => {
                write!(
                    f,
                    "the tree of {changeset} of the stack holds conflicts, which no ref takes:"
                )?;
                for path in paths {
                    write!(f, " `{path}`")?;
                }
                Ok(())
            }
            Self::Unapproved { kind, changesets } => {
                f.write_str("the stack lacks approvals ")?;
                write!(f, "({kind}):")?;
                for (n, one) in changesets.iter().enumerate() {
                    let lacks = one.needed.saturating_sub(one.approvals);
                    let separator = if n == 0 { "" } else { "," };
                    write!(f, "{separator} changeset {} needs {lacks} more", one.id)?;
                    for (n, uncounted) in one.uncounted.iter().enumerate() {
                        let before = if n == 0 { " (not counted: " } else { "; " };
                        write!(f, "{before}{uncounted}")?;
                    }
                    if !one.uncounted.is_empty() {
                        f.write_str(")")?;
                    }
                }
                Ok(())
            }
            Self::Untested { tree, kind } => write!(
                f,
                "the ref needs an attestation {kind} of the tree it moves to, by a user its rule \
                 names, and the tree {tree} has none"
            ),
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
            Self::Binary => f.write_str("changed on both sides, and not text"),
            Self::Kind => f.write_str("made of different kinds on the two sides"),
            Self::TooLarge => f.write_str("changed on both sides, and too large to merge"),
            Self::TimeLimit => {
                f.write_str("changed on both sides, and left when the time to merge ran out")
            }
            Self::NeedsCommand => f.write_str(
                "changed on both sides, and made again by a command, which a server never runs",
            ),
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
    /// The steps of the ladder the land tried on the file, in their order: none but where
    /// it merged lines.
    pub tried: Vec<LadderStep>,
    /// What whoever resolves it reads first: the files, the hunks, why the other side
    /// changed. None for a clash of names, and past [`MAX_CONTEXT_FILES`] conflicts.
    pub context: Option<Box<ConflictContext>>,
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
    /// Both sides changed a file that is not text, or that the rules merge whole, and no
    /// rule settles it.
    Binary,
    /// Both sides changed the kind of the file (regular, executable, a link), differently;
    /// or both changed a link.
    Kind,
    /// Both sides changed a file one version of which has more lines or bytes than a land
    /// merges ([`MAX_MERGE_BYTES`]).
    TooLarge,
    /// Both sides changed the file, and the time the land may take to merge ran out before
    /// it was merged ([`LandLimits::merge_time`]).
    TimeLimit,
    /// Both sides changed the file, and its rule is `regenerate`: its command, which a
    /// server never runs, would make it again where a working copy merges it.
    NeedsCommand,
}

/// The bounds a land checks a stack against.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LandLimits {
    /// The largest file a land takes, in bytes.
    pub max_file_bytes: u64,
    /// The most files a land changes, its changesets together.
    pub max_files: u64,
    /// How long a land may take to merge its files, its attempts together: past it, the
    /// files left are conflicts ([`ConflictKind::TimeLimit`]).
    pub merge_time: Duration,
    /// How long the files a round merges again, of its members that what landed since
    /// their merge outside changed, may take together, in the merges' own work, not the
    /// time they wait on the store: once it is spent, the members left go back to merge
    /// outside (see the [module documentation](self)).
    pub round_merge: Duration,
    /// How long one file a round merges again may take, in the same time: a file that
    /// takes longer sends its member back to merge outside.
    pub round_merge_file: Duration,
}

impl Default for LandLimits {
    /// Generous: files of 2 GiB, a million files; [`DEFAULT_MERGE_TIME`] to merge; and
    /// [`DEFAULT_ROUND_MERGE`] and [`DEFAULT_ROUND_MERGE_FILE`] to merge again in a round.
    fn default() -> Self {
        Self {
            max_file_bytes: 2 << 30,
            max_files: 1_000_000,
            merge_time: DEFAULT_MERGE_TIME,
            round_merge: DEFAULT_ROUND_MERGE,
            round_merge_file: DEFAULT_ROUND_MERGE_FILE,
        }
    }
}

/// The syntax-tree merge of the files of one land, as a merger gives it.
pub type SyntaxFuture = Pin<Box<dyn Future<Output = Option<Arc<dyn SyntaxMerge>>> + Send>>;

/// What an engine merges the files of its lands with, beyond what it holds itself: the
/// syntax-tree merge, step 4 of the ladder. An engine given one ([`Engine::with_merger`])
/// merges each file a stack and the ref both changed (see the [module
/// documentation](self)); an engine given none refuses each, as a conflict.
pub trait LandMerger: Send + Sync {
    /// The syntax-tree merge of the files of one land: each time a land merges its files,
    /// it asks for one, uses it for them alone, and drops it once they are merged, so that
    /// what serves one land (a worker of a sandbox) never serves another. `None` where the
    /// step is off: the files merge without it.
    fn syntax(&self) -> SyntaxFuture;
}

/// The merger with no syntax-tree step: the lines that align again, and the rules of the
/// attributes, alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct NoSyntax;

impl LandMerger for NoSyntax {
    fn syntax(&self) -> SyntaxFuture {
        Box::pin(std::future::ready(None))
    }
}

/// A request in a batch of lands: the engine of its caller, which acts for the caller and
/// checks the caller's rights, the request, and the files of its stack merged outside the
/// round, if it merged them.
pub struct LandMember<E, O, M> {
    /// The engine acting for the caller.
    pub engine: Engine<E, O, M>,
    /// The request.
    pub request: LandRequest,
    /// The files its stack and the ref both changed, merged against a head of the ref.
    pub(crate) merged: Option<merge::Premerged>,
}

impl<E, O, M> LandMember<E, O, M> {
    /// The request `request`, of the caller `engine` acts for, with nothing merged yet.
    pub fn new(engine: Engine<E, O, M>, request: LandRequest) -> Self {
        Self {
            engine,
            request,
            merged: None,
        }
    }

    /// Whether it comes back from merging its files outside the round: it lands before the
    /// members of its batch that do not, and a lander should take it before the lands
    /// waiting, which would change its files again.
    pub fn came_back(&self) -> bool {
        self.merged.is_some()
    }
}

impl<E, O, M> fmt::Debug for LandMember<E, O, M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LandMember")
            .field("request", &self.request)
            .field("merged", &self.merged.is_some())
            .finish_non_exhaustive()
    }
}

/// What a batch did with a member: answered it, or sent it back to its caller to merge
/// files its stack and the ref both changed, outside the round, before it lands again.
#[derive(Debug)]
pub struct LandOutcome(Fate);

/// See [`LandOutcome`].
#[derive(Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "an outcome is moved once, from the batch to its member"
)]
enum Fate {
    /// Answered.
    Answered(Result<Landed, Error>),
    /// To be merged first.
    Merge,
}

impl LandOutcome {
    /// The answer `answer`: what a lander gives a member whose batch failed.
    pub fn answered(answer: Result<Landed, Error>) -> Self {
        Self(Fate::Answered(answer))
    }

    /// The member's answer, if its batch answered it; `None` if the member goes back to
    /// its caller, to merge first.
    pub fn answer(self) -> Option<Result<Landed, Error>> {
        match self.0 {
            Fate::Answered(answer) => Some(answer),
            Fate::Merge => None,
        }
    }
}

/// What a lander gives a member, once its batch is done.
pub type LandAnswer = Pin<Box<dyn Future<Output = LandOutcome> + Send>>;

/// What lands the requests of an engine in batches: a server's queues, one per ref, each
/// landing what waits in one transaction ([`Engine::land_batch`]). An engine given one
/// ([`Engine::with_lander`]) hands it each land, with a clone of itself acting for the
/// caller; a member sent back to merge, the engine merges, then hands again.
pub trait Lander<E, O, M>: Send + Sync {
    /// Lands `member` with the members of a batch.
    fn land(&self, member: LandMember<E, O, M>) -> LandAnswer;
}

/// What an engine needs to land: who commits, the limits, the merger and the lander.
pub(crate) struct Landing<E, O, M> {
    /// The committer of the changesets a land makes.
    pub(crate) committer: Person,
    /// The bounds of a land.
    pub(crate) limits: LandLimits,
    /// What merges a file both sides changed, if anything does.
    pub(crate) merger: Option<Arc<dyn LandMerger>>,
    /// What lands in batches, if anything does.
    pub(crate) lander: Option<Arc<dyn Lander<E, O, M>>>,
    /// The graph records its rounds read or wrote, shared by its clones.
    pub(crate) kept: Kept,
    /// What its lands left to learn from, shared by its clones.
    pub(crate) learning: known::Learning,
    /// The lands on their way, shared by its clones.
    pub(crate) flights: flights::Flights,
}

impl<E, O, M> Clone for Landing<E, O, M> {
    fn clone(&self) -> Self {
        Self {
            committer: self.committer.clone(),
            limits: self.limits,
            merger: self.merger.clone(),
            lander: self.lander.clone(),
            kept: self.kept.clone(),
            learning: self.learning.clone(),
            flights: self.flights.clone(),
        }
    }
}

impl<E, O, M> Default for Landing<E, O, M> {
    fn default() -> Self {
        Self {
            committer: default_committer(),
            limits: LandLimits::default(),
            merger: None,
            lander: None,
            kept: Kept::default(),
            learning: known::Learning::default(),
            flights: flights::Flights::default(),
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

// ---------------------------------------------------------------------------------------
// The algorithm.

/// The most operations one transaction of the metadata store holds.
pub(crate) const MAX_OPS: usize = 1024;

/// The operations of a transaction of lands that its members do not add: the conditions on
/// the ref and on the regions, the put of the ref and the entry of its log, and the put of
/// [`KNOWN_KEY`] with the index entries.
const BATCH_OPS: usize = 5;

/// The operations a land of a stack of `len` changesets that makes `made` adds to its
/// transaction: the condition on the workspace, its put and the entry of its log, the
/// condition and the put of each land record, the index entry of each changeset made, and
/// at most one entry of the versions of each changeset's change.
const fn member_ops(len: usize, made: usize) -> usize {
    3 + 3 * len + made
}

/// The most bytes of nodes a round keeps read ([`Nodes`]).
const NODES_BYTES: usize = 64 << 20;

/// The most nodes a round remembers it checked in full.
const NODES_CHECKED: usize = 16_384;

/// The most changesets that landed which a conflict names.
const MAX_NAMED: usize = 16;

/// The most changesets of the ref read to find those that touched a conflicting path: a
/// refused land is answered within this bound, however stale its base.
const MAX_TOUCH_WALK: usize = 1000;

/// The names that Windows reserves for its devices, whatever their case and extension.
const RESERVED: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Lands `request`, for the caller `engine` acts for; a copy of a land of the same caller
/// still on its way waits for its answer, and answers it. See
/// [`RepoApi::land`](crate::RepoApi::land).
pub(crate) async fn land<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    request: LandRequest,
) -> Result<Landed, Error> {
    loop {
        match engine.landing.flights.join(engine.actor(), &request) {
            flights::Joined::First(flight) => {
                let answer = Box::pin(fly(engine, request)).await;
                flight.answer(&answer);
                return answer;
            }
            flights::Joined::Copy(first) => {
                if let Some(answer) = first.await {
                    return answer;
                }
                // The first went away unanswered: the copy lands itself.
            }
        }
    }
}

/// Lands `request` as [`land`] does, through the engine's lander if it has one: sent back
/// to merge, merges the files its stack and the ref both changed against the ref's head,
/// outside the round, and lands again, at most [`MERGE_ATTEMPTS`] times.
async fn fly<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    request: LandRequest,
) -> Result<Landed, Error> {
    let mut merged = None;
    let mut attempts = 0;
    let mut deadline = None;
    let mut merging: Option<Engine<E, O, M>> = None;
    loop {
        let member = LandMember {
            engine: engine.clone(),
            request: request.clone(),
            merged: merged.take(),
        };
        let outcome = if let Some(lander) = &engine.landing.lander {
            lander.land(member).await
        } else {
            let batch: Pin<Box<dyn Future<Output = Vec<LandOutcome>> + Send + '_>> =
                Box::pin(land_batch(engine, &request.onto, vec![member]));
            batch
                .await
                .pop()
                .unwrap_or(LandOutcome::answered(Err(Error::Refused(
                    Refusal::ChangedDuringCall,
                ))))
        };
        if let Some(answer) = outcome.answer() {
            return answer;
        }
        if attempts == MERGE_ATTEMPTS {
            return Err(Error::Refused(Refusal::Land(Box::new(LandRefusal::Busy))));
        }
        attempts += 1;
        // The time to merge runs from the first merge, over the attempts together.
        let limit = engine.landing.limits.merge_time.as_millis();
        let deadline = *deadline.get_or_insert_with(|| {
            engine
                .millis()
                .saturating_add(i64::try_from(limit).unwrap_or(i64::MAX))
        });
        // What it merges lands, or no one names it: it reads the stack in the workspace's
        // bubble, and writes the permanent store, as a round does.
        let merging = match &merging {
            Some(merging) => merging,
            None => merging.insert(engine.in_round(engine.bubble_of(&request.workspace).await?)),
        };
        let outside: Pin<Box<dyn Future<Output = Result<merge::Outside, Error>> + Send + '_>> =
            Box::pin(merge::outside(merging, &request, deadline));
        match outside.await? {
            merge::Outside::Merged(premerged) => merged = Some(premerged),
            merge::Outside::Refused(why, refused) => {
                // Remembered as well as it can be: a store that fails loses what the
                // server would learn, never the answer.
                let _ = known::remember(engine, &request, refused).await;
                return Err(Error::Refused(Refusal::Land(Box::new(why))));
            }
            // The round answers it, as it finds it.
            merge::Outside::Again => {}
        }
    }
}

/// Lands `members` onto `onto`, one transaction per round, those back from merging their
/// files first: the lands that came while they merged would change their files again. See
/// [`Engine::land_batch`].
pub(crate) async fn land_batch<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    onto: &RefName,
    members: Vec<LandMember<E, O, M>>,
) -> Vec<LandOutcome> {
    let (back, new): (Vec<_>, Vec<_>) = members
        .into_iter()
        .enumerate()
        .partition(|(_, member)| member.came_back());
    let (places, members): (Vec<usize>, Vec<_>) = back.into_iter().chain(new).unzip();
    let landed = Box::pin(in_order(engine, onto, members)).await;
    let mut answers: Vec<(usize, LandOutcome)> = places.into_iter().zip(landed).collect();
    answers.sort_by_key(|(place, _)| *place);
    answers.into_iter().map(|(_, answer)| answer).collect()
}

/// Lands `members` onto `onto` in their order, one transaction per round.
async fn in_order<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    onto: &RefName,
    members: Vec<LandMember<E, O, M>>,
) -> Vec<LandOutcome> {
    let mut answers: Vec<Option<LandOutcome>> = members.iter().map(|_| None).collect();
    let mut pending = Vec::new();
    for (index, member) in members.iter().enumerate() {
        if member.request.onto == *onto {
            pending.push(index);
        } else if let Some(answer) = answers.get_mut(index) {
            *answer = Some(LandOutcome::answered(Err(Error::RefMoved { now: None })));
        }
    }
    // Each round answers a member, or lost its race to another writer of the ref.
    let mut lost = 0;
    while !pending.is_empty() {
        if lost == LAND_ATTEMPTS {
            for index in pending.drain(..) {
                if let Some(answer) = answers.get_mut(index) {
                    *answer = Some(LandOutcome::answered(Err(Error::Refused(
                        Refusal::ChangedDuringCall,
                    ))));
                }
            }
            break;
        }
        match Box::pin(round(engine, onto, &members, &pending)).await {
            Ok(done) => {
                for (index, answer) in done.answered {
                    if let Some(slot) = answers.get_mut(index) {
                        *slot = Some(answer);
                    }
                }
                pending = done.later;
                if done.lost {
                    lost += 1;
                }
            }
            Err(error) => {
                for index in pending.drain(..) {
                    if let Some(answer) = answers.get_mut(index) {
                        *answer = Some(LandOutcome::answered(Err(error.clone())));
                    }
                }
            }
        }
    }
    answers
        .into_iter()
        .map(|answer| {
            answer.unwrap_or(LandOutcome::answered(Err(Error::Refused(
                Refusal::ChangedDuringCall,
            ))))
        })
        .collect()
}

/// What a round of a batch did.
#[derive(Default)]
struct Round {
    /// The members answered, or sent back to merge, by their places.
    answered: Vec<(usize, LandOutcome)>,
    /// The members for the next round, in order.
    later: Vec<usize>,
    /// Whether another writer moved the ref, or the regions, first.
    lost: bool,
}

/// A member ready to land, rebased onto the tip.
struct Prepared {
    /// The workspace as read, and its version.
    record: WorkspaceRecord,
    version: u64,
    /// Each changeset of the stack, and what it became.
    pairs: Vec<(ChangesetId, ChangesetId)>,
    /// The change id of each changeset of the stack, in its order.
    changes: Vec<Option<ChangeId>>,
    /// The changesets it made, which its transaction makes known: none when the stack
    /// lands as it is.
    made: Vec<ChangesetId>,
    /// Whether it landed squashed.
    squashed: bool,
    /// The files it merged.
    merged: Vec<LandMergedFile>,
    /// Whether its workspace has records of refused lands, which its transaction removes.
    forgets: bool,
    /// What it leaves to learn from, once it landed.
    lesson: Option<known::Lesson>,
}

impl Prepared {
    /// The last changeset it made.
    fn tip(&self) -> Option<ChangesetId> {
        self.pairs.last().map(|(_, landed)| *landed)
    }

    /// The operations it takes in the transaction.
    fn ops(&self) -> usize {
        member_ops(self.pairs.len(), self.made.len()) + usize::from(self.forgets)
    }
}

/// What became of a member in a round.
enum Step {
    /// Answered: refused, up to date, moved, or landed before.
    Answer(Result<Landed, Error>),
    /// Ready, for the transaction.
    Land(Prepared),
    /// For the next round: the transaction has no room left for it.
    Later,
    /// Back to its caller, to merge the files its stack and the ref both changed.
    Merge,
}

/// The answers of the members `landing` of a round from `head` that committed at
/// `revision`, the ref then at `tip`.
fn committed(
    landing: Vec<(usize, Prepared)>,
    head: Ref,
    tip: ChangesetId,
    revision: u64,
) -> impl Iterator<Item = (usize, LandOutcome)> {
    let after = Ref {
        head: tip,
        rules: head.rules.clone(),
        version: revision,
    };
    landing.into_iter().map(move |(index, prepared)| {
        let workspace = Workspace {
            head: prepared.tip(),
            version: revision,
        };
        (
            index,
            LandOutcome::answered(Ok(Landed {
                before: head.clone(),
                after: after.clone(),
                landed: prepared.pairs,
                squashed: prepared.squashed,
                workspace,
                merged: prepared.merged,
            })),
        )
    })
}

/// One round: reads the ref, the regions and the members' workspaces together, finds each
/// member's stack, reads what the stacks need together, prepares each member against the
/// tip the ones before it left, writes what they made together, and moves the ref in one
/// transaction.
///
/// The members read and write through the round's own store ([`Overlay`]): what one reads,
/// the next finds in memory, the graph records of the questions of ancestry first among
/// them, so that the walk from the head is paid once a round, and only for the records the
/// rounds before it did not read or make ([`Kept`]); and what they make, objects and
/// derived values, is written together once all are prepared, before the transaction.
async fn round<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    onto: &RefName,
    members: &[LandMember<E, O, M>],
    pending: &[usize],
) -> Result<Round, Error> {
    let Some(read) = read_round(engine, onto, members, pending).await? else {
        return Ok(ref_gone(pending));
    };
    let mut done = Round::default();
    let ReadRound {
        head,
        regions,
        regions_version,
        workspaces,
    } = read;
    let (bubbles, round, overlay) = Box::pin(in_bubbles(engine, &workspaces)).await;
    let lands = engine.over(overlay.clone(), round.clone());
    let found = found_all(&lands, members, pending, &head, &regions, workspaces).await?;
    let millis = engine.millis();
    let mut tip = head.head;
    let mut ops = BATCH_OPS;
    let mut landing: Vec<(usize, Prepared)> = Vec::new();
    let mut taken = BTreeSet::new();
    let mut nodes = Nodes::new(&lands.objects);
    let mut round_merge = merge::RoundMerge::default();
    let fresh = |id: ChangesetId| overlay.made(id);
    for (place, (&index, found)) in pending.iter().zip(found).enumerate() {
        let Some(member) = members.get(index) else {
            continue;
        };
        // A second land of one workspace waits for the first: it finds the workspace moved.
        if taken.contains(&member.request.workspace) {
            done.later.push(index);
            continue;
        }
        // What it lands, in its workspace's bubble.
        let caller = member
            .engine
            .over(overlay.expecting(found.bubble()), round.clone());
        let lands = expecting(&lands, found.bubble());
        let context = Context {
            engine: &lands,
            caller: &caller,
            request: &member.request,
            fresh: Some(&fresh),
            head: &head,
            tip,
            regions: &regions,
            regions_version,
            millis,
            room: MAX_OPS.saturating_sub(ops),
        };
        let merged = member.merged.as_ref();
        let step = prepare(context, &mut nodes, found, merged, &mut round_merge);
        match Box::pin(step).await {
            Ok(Step::Answer(answer)) => done.answered.push((index, LandOutcome::answered(answer))),
            Ok(Step::Merge) => done.answered.push((index, LandOutcome(Fate::Merge))),
            Ok(Step::Land(prepared)) => {
                ops += prepared.ops();
                if let Some(next) = prepared.tip() {
                    tip = next;
                }
                taken.insert(member.request.workspace.clone());
                landing.push((index, prepared));
            }
            Ok(Step::Later) => done.later.push(index),
            // The regions changed while a changeset was made known: all again.
            Err(Error::Refused(Refusal::ChangedDuringCall)) => {
                overlay.flush().await.map_err(Error::objects)?;
                done.lost = true;
                done.later.extend(landing.iter().map(|(index, _)| *index));
                done.later.extend(pending.iter().skip(place));
                done.later.sort_unstable();
                return Ok(done);
            }
            Err(error) => done
                .answered
                .push((index, LandOutcome::answered(Err(error)))),
        }
    }
    let stored = stored(engine, &regions, landing, &mut done, (&overlay, bubbles));
    let mut landing = Box::pin(stored).await?;
    if landing.is_empty() {
        return Ok(done);
    }
    let tip = landing
        .iter()
        .rev()
        .find_map(|(_, prepared)| prepared.tip())
        .unwrap_or(head.head);
    let (txn, told) = transaction(onto, &head, regions_version, members, &landing, millis);
    match engine.meta.txn(txn).await.map_err(Error::meta)? {
        Outcome::Committed { revision } => {
            engine.tell_moves(revision, &told);
            engine.landing.learning.queue(&mut landing);
            done.answered
                .extend(committed(landing, head, tip, revision));
        }
        Outcome::Conflict { failed } => {
            // The ref or the regions moved: a lost race. A member's workspace or land
            // record moved: the next round reads it, and answers that member.
            done.lost = failed.iter().any(|&condition| condition < 2);
            done.later.extend(landing.iter().map(|(index, _)| *index));
            done.later.sort_unstable();
        }
    }
    Ok(done)
}

/// The round of the members `pending` onto a ref that is not there: each is answered so.
fn ref_gone(pending: &[usize]) -> Round {
    let answer = || LandOutcome::answered(Err(Error::RefMoved { now: None }));
    Round {
        answered: pending.iter().map(|&index| (index, answer())).collect(),
        ..Round::default()
    }
}

/// The bubbles of the workspaces `workspaces` as a round read them: those its scope reads.
fn bubbles_of(workspaces: &[Result<Option<(WorkspaceRecord, u64)>, Error>]) -> Vec<BubbleId> {
    workspaces
        .iter()
        .filter_map(|read| match read {
            Ok(Some((record, _))) => record.bubble,
            _ => None,
        })
        .collect()
}

/// Stores what the members of `landing` land, before the round's transaction, in two
/// steps for the whole round, the second started once the first is done, so that the lands
/// of a round share their waits for the store however many land:
///
/// 1. the objects: what lands out of the members' bubbles ([`promoted`]: the nodes of its
///    trees and of its file changes, its contents and its changesets), and those the round
///    made, held in `overlay` (also those of a member refused, whose changesets stay
///    stored: a tree to attest is read by its id);
/// 2. the records, in one call that makes them durable in their order: the promoted
///    contents' infos and changesets' records, those the round set, then the promoted
///    contents' aliases.
///
/// Between the two, what the round made is checked whole in the permanent store, as the
/// round did not write what it found in one of `bubbles`, those it read: from what
/// `overlay` holds in memory, and taking as there, without a look, what the round and the
/// promotion wrote and what the promotion found there; what it lacks is written then, its
/// objects first, its records with the others. So no record is written before what it
/// names, nor the records of a changeset, promoted or made, before the changeset and all
/// its tree; only the transaction names a changeset the round made. Gives the members still
/// landing.
async fn stored<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    landing: Vec<(usize, Prepared)>,
    done: &mut Round,
    (overlay, bubbles): (&Overlay<Scoped<O>>, Vec<BubbleId>),
) -> Result<Vec<(usize, Prepared)>, Error> {
    let walked = promoted(engine, (regions, overlay), landing, done);
    let (landing, mut promotion) = Box::pin(walked).await?;
    let waiting = overlay.take();
    // Once written, with what the round wrote, in the permanent store without a look.
    let promoted: BTreeSet<Hash> = promotion.public().collect();
    let objects: [Writing<'_>; 2] = [
        Box::pin(promotion.objects(engine)),
        Box::pin(async move {
            let written = overlay.write_objects(waiting.objects).await;
            written.map_err(Error::objects)
        }),
    ];
    first_failure(join_all(objects).await)?;
    let records = waiting.records;
    let mut checked = promote::Writes::default();
    if !landing.is_empty() {
        let made: Vec<ChangesetId> = landing
            .iter()
            .flat_map(|(_, prepared)| prepared.made.iter().copied())
            .collect();
        let held = |id| overlay.held_object(id);
        let mut written = overlay.written();
        written.extend(promoted);
        let read = (bubbles, written, &held as promote::Held<'_>);
        let made = (&made[..], &records[..]);
        checked = Box::pin(promote::made(engine, regions, read, made)).await?;
        checked.objects(engine).await?;
    }
    // The round's records go to the permanent store as its scope sets them: as they are.
    let parts = &mut [&mut promotion, &mut checked];
    Box::pin(promote::records(engine, parts, records.clone())).await?;
    overlay.wrote_records(&records);
    Ok(landing)
}

/// A step of the writes of a round, boxed, so that writes of two kinds join.
type Writing<'a> = Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>>;

/// The first failure of `answers`, if any.
fn first_failure(answers: Vec<Result<(), Error>>) -> Result<(), Error> {
    answers.into_iter().collect()
}

/// Walks what each member of `landing` lands out of its workspace's bubble, in order, into
/// the writes of the round's promotion (see [`promote`]), reading first what `overlay`
/// holds of what the round read. A member whose promotion is refused is answered so, and
/// the members after it, prepared on its tip, go to the next round. Gives the members
/// still landing, and the writes.
async fn promoted<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    (regions, overlay): (&RegionMap, &Overlay<Scoped<O>>),
    landing: Vec<(usize, Prepared)>,
    done: &mut Round,
) -> Result<(Vec<(usize, Prepared)>, promote::Writes), Error> {
    let held = |id| overlay.held_object(id);
    let mut walk = promote::Walk::new(engine, regions, Some(&held));
    let mut kept = Vec::with_capacity(landing.len());
    let mut rest = landing.into_iter();
    while let Some((index, prepared)) = rest.next() {
        let Some(bubble) = prepared.record.bubble else {
            kept.push((index, prepared));
            continue;
        };
        let member = promote::Member {
            bubble,
            pairs: prepared.pairs.clone(),
            made: prepared.made.clone(),
        };
        match Box::pin(walk.member(&member)).await {
            Ok(()) => kept.push((index, prepared)),
            Err(error @ Error::Refused(_)) => {
                done.answered
                    .push((index, LandOutcome::answered(Err(error))));
                done.later.extend(rest.map(|(index, _)| index));
                done.later.sort_unstable();
                break;
            }
            Err(error) => return Err(error),
        }
    }
    Ok((kept, walk.into_writes()))
}

/// What a round reads first, in one read: the ref, the regions with their version, and the
/// workspace of each member, as its key holds it with its version.
struct ReadRound {
    head: Ref,
    regions: RegionMap,
    regions_version: Option<u64>,
    workspaces: Vec<Result<Option<(WorkspaceRecord, u64)>, Error>>,
}

/// Reads the ref `onto`, the regions and the workspaces of the members `pending`, in one
/// read: `None` if the ref is not there.
async fn read_round<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    onto: &RefName,
    members: &[LandMember<E, O, M>],
    pending: &[usize],
) -> Result<Option<ReadRound>, Error> {
    let workspace_keys: Vec<Vec<u8>> = pending
        .iter()
        .filter_map(|&index| members.get(index))
        .map(|member| workspace_key(&member.request.workspace))
        .collect();
    let ref_key = ref_key(onto);
    let mut keys = vec![ref_key.clone(), REGIONS_KEY.to_vec()];
    keys.extend(workspace_keys.iter().cloned());
    let mut read = engine
        .meta
        .get_many(keys)
        .await
        .map_err(Error::meta)?
        .value
        .into_iter();
    let Some(head) = read.next().flatten() else {
        return Ok(None);
    };
    let head = crate::refs::decode(&ref_key, &head)?;
    let (regions, regions_version) = match read.next().flatten() {
        None => (RegionMap::new(), None),
        Some(entry) => (
            decode_regions(REGIONS_KEY, &entry.value)?,
            Some(entry.version),
        ),
    };
    let workspaces = workspace_keys
        .iter()
        .zip(read)
        .map(|(key, entry)| {
            entry
                .map(|entry| Ok((decode_workspace(key, &entry.value)?, entry.version)))
                .transpose()
        })
        .collect();
    Ok(Some(ReadRound {
        head,
        regions,
        regions_version,
        workspaces,
    }))
}

/// What a round finds of a member before any member lands: its answer already, or its
/// stack, with the land records of the stack's changesets as read.
enum Ahead {
    /// Answered: its workspace moved or is up to date, its stack refused, or a read failed.
    Answer(Box<Result<Landed, Error>>),
    /// Its stack.
    Stack(Box<Stack>),
}

impl Ahead {
    fn answer(answer: Result<Landed, Error>) -> Self {
        Self::Answer(Box::new(answer))
    }

    /// The bubble of its workspace, if it has a stack, and its workspace a bubble.
    fn bubble(&self) -> Option<BubbleId> {
        match self {
            Self::Stack(stack) => stack.record.bubble,
            Self::Answer(_) => None,
        }
    }
}

/// The stack of a member's workspace, as its round found it.
struct Stack {
    /// The workspace as read, and its version.
    record: WorkspaceRecord,
    version: u64,
    /// Its head: the stack's top.
    top: ChangesetId,
    /// The stack, oldest first, and its base.
    stacked: Vec<Stacked>,
    base: Option<ChangesetId>,
    /// The land record of each changeset of the stack, in its order; none read for a stack
    /// too long for a round, which waits.
    landed: Vec<Option<MetaEntry>>,
    /// The files of the workspace's refused lands, read with the land records, if it has
    /// a record of them (empty if it does not read).
    refused: Option<Vec<RefusedFile>>,
}

/// Finds the stack of each member `pending` from its workspace as read, over the round's
/// engine `lands`; then reads together what the stacks need: the trees of their tops and
/// of their bases, the infos of the public contents they name (`regions` say which are),
/// the land records of their changesets, and their own trees down the paths they change.
async fn found_all<E: Env, O: ObjectBackend, M: MetaBackend>(
    lands: &Engine<E, Overlay<Scoped<O>>, M>,
    members: &[LandMember<E, O, M>],
    pending: &[usize],
    head: &Ref,
    regions: &RegionMap,
    workspaces: Vec<Result<Option<(WorkspaceRecord, u64)>, Error>>,
) -> Result<Vec<Ahead>, Error> {
    let tops: Vec<(ChangesetId, Option<BubbleId>)> = workspaces
        .iter()
        .filter_map(|read| read.as_ref().ok().and_then(Option::as_ref))
        .filter_map(|(record, _)| Some((record.head?, record.bubble)))
        .collect();
    read_tops(lands, head, &tops).await?;
    let mut found = Vec::with_capacity(pending.len());
    for (&index, read) in pending.iter().zip(workspaces) {
        let Some(member) = members.get(index) else {
            found.push(Ahead::answer(Err(Error::Refused(
                Refusal::ChangedDuringCall,
            ))));
            continue;
        };
        // Its stack, in its workspace's bubble.
        let bubble = read.as_ref().ok().and_then(Option::as_ref);
        let lands = expecting(lands, bubble.and_then(|(record, _)| record.bubble));
        found.push(match stack(&lands, &member.request, head, read).await {
            Ok(found) => found,
            Err(error) => Ahead::answer(Err(error)),
        });
    }
    // A stack too long for any round's transaction waits, unread: so the reads are bounded.
    let fits = |stack: &Stack| {
        let len = stack.stacked.len();
        member_ops(len, len) <= MAX_OPS - BATCH_OPS
    };
    // The bases' trees and the contents' infos in one read, every land record in another.
    let bases: Vec<(ChangesetId, Option<BubbleId>)> = found
        .iter()
        .filter_map(|found| match found {
            Ahead::Stack(stack) => Some((stack.base?, None)),
            Ahead::Answer(_) => None,
        })
        .collect();
    let stacks = found.iter().filter_map(|found| match found {
        Ahead::Stack(stack) if fits(stack) => Some(&**stack),
        Ahead::Stack(_) | Ahead::Answer(_) => None,
    });
    read_ahead(lands, &bases, false, infos_of(stacks, regions)).await?;
    // With them, the records of each workspace's refused lands: no read more.
    let keys: Vec<Vec<u8>> = found
        .iter()
        .zip(pending)
        .filter_map(|(found, &index)| match (found, members.get(index)) {
            (Ahead::Stack(stack), Some(member)) if fits(stack) => Some(
                stack
                    .stacked
                    .iter()
                    .map(|one| landed_key(one.id))
                    .chain([land_conflicts_key(&member.request.workspace)]),
            ),
            _ => None,
        })
        .flatten()
        .collect();
    let mut landed = lands
        .meta
        .get_many(keys)
        .await
        .map_err(Error::meta)?
        .value
        .into_iter();
    for (found, &index) in found.iter_mut().zip(pending) {
        if let (Ahead::Stack(stack), Some(member)) = (found, members.get(index))
            && fits(stack)
        {
            stack.landed = landed.by_ref().take(stack.stacked.len()).collect();
            let key = land_conflicts_key(&member.request.workspace);
            stack.refused = landed
                .next()
                .flatten()
                .map(|entry| decode_land_conflicts(&key, &entry.value).unwrap_or_default());
        }
    }
    // The stacks' own trees, down the paths they change, read at once for all of them: the
    // checks walk them one member after another, from memory then. A store that fails
    // fails the round, as any of its reads would; a tree damaged is walked again by its
    // member's check, which answers that member alone.
    let walks = found.iter().filter_map(|found| match found {
        Ahead::Stack(stack) if fits(stack) => Some(walk_stack(lands, stack)),
        Ahead::Stack(_) | Ahead::Answer(_) => None,
    });
    for walked in join_all(walks).await {
        if let Err(error @ Error::Failed(_)) = walked {
            return Err(error);
        }
    }
    Ok(found)
}

/// Walks the tree of the top of `stack` down each path the stack changes or copies from,
/// through the round's store, which keeps what it reads.
async fn walk_stack<E: Env, O: ObjectBackend, M: MetaBackend>(
    lands: &Engine<E, Overlay<Scoped<O>>, M>,
    stack: &Stack,
) -> Result<(), Error> {
    let Ok((last, sources)) = bounded(&stack.stacked, lands.landing.limits) else {
        return Ok(());
    };
    // In its workspace's bubble first, as the stacks are walked at once.
    let lands = expecting(lands, stack.record.bubble);
    let tree = lands.tree_of(stack.top).await?;
    let mut nodes = Nodes::new(&lands.objects);
    for path in last.keys().chain(&sources) {
        walk(&mut nodes, Some(tree), path).await?;
    }
    Ok(())
}

/// Reads together the trees of the changesets `ids`, their graph records if `graph`, and
/// the records of keys `more`, into the round's store, which keeps them for the round.
async fn read_ahead<E: Env, O: ObjectBackend, M: MetaBackend>(
    lands: &Engine<E, Overlay<Scoped<O>>, M>,
    ids: &[(ChangesetId, Option<BubbleId>)],
    graph: bool,
    more: BTreeMap<Vec<u8>, Option<BubbleId>>,
) -> Result<(), Error> {
    let ids: BTreeMap<ChangesetId, Option<BubbleId>> = ids.iter().copied().collect();
    let mut asks: Vec<(Vec<u8>, Option<BubbleId>)> = ids
        .iter()
        .map(|(&id, &bubble)| (mapping_key::<RootTree>(id), bubble))
        .collect();
    if graph {
        asks.extend(
            ids.iter()
                .map(|(&id, &bubble)| (mapping_key::<GraphRecord>(id), bubble)),
        );
    }
    asks.extend(more);
    for part in asks.chunks(MAX_RECORDS_READ) {
        let (keys, expected): (Vec<Vec<u8>>, Vec<Option<BubbleId>>) = part.iter().cloned().unzip();
        let read = lands.objects.inner().records_expecting(&keys, &expected);
        read.await.map_err(Error::objects)?;
    }
    Ok(())
}

/// The bubbles of `workspaces`, those of a round's members, the scope of the round, which
/// reads the stacks in those bubbles, and the overlay it writes through, in the permanent
/// store. Their stores are opened at once first, rather than one after the other as the
/// reads come; one that does not opens at the read that needs it, which answers its member
/// alone.
async fn in_bubbles<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    workspaces: &[Result<Option<(WorkspaceRecord, u64)>, Error>],
) -> (Vec<BubbleId>, Scope, Overlay<Scoped<O>>) {
    let bubbles = bubbles_of(workspaces);
    let _ = engine.objects.inner().open_bubbles(&bubbles).await;
    let round_engine = engine.in_round(bubbles.iter().copied());
    let round = round_engine.objects.scope().clone();
    let overlay = Overlay::new(round_engine.objects, engine.landing.kept.clone());
    (bubbles, round, overlay)
}

/// Reads the graph records and the trees of the head and of `tops`, the tops of the round's
/// stacks, each with its workspace's bubble, in one read, and the tops at once, each in its
/// workspace's bubble first, where it was made: the questions of ancestry start from them,
/// and the checks read the trees.
async fn read_tops<E: Env, O: ObjectBackend, M: MetaBackend>(
    lands: &Engine<E, Overlay<Scoped<O>>, M>,
    head: &Ref,
    tops: &[(ChangesetId, Option<BubbleId>)],
) -> Result<(), Error> {
    let mut ids = vec![(head.head, None)];
    ids.extend(tops);
    read_ahead(lands, &ids, true, BTreeMap::new()).await?;
    let in_bubbles: Vec<_> = tops
        .iter()
        .map(|&(top, bubble)| (top, lands.objects.inner().expecting(bubble)))
        .collect();
    let reads = in_bubbles
        .iter()
        .map(|(top, overlay)| overlay.get(top.hash()));
    for read in join_all(reads).await {
        read.map_err(Error::objects)?;
    }
    Ok(())
}

/// The keys of the infos of the contents `stacks` change in the public namespace, each
/// with its stack's workspace's bubble, where it was made.
fn infos_of<'a>(
    stacks: impl Iterator<Item = &'a Stack>,
    regions: &RegionMap,
) -> BTreeMap<Vec<u8>, Option<BubbleId>> {
    let mut infos = BTreeMap::new();
    for stack in stacks {
        for (path, change) in stack.stacked.iter().flat_map(|one| &one.changes) {
            if let FileChange::Change { content, .. } = change
                && regions.namespace_of(path).is_public()
            {
                infos.insert(info_key(*content), stack.record.bubble);
            }
        }
    }
    infos
}

/// `lands`, whose reads look first, and for records past the permanent store only, in
/// `bubble`, the bubble of the workspace whose land they read, if any (see
/// [`Overlay::expecting`]).
fn expecting<E: Env, O: ObjectBackend, M: MetaBackend>(
    lands: &Engine<E, Overlay<Scoped<O>>, M>,
    bubble: Option<BubbleId>,
) -> Engine<E, Overlay<Scoped<O>>, M> {
    let mut lands = lands.clone();
    lands.objects = lands
        .objects
        .with_inner(lands.objects.inner().expecting(bubble));
    lands
}

/// What the round finds of the member landing `request`, whose workspace was read as
/// `read`, for the ref at `head`: its answer, or its stack.
async fn stack<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    request: &LandRequest,
    head: &Ref,
    read: Result<Option<(WorkspaceRecord, u64)>, Error>,
) -> Result<Ahead, Error> {
    let Some((record, version)) = read? else {
        return Ok(Ahead::answer(Err(Error::Moved { now: None })));
    };
    if version != request.expected {
        return Ok(Ahead::answer(
            replay(engine, request, record.head, version).await,
        ));
    }
    let up_to_date = || {
        Ahead::answer(Ok(Landed {
            before: head.clone(),
            after: head.clone(),
            landed: Vec::new(),
            squashed: request.squash,
            workspace: Workspace {
                head: record.head,
                version,
            },
            merged: Vec::new(),
        }))
    };
    let Some(top) = record.head else {
        return Ok(up_to_date());
    };
    // A ref takes no conflict: nor a stack one of whose changesets holds one.
    if let Some((changeset, paths)) = crate::conflicted::conflicted(engine, top).await? {
        let why = LandRefusal::Conflicted { changeset, paths };
        return Ok(Ahead::answer(Err(refusal(why))));
    }
    let (stacked, base) = match stack_of(engine, top, head.head).await? {
        Ok(found) => found,
        Err(why) => return Ok(Ahead::answer(Err(refusal(why)))),
    };
    if stacked.is_empty() {
        return Ok(up_to_date());
    }
    Ok(Ahead::Stack(Box::new(Stack {
        record,
        version,
        top,
        stacked,
        base,
        landed: Vec::new(),
        refused: None,
    })))
}

/// The transaction that lands `landing` onto `onto` from `head`, and the move of each
/// workspace it lands, to tell once it committed.
fn transaction<E: Env, O: ObjectBackend, M: MetaBackend>(
    onto: &RefName,
    head: &Ref,
    regions_version: Option<u64>,
    members: &[LandMember<E, O, M>],
    landing: &[(usize, Prepared)],
    millis: i64,
) -> (Txn, Vec<(WorkspaceName, Move)>) {
    let key = ref_key(onto);
    let tip = landing
        .iter()
        .rev()
        .find_map(|(_, prepared)| prepared.tip())
        .unwrap_or(head.head);
    let regions = match regions_version {
        None => Cond::Absent(REGIONS_KEY.to_vec()),
        Some(version) => Cond::VersionEq(REGIONS_KEY.to_vec(), version),
    };
    let mut conditions = vec![Cond::VersionEq(key.clone(), head.version), regions];
    let mut lands = Vec::with_capacity(landing.len());
    let mut writes = vec![Write::Put(key, encode_ref(tip, &head.rules))];
    let mut moves = Vec::new();
    let mut told = Vec::with_capacity(landing.len());
    // The versions each land made, one entry per change for them all.
    let mut versions = Vec::new();
    // Whether index entries are written.
    let mut indexed = false;
    for (index, prepared) in landing {
        let Some(member) = members.get(*index) else {
            continue;
        };
        let name = &member.request.workspace;
        let landed = prepared.tip();
        let by = member.engine.actor().map(str::to_owned);
        let key = workspace_key(name);
        conditions.push(Cond::VersionEq(key.clone(), prepared.version));
        let record = WorkspaceRecord {
            head: landed,
            base: landed,
            moved: Some(millis),
            ..prepared.record.clone()
        };
        moves.push(Write::Put(key, encode_workspace(&record)));
        let entry = Move {
            before: prepared.record.head,
            after: landed,
            millis,
            cause: Cause::Landed,
            by: by.clone(),
            previous: Some(prepared.version),
        };
        moves.push(Write::Append {
            prefix: log_prefix(name),
            value: entry.encode(),
        });
        told.push((name.clone(), entry));
        for (n, (&(original, made), &change)) in
            prepared.pairs.iter().zip(&prepared.changes).enumerate()
        {
            conditions.push(Cond::Absent(landed_key(original)));
            moves.push(Write::Put(landed_key(original), encode_landed(made)));
            // A stack squashed lands as a version of its first change, whose id it keeps.
            if !prepared.squashed || n == 0 {
                let version = RecordedVersion {
                    changeset: made,
                    cause: VersionCause::Land,
                    from: original,
                    by: by.clone(),
                };
                versions.push((change, version));
            }
        }
        let entries = index_writes(prepared);
        indexed |= !entries.is_empty();
        moves.extend(entries);
        if prepared.forgets {
            moves.push(Write::Delete(land_conflicts_key(name)));
        }
        lands.push(LandEntry {
            by,
            workspace: name.clone(),
            version: prepared.version,
            pairs: prepared.pairs.clone(),
            squashed: prepared.squashed,
            merged: prepared.merged.clone(),
            agent: member.request.agent.as_deref().cloned(),
        });
    }
    let entry = RefLand {
        before: head.head,
        after: tip,
        millis,
        previous: head.version,
        lands,
    };
    writes.push(Write::Append {
        prefix: ref_log_prefix(onto),
        value: entry.encode(),
    });
    // As every write of index entries does: a new region is made on its condition.
    if indexed {
        writes.push(Write::Put(KNOWN_KEY.to_vec(), Vec::new()));
    }
    writes.extend(moves);
    writes.extend(crate::amend::version_writes(versions, millis));
    (Txn::new(conditions, writes), told)
}

/// The index entries a land of `prepared` writes, all empty, as those of the permanent
/// store: of each changeset the round made for it; and, for a workspace with a bubble, of
/// each changeset of its stack that lands as it is, which the promotion copied out of the
/// bubble (see [`promote`]).
fn index_writes(prepared: &Prepared) -> Vec<Write> {
    let promoted = prepared
        .pairs
        .iter()
        .map(|&(_, landed)| landed)
        .filter(|landed| prepared.record.bubble.is_some() && !prepared.made.contains(landed));
    prepared
        .made
        .iter()
        .copied()
        .chain(promoted)
        .map(|id| Write::Put(index_key(id), INDEX_VALUE.to_vec()))
        .collect()
}

/// What a member is prepared against.
struct Context<'a, E, O, M> {
    /// The engine that lands: its committer and its bounds; in a round, over the round's
    /// store.
    engine: &'a Engine<E, O, M>,
    /// The engine of the caller, which checks the caller's rights: in a round, over the
    /// round's store too.
    caller: &'a Engine<E, O, M>,
    /// The request.
    request: &'a LandRequest,
    /// What learns of each changeset the land makes, before it is checked and derived: in
    /// a round, its store, which takes the changeset's derived values as absent.
    fresh: Option<&'a (dyn Fn(ChangesetId) + Send + Sync)>,
    /// The ref as read.
    head: &'a Ref,
    /// The tip: the ref's head, or the last changeset a member before it made.
    tip: ChangesetId,
    /// The regions as read, and their version.
    regions: &'a RegionMap,
    regions_version: Option<u64>,
    /// The time of the land.
    millis: i64,
    /// The operations left in the transaction.
    room: usize,
}

/// A changeset of a stack: its id, the changeset, and its file changes.
struct Stacked {
    id: ChangesetId,
    changeset: Changeset,
    changes: BTreeMap<RepoPath, FileChange>,
}

impl<E, O, M> Context<'_, E, O, M> {
    /// Tells [`fresh`](Self::fresh), if any, of the changeset of `bytes` the land is about
    /// to add, and gives the bytes back.
    fn made(&self, bytes: Vec<u8>) -> Vec<u8> {
        if let Some(fresh) = self.fresh {
            fresh(ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes)));
        }
        bytes
    }
}

/// The refusal of a land for `why`.
fn refused(why: LandRefusal) -> Step {
    Step::Answer(Err(refusal(why)))
}

/// The error that refuses a land for `why`.
fn refusal(why: LandRefusal) -> Error {
    Error::Refused(Refusal::Land(Box::new(why)))
}

/// Prepares a member whose round found `found`, its files merged outside the round if
/// `merged`, those that changed since merged again as `round_merge` allows: checks its
/// stack against the tip, and rebases it there.
async fn prepare<E: Env, O: ObjectBackend, M: MetaBackend>(
    context: Context<'_, E, O, M>,
    nodes: &mut Nodes<'_, Scoped<O>>,
    found: Ahead,
    merged: Option<&merge::Premerged>,
    round_merge: &mut merge::RoundMerge,
) -> Result<Step, Error> {
    let Context { request, tip, .. } = context;
    let stack = match found {
        Ahead::Answer(answer) => return Ok(Step::Answer(*answer)),
        Ahead::Stack(stack) => stack,
    };
    let Stack {
        record,
        version,
        top,
        stacked: stack,
        base,
        landed,
        refused: records,
    } = *stack;
    if let Some(why) = rules::squash_required(&context) {
        return Ok(refused(why));
    }
    let forgets = records.is_some();
    if member_ops(stack.len(), stack.len()) + usize::from(forgets) > context.room {
        return Ok(Step::Later);
    }
    // No changeset lands twice.
    for (stacked, entry) in stack.iter().zip(&landed) {
        if let Some(entry) = entry {
            let landed = decode_landed(&landed_key(stacked.id), &entry.value)?;
            return Ok(refused(LandRefusal::AlreadyLanded {
                id: stacked.id,
                landed,
            }));
        }
    }
    let in_round = Mode::Round(merged, round_merge);
    let checked = match check(&context, nodes, &stack, base, top, in_round).await? {
        Checks::Done(checked) => checked,
        Checks::Refused(why) => return Ok(refused(why)),
        Checks::Merge => return Ok(Step::Merge),
    };
    let owner = record.owner.as_deref();
    if let Some(why) = rules::approvals(&context, nodes, &stack, owner).await? {
        return Ok(refused(why));
    }
    let fast = base == Some(tip) && checked.resolved.is_empty() && !request.squash;
    let made = if fast {
        rights(&context, &stack)?;
        Ok(stack
            .iter()
            .map(|stacked| (stacked.id, stacked.id))
            .collect())
    } else if request.squash {
        squash(&context, &stack, base, top, &checked.resolved).await?
    } else {
        rebase(&context, &stack, &checked).await?
    };
    match made {
        Ok(pairs) => {
            if let Some(&(_, last)) = pairs.last()
                && let Some(why) = rules::tested(&context, last).await?
            {
                return Ok(refused(why));
            }
            let mut made: Vec<ChangesetId> = if fast {
                Vec::new()
            } else {
                pairs.iter().map(|(_, landed)| *landed).collect()
            };
            // A squash makes one changeset of them all.
            made.dedup();
            let lesson = match (records, pairs.last()) {
                (Some(files), Some(&(_, tip))) => {
                    known::lesson(&request.onto, (&stack, record.bubble), files, tip)
                }
                _ => None,
            };
            Ok(Step::Land(Prepared {
                record,
                version,
                pairs,
                changes: stack
                    .iter()
                    .map(|stacked| stacked.changeset.change_id)
                    .collect(),
                made,
                squashed: request.squash,
                merged: checked.merged,
                forgets,
                lesson,
            }))
        }
        Err(error) => Ok(Step::Answer(Err(error))),
    }
}

/// The stack of a workspace at `top` for a ref at `head`: its first-parent chain down to,
/// not including, the first changeset in the ref, oldest first, with its base, that
/// changeset; or the refusal of a merge, a snapshot, or a stack too long.
///
/// Each changeset of the chain is known, as the head of a workspace and each of its
/// ancestors are: it is read as it is stored.
async fn stack_of<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    top: ChangesetId,
    head: ChangesetId,
) -> Result<Result<(Vec<Stacked>, Option<ChangesetId>), LandRefusal>, Error> {
    let mut stack = Vec::new();
    let mut at = Some(top);
    let base = loop {
        let Some(id) = at else {
            break None;
        };
        if is_ancestor(engine, id, head).await? {
            break Some(id);
        }
        if stack.len() == MAX_STACK {
            return Ok(Err(LandRefusal::StackTooLong {
                len: MAX_STACK + 1,
                max: MAX_STACK,
            }));
        }
        let changeset = engine
            .objects
            .get_object::<Changeset>(id)
            .await
            .map_err(Error::objects)?
            .ok_or(Error::Unknown(id))?;
        if changeset.parents.len() > 1 {
            return Ok(Err(LandRefusal::StackHasMerge { id }));
        }
        if changeset.snapshot {
            return Ok(Err(LandRefusal::Snapshot { id }));
        }
        at = changeset.parents.first().copied();
        stack.push((id, changeset));
    };
    stack.reverse();
    let mut stacked = Vec::with_capacity(stack.len());
    for (id, changeset) in stack {
        let changes = match &changeset.file_changes {
            FileChanges::Inline(changes) => changes.clone(),
            FileChanges::Sharded(top) => {
                let mut read = BTreeMap::new();
                let mut entries = file_changes_async(*top, StoreFetch::new(&engine.objects));
                while let Some(next) = entries.next().await {
                    let (path, change) = next.map_err(|error| list_error(*top, error))?;
                    read.insert(path, change);
                }
                read
            }
        };
        stacked.push(Stacked {
            id,
            changeset,
            changes,
        });
    }
    Ok(Ok((stacked, base)))
}

/// An error of the read of the list of changes `top` of a known changeset: damage.
fn list_error(top: FileChangeListId, error: FetchError<StoreError>) -> Error {
    match error {
        FetchError::Fetch(error) => Error::objects(error),
        FetchError::Read(error) => Error::damaged(Damage::ChangeList { top, error }),
    }
}

/// What the checks of a stack found: the files merged, each with the place of the last
/// changeset of the stack that changes it, and the record of each merged.
struct Checked {
    resolved: BTreeMap<RepoPath, (usize, FileChange)>,
    merged: Vec<LandMergedFile>,
}

/// What the checks of a stack give.
enum Checks {
    /// It may land, with these files merged.
    Done(Checked),
    /// It is refused.
    Refused(LandRefusal),
    /// It goes back to its caller, to merge the files both it and the ref changed.
    Merge,
}

/// How the checks of a stack treat a file both it and the ref changed.
enum Mode<'a, 'b> {
    /// In the round of the ref's lands: the member goes back to its caller to merge it, if
    /// the engine merges and the ref allows it; and a member merged against a head checks
    /// only what landed since that head: a file of its stack that changed since is merged
    /// again here when that is cheap, as the round's merges again allow, else the member
    /// goes back.
    Round(Option<&'a merge::Premerged>, &'a mut merge::RoundMerge),
    /// Outside the round, against the head as read: each merged, here.
    Merge(&'a mut merge::Merging<'b>),
}

impl<'a> Mode<'a, '_> {
    /// The files merged outside the round, against a head, if any.
    fn premerged(&self) -> Option<&'a merge::Premerged> {
        match self {
            Self::Round(premerged, _) => *premerged,
            Self::Merge(_) => None,
        }
    }
}

/// Whether the ref `head` lets a land merge a file that both its stack and the ref changed:
/// not one that refuses any overlap (`strict`), nor one that needs approvals, as a merge
/// inside a file would land lines nobody approved.
fn merge_allowed(head: &Ref) -> bool {
    head.rules.merges()
}

/// A path walked down a tree.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Walked {
    /// What is at the path.
    entry: Option<Entry>,
    /// The depth of a component that is a file, above the path: what the path can't be
    /// below.
    blocked: Option<usize>,
    /// How many components from the top are there.
    present: usize,
}

impl Walked {
    /// What the path is, for a comparison: the entry, or the file above it.
    fn state(&self) -> (Option<&Entry>, Option<usize>) {
        (self.entry.as_ref(), self.blocked)
    }

    /// Whether a directory is at the path.
    fn is_dir(&self) -> bool {
        matches!(self.entry, Some(Entry::Dir { .. }))
    }

    /// The file at the path, if a file is there.
    fn file(&self) -> Option<File> {
        match self.entry {
            Some(Entry::File {
                content,
                size,
                kind,
            }) => Some(File {
                content,
                size,
                kind,
            }),
            _ => None,
        }
    }
}

/// The nodes of trees and lists of changes a round reads, each fetched once, and checked in
/// full once: the trees of a ref's head, of a stack's base and of its top share most of
/// their nodes, and so do the tips of the members of a batch, so the paths of a stack walked
/// down the three, and a batch of stacks, read each node once. Bounded: past
/// [`NODES_BYTES`] it forgets the nodes and reads them again.
struct Nodes<'a, O> {
    store: &'a O,
    held: BTreeMap<Hash, Vec<u8>>,
    /// The length of their bytes, all together.
    bytes: usize,
    checked: CheckedNodes,
}

impl<'a, O> Nodes<'a, O> {
    /// None read yet, from `store`.
    fn new(store: &'a O) -> Self {
        Self {
            store,
            held: BTreeMap::new(),
            bytes: 0,
            checked: CheckedNodes::new(NODES_CHECKED),
        }
    }
}

impl<O: ObjectBackend> Fetch for Nodes<'_, Scoped<O>> {
    type Error = StoreError;

    async fn fetch(&mut self, hash: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(bytes) = self.held.get(&hash) {
            return Ok(Some(bytes.clone()));
        }
        let fetched = StoreFetch::new(self.store).fetch(hash).await?;
        if let Some(bytes) = &fetched {
            if self.bytes.saturating_add(bytes.len()) > NODES_BYTES {
                self.held.clear();
                self.bytes = 0;
            }
            self.bytes = self.bytes.saturating_add(bytes.len());
            self.held.insert(hash, bytes.clone());
        }
        Ok(fetched)
    }

    fn checked(&mut self, hash: Hash) -> Option<CheckedNode> {
        self.checked.get(hash)
    }

    fn note_checked(&mut self, hash: Hash, checked: CheckedNode) {
        self.checked.insert(hash, checked);
    }
}

/// Walks `path` down the tree `root` (none: the tree of no file).
async fn walk<O: ObjectBackend>(
    nodes: &mut Nodes<'_, Scoped<O>>,
    root: Option<TreeId>,
    path: &RepoPath,
) -> Result<Walked, Error> {
    let mut walked = Walked {
        entry: None,
        blocked: None,
        present: 0,
    };
    let Some(mut dir) = root else {
        return Ok(walked);
    };
    let mut components = path.components().enumerate().peekable();
    while let Some((depth, name)) = components.next() {
        let entry = tree::lookup_async(dir, name, &mut *nodes)
            .await
            .map_err(|error| tree_error(dir, error))?;
        let Some(entry) = entry else {
            break;
        };
        walked.present = depth + 1;
        if components.peek().is_none() {
            walked.entry = Some(entry);
            break;
        }
        match entry {
            Entry::Dir { tree, .. } => dir = tree,
            // A conflict stands where a file would.
            Entry::File { .. } | Entry::Conflict { .. } => {
                walked.blocked = Some(depth);
                break;
            }
        }
    }
    Ok(walked)
}

/// The place of the last changeset of the stack that changes each path, and the paths the
/// stack copies from; or the refusal of a bound passed.
type Bounded = (BTreeMap<RepoPath, usize>, BTreeSet<RepoPath>);

/// Checks the sizes of the stack against `limits`: what it changes, and copies from.
fn bounded(stack: &[Stacked], limits: LandLimits) -> Result<Bounded, LandRefusal> {
    let mut last = BTreeMap::new();
    let mut sources = BTreeSet::new();
    let mut count = 0_u64;
    for (place, stacked) in stack.iter().enumerate() {
        for (path, change) in &stacked.changes {
            count += 1;
            if count > limits.max_files {
                return Err(LandRefusal::TooManyFiles {
                    count,
                    max: limits.max_files,
                });
            }
            if let FileChange::Change {
                size, copy_from, ..
            } = change
            {
                if *size > limits.max_file_bytes {
                    return Err(LandRefusal::FileTooLarge {
                        id: stacked.id,
                        path: path.clone(),
                        size: *size,
                        max: limits.max_file_bytes,
                    });
                }
                if let Some((from, _)) = copy_from {
                    sources.insert(from.clone());
                }
            }
            last.insert(path.clone(), place);
        }
    }
    Ok((last, sources))
}

/// What a path that the ref changed since the base, and the stack changes or copies from,
/// calls for.
enum Judged {
    /// Nothing: a copy's source still there.
    Fine,
    /// A conflict.
    Conflict(ConflictKind),
    /// A file both sides changed, to be merged: the files at the base, in the ref's head
    /// and at the stack's head.
    Both([Option<File>; 3]),
}

/// Judges `path`, which the ref changed since the base (from `on_base` to `on_tip`), and the
/// stack changes (`changed`, to `on_stack`) or copies from.
fn judged(changed: bool, [on_base, on_tip, on_stack]: [&Walked; 3]) -> Judged {
    // A conflict held on a side is no file to merge: whoever holds it resolves it first.
    let held = |walked: &Walked| matches!(walked.entry, Some(Entry::Conflict { .. }));
    if held(on_base) || held(on_tip) || held(on_stack) {
        return Judged::Conflict(ConflictKind::BothChanged);
    }
    if !changed {
        // A copy's source that the ref changed is copied from as it is now; one the ref
        // removed is a conflict.
        return if matches!(on_tip.entry, Some(Entry::File { .. })) {
            Judged::Fine
        } else {
            Judged::Conflict(ConflictKind::DeleteChange)
        };
    }
    if on_base.blocked != on_tip.blocked
        || on_base.is_dir()
        || on_tip.is_dir()
        || on_stack.is_dir()
        || on_stack.blocked.is_some()
    {
        return Judged::Conflict(ConflictKind::Nested);
    }
    if on_base.entry.is_some() && (on_tip.entry.is_none() || on_stack.entry.is_none()) {
        return Judged::Conflict(ConflictKind::DeleteChange);
    }
    Judged::Both([on_base.file(), on_tip.file(), on_stack.file()])
}

/// A conflict found by the checks: its kind, and the steps tried on it.
type Found = (ConflictKind, Vec<LadderStep>);

/// Checks the stack: its sizes, then each path it changes, or copies from, against what
/// landed since `base` (the tip's tree against the base's, path by path), or since the head
/// its files were merged against, then the portability of the paths it adds. A file both
/// sides changed is treated as `mode` says. Gives the files merged, or the refusal, or that
/// the member goes back to merge.
async fn check<E: Env, O: ObjectBackend, M: MetaBackend>(
    context: &Context<'_, E, O, M>,
    nodes: &mut Nodes<'_, Scoped<O>>,
    stack: &[Stacked],
    base: Option<ChangesetId>,
    top: ChangesetId,
    mut mode: Mode<'_, '_>,
) -> Result<Checks, Error> {
    let engine = context.engine;
    let (last, sources) = match bounded(stack, engine.landing.limits) {
        Ok(bounded) => bounded,
        Err(why) => return Ok(Checks::Refused(why)),
    };
    let allowed = merge_allowed(context.head);
    // Merged while the ref allowed it, then its rules changed: checked as merged by no one,
    // against the rules read with the head.
    let premerged = mode.premerged().filter(|_| allowed);
    // Merged on another base (the ref moved back), the stack is not the one merged.
    if premerged.is_some_and(|premerged| premerged.base != base) {
        return Ok(Checks::Merge);
    }
    let since = premerged.map_or(base, |premerged| Some(premerged.against));
    let since_tree = match since {
        Some(since) => Some(engine.tree_of(since).await?),
        None => None,
    };
    let tip_tree = engine.tree_of(context.tip).await?;
    let stack_tree = engine.tree_of(top).await?;
    let may_merge = engine.landing.merger.is_some() && allowed;
    let mut conflicts: BTreeMap<RepoPath, Found> = BTreeMap::new();
    let mut resolved = BTreeMap::new();
    let mut merged = Vec::new();
    let mut again = false;
    // The files of the stack merged again in the round.
    let mut redone = BTreeMap::new();
    let mut walked_tip = BTreeMap::new();
    let mut walked_stack = BTreeMap::new();
    for path in last
        .keys()
        .chain(sources.iter().filter(|p| !last.contains_key(*p)))
    {
        let on_tip = walk(nodes, Some(tip_tree), path).await?;
        let on_stack = walk(nodes, Some(stack_tree), path).await?;
        let place = last.get(path).copied();
        if since != Some(context.tip) {
            let on_since = walk(nodes, since_tree, path).await?;
            if on_since.state() != on_tip.state() {
                if let (Some(_), Some(_), Mode::Round(_, round)) = (premerged, place, &mut mode) {
                    // What landed since the merge changed a file of the stack: merged again
                    // here if that is cheap, else back to merge outside.
                    let sides = [&on_tip, &on_stack];
                    let file = if again {
                        None
                    } else {
                        round.file(context, nodes, base, path, sides).await?
                    };
                    match file {
                        Some(file) => drop(redone.insert(path.clone(), file)),
                        None => again = true,
                    }
                } else {
                    match judged(place.is_some(), [&on_since, &on_tip, &on_stack]) {
                        Judged::Fine => {}
                        Judged::Conflict(kind) => {
                            conflicts.insert(path.clone(), (kind, Vec::new()));
                        }
                        Judged::Both(sides) => match &mut mode {
                            Mode::Round(..) if may_merge => again = true,
                            Mode::Merge(merging) if allowed => {
                                match merging.file(context, path, sides).await? {
                                    Ok((change, record)) => {
                                        resolved.insert(path.clone(), (place.unwrap_or(0), change));
                                        merged.extend(record);
                                    }
                                    Err(found) => {
                                        conflicts.insert(path.clone(), found);
                                    }
                                }
                            }
                            _ => {
                                conflicts
                                    .insert(path.clone(), (ConflictKind::BothChanged, Vec::new()));
                            }
                        },
                    }
                }
            }
        }
        if let (Some(premerged), Some(place)) = (premerged, place)
            && let Some(change) = premerged.lands(path, &redone)
        {
            resolved.insert(path.clone(), (place, change.clone()));
        }
        walked_tip.insert(path.clone(), on_tip);
        walked_stack.insert(path.clone(), on_stack);
    }
    portability(nodes, tip_tree, &walked_tip, &walked_stack, &mut conflicts).await?;
    if conflicts.is_empty() {
        if again {
            return Ok(Checks::Merge);
        }
        if let Some(premerged) = premerged {
            merged = premerged.records(&redone);
        }
        return Ok(Checks::Done(Checked { resolved, merged }));
    }
    conflicted(context, nodes, base, [tip_tree, stack_tree], conflicts).await
}

/// The refusal of a stack on `base` for `conflicts`, each naming the changesets that
/// landed since and touched its path.
async fn conflicted<E: Env, O: ObjectBackend, M: MetaBackend>(
    context: &Context<'_, E, O, M>,
    nodes: &mut Nodes<'_, Scoped<O>>,
    base: Option<ChangesetId>,
    [tip_tree, stack_tree]: [TreeId; 2],
    conflicts: BTreeMap<RepoPath, Found>,
) -> Result<Checks, Error> {
    let named = if base == Some(context.tip) {
        BTreeMap::new()
    } else {
        touched(context.engine, nodes, context.tip, base, &conflicts).await?
    };
    let base_tree = match base {
        Some(base) => Some(context.engine.tree_of(base).await?),
        None => None,
    };
    let mut whys = context::Whys::default();
    let mut answered = Vec::with_capacity(conflicts.len());
    for (path, (kind, tried)) in conflicts {
        let landed = named.get(&path).cloned().unwrap_or_default();
        let named_files = !matches!(kind, ConflictKind::Case { .. } | ConflictKind::Reserved);
        let context = if named_files && answered.len() < MAX_CONTEXT_FILES {
            let files = [
                walk(nodes, base_tree, &path).await?.file(),
                walk(nodes, Some(stack_tree), &path).await?.file(),
                walk(nodes, Some(tip_tree), &path).await?.file(),
            ];
            let found = context::context(
                context.caller,
                context.regions,
                &path,
                files,
                &landed,
                &mut whys,
            )
            .await?;
            Some(Box::new(found))
        } else {
            None
        };
        answered.push(Conflict {
            path,
            kind,
            landed,
            tried,
            context,
        });
    }
    Ok(Checks::Refused(LandRefusal::Conflicts(answered)))
}

/// Whether `name` is one some systems can't hold: a name of a device that Windows reserves,
/// with or without an extension, or a name that ends with a dot or a space.
fn reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).to_lowercase();
    RESERVED.contains(&stem.as_str()) || name.ends_with('.') || name.ends_with(' ')
}

/// The case-folded form of a name, as a system that folds case compares names.
fn folded(name: &str) -> String {
    name.to_lowercase()
}

/// Checks the portability of the paths the stack adds (at its head, a file where the tip
/// has nothing): no new name that a system reserves, and no new name beside another of the
/// same folded case, in the tip or among the stack's, that the stack keeps.
async fn portability<O: ObjectBackend>(
    nodes: &mut Nodes<'_, Scoped<O>>,
    tip_tree: TreeId,
    walked_tip: &BTreeMap<RepoPath, Walked>,
    walked_stack: &BTreeMap<RepoPath, Walked>,
    conflicts: &mut BTreeMap<RepoPath, Found>,
) -> Result<(), Error> {
    // The folded names of each directory of the tip that a new name goes into.
    let mut listed: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    // The new names of the stack, by directory and folded name.
    let mut added: BTreeMap<(String, String), String> = BTreeMap::new();
    for (path, on_tip) in walked_tip {
        let new = on_tip.entry.is_none()
            && on_tip.blocked.is_none()
            && matches!(
                walked_stack.get(path).and_then(|top| top.entry.as_ref()),
                Some(Entry::File { .. })
            );
        if !new || conflicts.contains_key(path) {
            continue;
        }
        let components: Vec<&str> = path.components().collect();
        let mut kind = None;
        for (depth, name) in components.iter().enumerate().skip(on_tip.present) {
            let dir = components.get(..depth).unwrap_or_default().join("/");
            if reserved(name) {
                kind = Some(ConflictKind::Reserved);
                break;
            }
            let fold = folded(name);
            if depth == on_tip.present {
                if !listed.contains_key(&dir) {
                    let names = names_of(nodes, tip_tree, &dir).await?;
                    listed.insert(dir.clone(), names);
                }
                let others = listed
                    .get(&dir)
                    .and_then(|names| names.get(&fold))
                    .cloned()
                    .unwrap_or_default();
                for other in others {
                    if other == *name {
                        continue;
                    }
                    let Ok(other) = RepoPath::new(joined(&dir, &other)) else {
                        continue;
                    };
                    // Unless the stack removes it.
                    let removed = walked_stack
                        .get(&other)
                        .is_some_and(|top| top.entry.is_none() && top.blocked.is_none());
                    if !removed {
                        kind = Some(ConflictKind::Case { other });
                        break;
                    }
                }
                if kind.is_some() {
                    break;
                }
            }
            match added.get(&(dir.clone(), fold.clone())) {
                Some(other) if other != name => {
                    if let Ok(other) = RepoPath::new(joined(&dir, other)) {
                        kind = Some(ConflictKind::Case { other });
                    }
                    break;
                }
                Some(_) => {}
                None => {
                    added.insert((dir, fold), (*name).to_owned());
                }
            }
        }
        if let Some(kind) = kind {
            conflicts.insert(path.clone(), (kind, Vec::new()));
        }
    }
    Ok(())
}

/// `name` in the directory `dir` ("" for the top).
fn joined(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// The names of the directory `dir` of the tree `root`, by their folded forms; none if it
/// is not a directory there.
async fn names_of<O: ObjectBackend>(
    nodes: &mut Nodes<'_, Scoped<O>>,
    root: TreeId,
    dir: &str,
) -> Result<BTreeMap<String, Vec<String>>, Error> {
    let tree = if dir.is_empty() {
        Some(root)
    } else {
        match RepoPath::new(dir) {
            Ok(path) => match walk(nodes, Some(root), &path).await?.entry {
                Some(Entry::Dir { tree, .. }) => Some(tree),
                _ => None,
            },
            Err(_) => None,
        }
    };
    let mut names: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let Some(tree) = tree else {
        return Ok(names);
    };
    let mut entries = tree::entries_async(tree, &mut *nodes);
    while let Some(next) = entries.next().await {
        let (name, _) = next.map_err(|error| tree_error(tree, error))?;
        names
            .entry(folded(name.as_str()))
            .or_default()
            .push(name.as_str().to_owned());
    }
    Ok(names)
}

/// The changesets on the first-parent chain of `tip` down to `base` that touched each
/// conflicting path (for a clash of case, the other path), newest first: at most
/// [`MAX_NAMED`] each, and [`MAX_TOUCH_WALK`] changesets read.
async fn touched<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    nodes: &mut Nodes<'_, Scoped<O>>,
    tip: ChangesetId,
    base: Option<ChangesetId>,
    conflicts: &BTreeMap<RepoPath, Found>,
) -> Result<BTreeMap<RepoPath, Vec<ChangesetId>>, Error> {
    let looked: Vec<(RepoPath, RepoPath)> = conflicts
        .iter()
        .filter_map(|(path, (kind, _))| match kind {
            ConflictKind::Reserved => None,
            ConflictKind::Case { other } => Some((path.clone(), other.clone())),
            _ => Some((path.clone(), path.clone())),
        })
        .collect();
    let mut named: BTreeMap<RepoPath, Vec<ChangesetId>> = BTreeMap::new();
    let mut at = Some(tip);
    for _ in 0..MAX_TOUCH_WALK {
        let Some(id) = at else {
            break;
        };
        if Some(id) == base {
            break;
        }
        let Some(changeset) = engine.changeset(id).await? else {
            break;
        };
        let changes: Vec<RepoPath> = match &changeset.file_changes {
            FileChanges::Inline(changes) => changes.keys().cloned().collect(),
            FileChanges::Sharded(top) => {
                let mut paths = Vec::new();
                let mut entries = file_changes_async(*top, &mut *nodes);
                while let Some(next) = entries.next().await {
                    let (path, _) = next.map_err(|error| list_error(*top, error))?;
                    paths.push(path);
                }
                paths
            }
        };
        for (path, wanted) in &looked {
            let hit = changes.iter().any(|changed| {
                changed == wanted
                    || changed.is_ancestor_of(wanted)
                    || wanted.is_ancestor_of(changed)
            });
            if hit {
                let list = named.entry(path.clone()).or_default();
                if list.len() < MAX_NAMED {
                    list.push(id);
                }
            }
        }
        at = changeset.parents.first().copied();
    }
    Ok(named)
}

/// Checks that the member's caller writes every path of the stack under the regions as
/// they are: the check of a creation, for a stack that lands as it is.
fn rights<E: Env, O: ObjectBackend, M: MetaBackend>(
    context: &Context<'_, E, O, M>,
    stack: &[Stacked],
) -> Result<(), Error> {
    let Some(user) = context.caller.checked_user() else {
        return Ok(());
    };
    for (index, stacked) in stack.iter().enumerate() {
        for path in stacked.changes.keys() {
            if let Err(denied) = context.regions.may_change(user, path) {
                return Err(Error::Refused(Refusal::Changeset {
                    index,
                    id: stacked.id,
                    why: Box::new(ChangesetRefusal::NotWriter {
                        path: path.clone(),
                        region: denied.id.clone(),
                    }),
                }));
            }
        }
    }
    Ok(())
}

/// The changeset `changeset` of a stack, re-parented onto `parent` and committed by the
/// engine at the land's time.
fn recommitted<E, O, M>(
    context: &Context<'_, E, O, M>,
    changeset: &Changeset,
    parent: ChangesetId,
) -> Changeset {
    let mut made = changeset.clone();
    made.parents = vec![parent];
    made.committer = Some(context.engine.landing.committer.clone());
    made.commit_time = Some(Timestamp {
        millis: context.millis,
        offset_minutes: 0,
    });
    made.signature = None;
    made
}

/// The file changes `changes` of a changeset whose parent is `parent`, built, their nodes
/// stored; or the refusal of changeset `index` of the stack, `id`.
async fn built<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    parent: ChangesetId,
    changes: &BTreeMap<RepoPath, FileChange>,
    (index, id): (usize, ChangesetId),
) -> Result<FileChanges, Error> {
    let mut nodes = Vec::new();
    let built = match FileChanges::build(&[parent], changes, |node| nodes.push(node)) {
        Ok(built) => built,
        Err(BuildError::Changeset(error)) => {
            return Err(Error::Refused(Refusal::Changeset {
                index,
                id,
                why: Box::new(ChangesetRefusal::Undecodable(ObjectError::Changeset(error))),
            }));
        }
        Err(error) => {
            return Err(Error::damaged(Damage::Objects(StoreError::failed(
                error.to_string(),
            ))));
        }
    };
    for node in nodes {
        engine
            .objects
            .put(node.ty, node.hash, node.bytes)
            .await
            .map_err(Error::objects)?;
    }
    Ok(built.file_changes)
}

/// Rebases the stack onto the tip, each changeset re-parented onto the one before, and
/// makes the changesets known as a creation would, checked by the member's engine: the
/// pairs, or the refusal of a changeset, named as the stack's.
async fn rebase<E: Env, O: ObjectBackend, M: MetaBackend>(
    context: &Context<'_, E, O, M>,
    stack: &[Stacked],
    checked: &Checked,
) -> Result<Result<Vec<(ChangesetId, ChangesetId)>, Error>, Error> {
    let engine = context.engine;
    let mut batch = Batch::with_regions(
        context.caller,
        context.regions.clone(),
        context.regions_version,
    )
    .await?;
    // The tip is the ref's head or a changeset of the round, checked against the same
    // regions; and what the land makes is new.
    batch.assume_known(context.tip);
    batch.made_now();
    let mut parent = context.tip;
    let mut pairs = Vec::with_capacity(stack.len());
    for (index, stacked) in stack.iter().enumerate() {
        let mut made = recommitted(context, &stacked.changeset, parent);
        let copies = stacked.changes.values().any(|change| {
            matches!(
                change,
                FileChange::Change {
                    copy_from: Some(_),
                    ..
                }
            )
        });
        let resolved: Vec<_> = checked
            .resolved
            .iter()
            .filter(|(_, (place, _))| *place == index)
            .collect();
        if copies || !resolved.is_empty() {
            let mut changes = stacked.changes.clone();
            for change in changes.values_mut() {
                if let FileChange::Change {
                    copy_from: Some((_, from)),
                    ..
                } = change
                {
                    *from = parent;
                }
            }
            for (path, (_, change)) in resolved {
                changes.insert(path.clone(), change.clone());
            }
            made.file_changes = built(engine, parent, &changes, (index, stacked.id)).await?;
        }
        match batch.add(index, context.made(made.to_bytes())).await {
            Ok(id) => {
                pairs.push((stacked.id, id));
                parent = id;
            }
            Err(Error::Refused(Refusal::Changeset { why, .. })) => {
                return Ok(Err(Error::Refused(Refusal::Changeset {
                    index,
                    id: stacked.id,
                    why,
                })));
            }
            Err(error) => return Err(error),
        }
    }
    batch.make_derived().await?;
    Ok(Ok(pairs))
}

/// Squashes the stack into one changeset on the tip, of its net changes from `base` to
/// `top`, and makes it known as [`rebase`] does.
async fn squash<E: Env, O: ObjectBackend, M: MetaBackend>(
    context: &Context<'_, E, O, M>,
    stack: &[Stacked],
    base: Option<ChangesetId>,
    top: ChangesetId,
    resolved: &BTreeMap<RepoPath, (usize, FileChange)>,
) -> Result<Result<Vec<(ChangesetId, ChangesetId)>, Error>, Error> {
    let engine = context.engine;
    let Some(first) = stack.first() else {
        return Ok(Ok(Vec::new()));
    };
    let mut changes = BTreeMap::new();
    let mut after: Option<RepoPath> = None;
    loop {
        let page =
            crate::query::changed_files(engine, base, Some(top), after.as_ref(), MAX_PAGE).await?;
        for (path, change) in page.files {
            let change = match change {
                Change::Added(file) | Change::Changed { after: file, .. } => FileChange::Change {
                    content: file.content,
                    size: file.size,
                    kind: file.kind,
                    copy_from: None,
                },
                Change::Removed(_) => FileChange::Delete,
            };
            after = Some(path.clone());
            changes.insert(path, change);
        }
        if !page.more {
            break;
        }
    }
    for (path, (_, change)) in resolved {
        changes.insert(path.clone(), change.clone());
    }
    let mut made = recommitted(context, &first.changeset, context.tip);
    made.message = context.request.message.clone().unwrap_or_else(|| {
        stack
            .iter()
            .map(|stacked| stacked.changeset.message.trim_end_matches('\n'))
            .collect::<Vec<_>>()
            .join("\n\n")
    });
    made.extra = BTreeMap::new();
    made.file_changes = built(engine, context.tip, &changes, (0, first.id)).await?;
    let mut batch = Batch::with_regions(
        context.caller,
        context.regions.clone(),
        context.regions_version,
    )
    .await?;
    batch.assume_known(context.tip);
    batch.made_now();
    let id = match batch.add(0, context.made(made.to_bytes())).await {
        Ok(id) => id,
        Err(Error::Refused(Refusal::Changeset { why, .. })) => {
            return Ok(Err(Error::Refused(Refusal::Changeset {
                index: 0,
                id: first.id,
                why,
            })));
        }
        Err(error) => return Err(error),
    };
    batch.make_derived().await?;
    Ok(Ok(stack.iter().map(|stacked| (stacked.id, id)).collect()))
}

/// The answer to a land whose workspace is at `version`, not the one it expected: the
/// same answer as the land that moved it from there, if that was a land of the same
/// request; else the lost race.
async fn replay<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    request: &LandRequest,
    head: Option<ChangesetId>,
    version: u64,
) -> Result<Landed, Error> {
    let moved = Error::Moved {
        now: Some(Workspace { head, version }),
    };
    if version < request.expected {
        return Err(moved);
    }
    // The entry of the log after the version expected.
    let prefix = log_prefix(&request.workspace);
    let range = KeyRange::new(
        Bound::Excluded(append_key(&prefix, request.expected)),
        Bound::Included(append_key(&prefix, u64::MAX)),
    );
    let read = engine.meta.scan(range, 1).await.map_err(Error::meta)?;
    let Some((key, entry)) = read.value.into_iter().next() else {
        return Err(moved);
    };
    let next = Move::decode(&key, &entry.value)?;
    if next.cause != Cause::Landed || next.previous != Some(request.expected) {
        return Err(moved);
    }
    let revision = entry.version;
    let log_key = append_key(&ref_log_prefix(&request.onto), revision);
    let read = engine.meta.get(&log_key).await.map_err(Error::meta)?;
    let Some(entry) = read.value else {
        return Err(moved);
    };
    let RefLogEntry::Land(land) = RefLogEntry::decode(&log_key, &entry.value)? else {
        return Err(moved);
    };
    let Some(mine) = land
        .lands
        .iter()
        .find(|one| one.workspace == request.workspace && one.version == request.expected)
    else {
        return Err(moved);
    };
    if mine.squashed != request.squash {
        return Err(moved);
    }
    let Some(now) = crate::refs::reference(engine, &request.onto).await? else {
        return Err(moved);
    };
    Ok(Landed {
        before: Ref {
            head: land.before,
            rules: now.rules.clone(),
            version: land.previous,
        },
        after: Ref {
            head: land.after,
            rules: now.rules,
            version: revision,
        },
        landed: mine.pairs.clone(),
        squashed: mine.squashed,
        workspace: Workspace {
            head: next.after,
            version: revision,
        },
        merged: mine.merged.clone(),
    })
}
