//! Why a call failed: values a caller acts on without reading text.

use std::convert::Infallible;
use std::error::Error as StdError;
use std::fmt;

use urd_derive::{ContentError, DeriveError};
use urd_meta::MetaError;
use urd_store::{RegionId, StoreError};
use urd_types::Hash;
use urd_types::agent::AgentError;
use urd_types::id::{ChangesetId, ConflictId, ContentId, FileChangeListId, TreeId};
use urd_types::object::ObjectError;
use urd_types::path::RepoPath;
use urd_types::shard::{DiffError, ReadError};

use crate::state::StateError;
use crate::{
    AttachmentRefusal, AttestationRefusal, Ref, RefName, SourceId, SourceName, Tag, Workspace,
    WorkspaceName,
};

/// Why a call of [`RepoApi`](crate::RepoApi) failed.
///
/// Each variant is a kind of failure that a caller handles in its own way, and carries
/// what the caller needs to act, as values:
///
/// - [`Refused`](Self::Refused): the call breaks a rule, the caller's fault. It says which
///   item, which changeset of a batch, which path and which rule. Asking again gives the
///   same refusal.
/// - [`Unknown`](Self::Unknown): a read is at a changeset the repository does not know.
/// - [`Moved`](Self::Moved): a creation lost its race. It carries the workspace as it is
///   now. [`RefMoved`](Self::RefMoved) is the same for a ref.
/// - [`Failed`](Self::Failed): a store failed, or is busy: worth a retry, which is always
///   safe (every write can be sent twice).
/// - [`Damaged`](Self::Damaged): something stored is wrong, or missing though it must be
///   there. A retry will not help.
/// - [`Transport`](Self::Transport): the repository is across a network, and the call did
///   not reach it, or its answer did not come back whole. No store failed; an engine in
///   the caller's process never gives it.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Error {
    /// The call breaks a rule; see [`Refusal`].
    Refused(Refusal),
    /// The changeset a read is at is not known to the repository.
    Unknown(ChangesetId),
    /// The workspace is not at the version the creation expected, and its head is not the
    /// last changeset of the batch: another creation moved it first. The changesets of the
    /// batch are known all the same; the head did not move.
    Moved {
        /// The workspace as it is now: `None` if there is no workspace of that name.
        now: Option<Workspace>,
    },
    /// The ref is not as the call expected, and not at the changeset it names: a move found
    /// it at another version, or found none; a making found it made at another changeset or
    /// with other rules. Another call moved it, or made it, first; nothing changed.
    RefMoved {
        /// The ref as it is now: `None` if there is no ref of that name.
        now: Option<Ref>,
    },
    /// A store failed, or is busy: see [`Failure`].
    Failed(Failure),
    /// Something stored is wrong: see [`Damage`]. Boxed, as it is rare and large.
    Damaged(Box<Damage>),
    /// The network between the caller and the repository failed: see [`Transport`].
    Transport(Transport),
}

/// Why a call breaks a rule of the interface.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// More items in one call than a call may hold.
    TooManyItems {
        /// How many the call holds.
        count: usize,
        /// The most it may hold.
        max: usize,
    },
    /// More bytes in one call of [`put_contents`](crate::RepoApi::put_contents) or
    /// [`put_change_lists`](crate::RepoApi::put_change_lists) than a call may hold.
    TooManyBytes {
        /// The bytes of all its items.
        bytes: u64,
        /// The most it may hold.
        max: u64,
    },
    /// Item `index` of a call of [`put_change_lists`](crate::RepoApi::put_change_lists) does
    /// not decode as a node of a list of file changes.
    NotAChangeList {
        /// Its place in the call, from 0.
        index: usize,
        /// Why it does not decode.
        error: ObjectError,
    },
    /// A batch of changesets that holds none.
    EmptyBatch,
    /// Changeset `index` of a batch is refused, and so the batch.
    Changeset {
        /// Its place in the batch, from 0.
        index: usize,
        /// Its id: the hash of its bytes, whether they decode or not.
        id: ChangesetId,
        /// Why it is refused. Boxed, as it is large.
        why: Box<ChangesetRefusal>,
    },
    /// A page asked with a limit of 0: a page holds at least one item.
    ZeroLimit,
    /// A tree the repository holds no object of, to list
    /// ([`list_tree`](crate::RepoApi::list_tree)): only a listing names a tree.
    UnknownTree {
        /// The tree asked for.
        tree: TreeId,
    },
    /// A call in the namespace of a region the repository does not have: no folder of it is
    /// protected by that region.
    UnknownRegion {
        /// The region asked for.
        region: RegionId,
    },
    /// The rest of a page of history would name more changesets on a side than a range may
    /// ([`MAX_RANGE`](crate::MAX_RANGE)): the history is too wide there to be read in pages.
    TooWide {
        /// The changesets the rest would start from.
        include: usize,
        /// The changesets the rest would stop at.
        exclude: usize,
        /// The most a side may name.
        max: usize,
    },
    /// A ref or a tag at a changeset the repository does not know: changesets are made
    /// known first.
    UnknownChangeset(ChangesetId),
    /// A ref whose name would be a directory of another ref's, or the other way round
    /// (`a` and `a/b`): the other is there.
    RefClash {
        /// The name of the ref to make.
        name: RefName,
        /// The ref there.
        other: RefName,
    },
    /// A tag whose name would be a directory of another tag's, or the other way round: the
    /// other is there.
    TagClash {
        /// The name of the tag to make.
        name: RefName,
        /// The tag there.
        other: RefName,
    },
    /// A move of a ref that moves only forward, to a changeset that does not descend from
    /// its head.
    NotForward {
        /// The ref.
        name: RefName,
        /// Its head.
        head: ChangesetId,
        /// The changeset it was to move to.
        to: ChangesetId,
    },
    /// A ref made or moved to a changeset whose tree holds conflicts, or one of whose
    /// ancestors' trees does: a ref would take it, and conflicts live in workspaces alone.
    Conflicted {
        /// The changeset whose tree holds them: the one given, or its nearest such ancestor.
        changeset: ChangesetId,
        /// The paths of the conflicts of its tree, in order.
        paths: Vec<RepoPath>,
    },
    /// A tag made already, with another value: a tag is never moved.
    TagExists {
        /// The tag.
        name: RefName,
        /// What it is. Boxed, as it is large.
        there: Box<Tag>,
    },
    /// A tag whose value would be larger than the largest value of the metadata store.
    TagTooLarge {
        /// The length of its value, in bytes.
        len: usize,
        /// The most a value may be.
        max: usize,
    },
    /// A source declared already, with the hash of another configuration: an import
    /// resumed with another configuration would fork its history.
    SourceDeclared {
        /// The source.
        source: SourceName,
        /// The hash it was declared with.
        recorded: Hash,
    },
    /// Entries of a map of a source that is not declared: a source is declared first.
    Undeclared {
        /// The source.
        source: SourceName,
    },
    /// Entry `index` of a write of a map names a changeset the repository does not know:
    /// an entry is written after its changeset is known.
    MapUnknown {
        /// Its place in the call, from 0.
        index: usize,
        /// Its id.
        id: SourceId,
        /// The changeset it names.
        changeset: ChangesetId,
    },
    /// Entry `index` of a write of a map gives an id another changeset than the one it is
    /// mapped to, by the map or earlier in the call: an entry is set once.
    MapConflict {
        /// Its place in the call, from 0.
        index: usize,
        /// Its id.
        id: SourceId,
        /// The changeset the id is mapped to.
        mapped: ChangesetId,
        /// The changeset the entry gives it.
        given: ChangesetId,
    },
    /// A workspace made where there is one of that name already.
    WorkspaceExists {
        /// The workspace.
        name: WorkspaceName,
        /// Its owner, if it has one.
        owner: Option<String>,
    },
    /// A version that the log of a workspace does not hold.
    NoSuchVersion {
        /// The workspace.
        name: WorkspaceName,
        /// The version asked for.
        version: u64,
    },
    /// A write of a workspace by another than its owner, whose token does not administer
    /// the repository either: a server's refusal, which an engine in the caller's process
    /// never gives.
    NotOwner {
        /// The workspace.
        name: WorkspaceName,
        /// Its owner, if the server named it: a workspace of no owner is written by any
        /// token that writes.
        owner: Option<String>,
    },
    /// A call on a workspace that was dropped: deleted, or its expiry passed. Its bubble is
    /// in the trash, and an undeletion brings it back, until a sweep removes it.
    WorkspaceDropped {
        /// The workspace, if the refusal names it: an object read in a bubble in the trash
        /// does not.
        name: Option<WorkspaceName>,
        /// Whether its objects are gone for good: removed from the trash, or too long in it
        /// to be brought back.
        removed: bool,
    },
    /// A workspace made for a user whose name is longer than the keys of the metadata store
    /// hold.
    OwnerTooLong {
        /// The length of the name, in bytes.
        len: usize,
        /// The most it may be.
        max: usize,
    },
    /// A read in the namespace of a region by a user who does not read it, or does not read
    /// a region whose folder holds its folder: nested regions are read by who reads them
    /// all. An engine checks it only for a caller ([`Engine::checked_for`]).
    ///
    /// [`Engine::checked_for`]: crate::Engine::checked_for
    NotReader {
        /// The region the user does not read: the outermost, if there are several.
        region: RegionId,
    },
    /// A put in the namespace of a region by a user who does not write it, or does not
    /// write a region whose folder holds its folder.
    NotWriter {
        /// The region the user does not write: the outermost, if there are several.
        region: RegionId,
    },
    /// A change of the regions that breaks a rule of regions.
    Region {
        /// The region to change.
        region: RegionId,
        /// Which rule.
        why: RegionRefusal,
    },
    /// The repository changed under the call each time it tried: the regions, while
    /// changesets were made known against them, or the changesets known, while a region's
    /// history was scanned. Nothing was written that the regions refuse, and the call may be
    /// sent again.
    ChangedDuringCall,
    /// A call on attestations that breaks a rule of attestations.
    Attestation(AttestationRefusal),
    /// A land that breaks a rule of lands: see [`LandRefusal`](crate::LandRefusal). Boxed,
    /// as it may name many paths.
    Land(Box<crate::LandRefusal>),
    /// A revert or a graft against a parent that the changeset does not have: its parents
    /// are counted from 1.
    NoSuchParent {
        /// The changeset.
        changeset: ChangesetId,
        /// The parent asked for.
        parent: u32,
        /// How many parents it has.
        parents: u32,
    },
    /// A graft of a merge that names no parent: which parent's side its changes are taken
    /// against is the caller's choice.
    MergeNeedsParent {
        /// The merge.
        changeset: ChangesetId,
        /// How many parents it has.
        parents: u32,
    },
    /// A copy of a path that is not a file of the parent of the changeset to make.
    CopyFromMissing {
        /// The path the copy writes.
        path: RepoPath,
        /// The path it copies.
        from: RepoPath,
    },
    /// Files that a revert or a graft merges, and that the merge does not settle: nothing
    /// was made.
    Conflicts {
        /// The files, in the order of paths: at most
        /// [`MAX_CONFLICTS`](crate::MAX_CONFLICTS).
        conflicts: Vec<MergeConflict>,
        /// Whether more follow the last.
        more: bool,
    },
    /// A call on attachments that breaks a rule of attachments.
    Attachment(AttachmentRefusal),
    /// Rules of a ref that break a bound, or a move of a ref its rules keep for lands.
    RefRules(RefRulesRefusal),
    /// An amend that breaks a rule of amends: see [`AmendRefusal`]. Boxed, as it may name
    /// many paths.
    Amend(Box<AmendRefusal>),
    /// A sync that breaks a rule of syncs: see [`SyncRefusal`]. Boxed, as it may name many
    /// paths.
    Sync(Box<SyncRefusal>),
}

/// Why an amend is refused ([`RepoApi::amend`](crate::RepoApi::amend)). Nothing moved.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AmendRefusal {
    /// The changeset is not of the workspace's stack: in the ref already, whose history is
    /// not amended, or not on the workspace's first-parent chain at all.
    NotInStack {
        /// The changeset.
        changeset: ChangesetId,
    },
    /// Changesets above the one amended change paths that its new version changed too, and
    /// the merge does not settle them.
    Conflicts {
        /// The first changeset above, in the order of the stack, that changes one of them.
        above: ChangesetId,
        /// The paths, each once, in their order; each names the changesets above that
        /// change it, newest first, as [`Conflict::landed`](crate::Conflict::landed).
        conflicts: Vec<crate::Conflict>,
    },
    /// A changeset of the stack has more than one parent: a stack is rebased one first
    /// parent at a time.
    StackHasMerge {
        /// The changeset.
        id: ChangesetId,
    },
    /// A changeset of the stack is a snapshot of a working copy.
    Snapshot {
        /// The changeset.
        id: ChangesetId,
    },
    /// The changeset is further below the head than an amend reaches
    /// ([`MAX_STACK`](crate::MAX_STACK) changesets, it with those above).
    StackTooLong {
        /// How many changesets the chain holds, at least.
        len: usize,
        /// The most an amend takes.
        max: usize,
    },
    /// The repository does not amend: an implementation of the interface that keeps no
    /// stacks of its own.
    Unsupported,
}

impl fmt::Display for AmendRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInStack { changeset } => write!(
                f,
                "changeset {changeset} is not of the workspace's stack: what a ref holds is not \
                 amended"
            ),
            Self::Conflicts { above, conflicts } => {
                write!(f, "changeset {above} above it changes ")?;
                for (n, conflict) in conflicts.iter().enumerate() {
                    if n > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "`{}` ({})", conflict.path, conflict.kind)?;
                }
                f.write_str(" too, and the merge does not settle it")
            }
            Self::StackHasMerge { id } => write!(
                f,
                "changeset {id} of the stack has more than one parent: a stack is rebased one \
                 first parent at a time"
            ),
            Self::Snapshot { id } => write!(f, "changeset {id} of the stack is a snapshot"),
            Self::StackTooLong { len, max } => write!(
                f,
                "the changeset is {len} changesets or more below the head, with those above, \
                 and an amend reaches at most {max}"
            ),
            Self::Unsupported => f.write_str("the repository does not amend"),
        }
    }
}

impl StdError for AmendRefusal {}

/// Why a sync is refused ([`RepoApi::sync`](crate::RepoApi::sync)). Nothing moved.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SyncRefusal {
    /// A changeset of the stack has more than one parent: a stack is rebased one first
    /// parent at a time.
    StackHasMerge {
        /// The changeset.
        id: ChangesetId,
    },
    /// A changeset of the stack is a snapshot of a working copy.
    Snapshot {
        /// The changeset.
        id: ChangesetId,
    },
    /// The stack holds more changesets than a sync rebases
    /// ([`MAX_STACK`](crate::MAX_STACK)).
    StackTooLong {
        /// How many changesets the stack holds, at least.
        len: usize,
        /// The most a sync takes.
        max: usize,
    },
    /// Paths of the stack clash with the new base in a way no conflict holds: a file on one
    /// side where the other has a directory, or a copy from a file the new base removed.
    /// Each names the changesets of the new base that touched it, newest first.
    Clashes {
        /// The paths, each once, in their order.
        conflicts: Vec<crate::Conflict>,
    },
    /// The repository does not sync: an implementation of the interface that keeps no
    /// stacks of its own.
    Unsupported,
}

impl fmt::Display for SyncRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StackHasMerge { id } => write!(
                f,
                "changeset {id} of the stack has more than one parent: a stack is rebased one \
                 first parent at a time"
            ),
            Self::Snapshot { id } => write!(f, "changeset {id} of the stack is a snapshot"),
            Self::StackTooLong { len, max } => write!(
                f,
                "the stack holds {len} changesets or more, and a sync rebases at most {max}"
            ),
            Self::Clashes { conflicts } => {
                f.write_str("the stack clashes with the new base where no conflict holds it: ")?;
                for (n, conflict) in conflicts.iter().enumerate() {
                    if n > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "`{}` ({})", conflict.path, conflict.kind)?;
                }
                Ok(())
            }
            Self::Unsupported => f.write_str("the repository does not sync"),
        }
    }
}

impl StdError for SyncRefusal {}

/// Why rules of a ref, or a move of a ref, are refused
/// ([`RepoApi::set_ref_rules`](crate::RepoApi::set_ref_rules),
/// [`RepoApi::make_ref`](crate::RepoApi::make_ref),
/// [`RepoApi::move_ref`](crate::RepoApi::move_ref)).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RefRulesRefusal {
    /// The implementation keeps no rules of lands: the default of
    /// [`set_ref_rules`](crate::RepoApi::set_ref_rules).
    NotKept,
    /// A rule of approvals that asks for none, or for more than
    /// [`MAX_APPROVALS`](crate::MAX_APPROVALS).
    Approvals {
        /// How many it asks for.
        count: u32,
        /// The most it may.
        max: u32,
    },
    /// A rule of approvals with more path prefixes than
    /// [`MAX_APPROVAL_PATHS`](crate::MAX_APPROVAL_PATHS).
    TooManyPaths {
        /// How many it names.
        count: usize,
        /// The most it may.
        max: usize,
    },
    /// A move of a ref that has rules of lands
    /// ([`RefRules::has_land_rules`](crate::RefRules::has_land_rules)): it moves only by a
    /// land, which checks them.
    LandsOnly {
        /// The ref.
        name: RefName,
    },
    /// A rule of a tested tree that names no user whose attestations count
    /// ([`Tested::by`](crate::Tested::by)).
    NoTesters,
    /// A rule that names more users than [`MAX_RULE_USERS`](crate::MAX_RULE_USERS).
    TooManyUsers {
        /// How many it names, each once.
        count: usize,
        /// The most it may.
        max: usize,
    },
    /// A rule that names a user whose name breaks the rules of a user (see
    /// [`is_user_name`](crate::is_user_name)).
    BadUser {
        /// The name.
        user: String,
    },
    /// A rule of who approves ([`Approvals::by`](crate::Approvals::by)) with two entries
    /// for one user, or two for everyone.
    TwiceInApproveBy {
        /// The user: none for everyone.
        user: Option<String>,
    },
    /// An entry of a rule of who approves with more models than
    /// [`MAX_RULE_MODELS`](crate::MAX_RULE_MODELS).
    TooManyModels {
        /// How many it names, each once.
        count: usize,
        /// The most it may.
        max: usize,
    },
    /// An entry of a rule of who approves that takes the person's approvals alone, and names
    /// models, which only an agent's have.
    ModelsForPerson {
        /// The user: none for everyone.
        user: Option<String>,
    },
}

impl fmt::Display for RefRulesRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotKept => f.write_str("the repository keeps no rules of lands"),
            Self::Approvals { count, max } => write!(
                f,
                "a rule of approvals asks for {count}, and asks for 1 to {max}"
            ),
            Self::TooManyPaths { count, max } => write!(
                f,
                "a rule of approvals names {count} paths, more than {max}"
            ),
            Self::LandsOnly { name } => write!(
                f,
                "the ref {name} has rules of lands, and moves only by a land, which checks them"
            ),
            Self::NoTesters => f.write_str(
                "a rule of a tested tree names no user whose attestations of the tree count",
            ),
            Self::TooManyUsers { count, max } => {
                write!(f, "a rule names {count} users, more than {max}")
            }
            Self::BadUser { user } => write!(
                f,
                "a rule names the user {user:?}, which breaks the rules of a user: 1 to 255 \
                 bytes, no comma, no control character"
            ),
            Self::TwiceInApproveBy { user } => write!(
                f,
                "a rule of who approves says twice who approves for {}",
                for_whom(user.as_deref())
            ),
            Self::TooManyModels { count, max } => write!(
                f,
                "a rule of who approves names {count} models for one entry, more than {max}"
            ),
            Self::ModelsForPerson { user } => write!(
                f,
                "a rule of who approves takes the person's approvals alone for {}, and names \
                 models, which only an agent's have",
                for_whom(user.as_deref())
            ),
        }
    }
}

impl StdError for RefRulesRefusal {}

/// `user`, or everyone, for a message about an entry of a rule of who approves.
fn for_whom(user: Option<&str>) -> String {
    user.map_or_else(|| "everyone".to_owned(), |user| format!("{user:?}"))
}

/// A file that a revert or a graft does not settle.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MergeConflict {
    /// Its path.
    pub path: RepoPath,
    /// How the sides disagree.
    pub kind: MergeConflictKind,
}

/// How the two sides of a file disagree, where a revert or a graft does not settle it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MergeConflictKind {
    /// Both sides changed lines of the file, and the merge does not settle them.
    Content,
    /// Both sides changed a file that is not text, or that the repository's rules merge
    /// whole.
    Binary,
    /// A version of the file has more lines than a repository merges
    /// ([`MAX_MERGE_LINES`](crate::MAX_MERGE_LINES)).
    TooLarge,
    /// One side removed the file, and the other changed it.
    Removed,
    /// The sides made the file of different kinds: regular, executable, a link.
    Kind,
    /// One side has a directory where the other has the file, or a file where the other
    /// writes below it.
    Directory,
}

impl MergeConflictKind {
    /// The kind's word, as documents write it: `content`, `binary`, `too-large`, `removed`,
    /// `kind` or `directory`.
    pub fn word(self) -> &'static str {
        match self {
            Self::Content => "content",
            Self::Binary => "binary",
            Self::TooLarge => "too-large",
            Self::Removed => "removed",
            Self::Kind => "kind",
            Self::Directory => "directory",
        }
    }

    /// The kind whose word is `word`.
    pub fn from_word(word: &str) -> Option<Self> {
        [
            Self::Content,
            Self::Binary,
            Self::TooLarge,
            Self::Removed,
            Self::Kind,
            Self::Directory,
        ]
        .into_iter()
        .find(|kind| kind.word() == word)
    }
}

/// Why a change of the regions is refused
/// ([`RepoApi::set_region`](crate::RepoApi::set_region)).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RegionRefusal {
    /// Its folder is the folder of another region: a folder has one region.
    FolderTaken {
        /// The region over the folder.
        other: RegionId,
    },
    /// Its folder has a file in the tree of a changeset the repository knows, and the
    /// repository copies no history into a region: what a server of an earlier version
    /// says. A repository now copies the history of such a folder into the region.
    FolderInHistory {
        /// A changeset whose tree has a file in the folder.
        changeset: ChangesetId,
    },
    /// Another folder for a region that exists: a region keeps its folder.
    FolderFixed {
        /// The folder of the region.
        folder: RepoPath,
    },
    /// A user whose name breaks the rules of a user of a region (see
    /// [`is_user_name`](crate::is_user_name)).
    BadUser {
        /// The name.
        user: String,
    },
    /// The regions would be larger than a value of the metadata store holds.
    TooLarge {
        /// Their length, in bytes.
        len: usize,
        /// The most they may be.
        max: usize,
    },
}

/// Why a changeset of a batch is refused. The checks run in the order of the variants
/// (after [`TooLong`](Self::TooLong) and [`Undecodable`](Self::Undecodable), the parents,
/// then the list of changes, then each changed path in order), and the first that fails
/// is the one given.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChangesetRefusal {
    /// Its bytes are more than an object may be.
    TooLong {
        /// Their length.
        len: usize,
    },
    /// Its bytes do not decode as a changeset (see
    /// [`Changeset`](urd_types::changeset::Changeset), which checks canonical bytes,
    /// distinct parents, the rules of paths and that a copy names a parent).
    Undecodable(ObjectError),
    /// A parent that the repository does not know, and that does not come earlier in the
    /// batch.
    UnknownParent(ChangesetId),
    /// It is a snapshot, which no repository holds yet.
    Snapshot,
    /// A node of its sharded list of file changes is not in the repository: the nodes are
    /// put first.
    MissingNode(FileChangeListId),
    /// Its sharded list of file changes is not whole and right: its nodes do not fit
    /// together as a build would lay them out, or its changes break a rule of changesets
    /// across two nodes. The error of the reader says which node and what.
    ChangeList(ReadError),
    /// A file of `path` whose contents are not in the repository: contents are put first.
    MissingContent {
        /// The path changed.
        path: RepoPath,
        /// The contents it names.
        content: ContentId,
    },
    /// A file of `path` whose stated size is not the length of its contents.
    WrongSize {
        /// The path changed.
        path: RepoPath,
        /// The contents it names.
        content: ContentId,
        /// The size the changeset states.
        stated: u64,
        /// The length of the contents.
        actual: u64,
    },
    /// The file at `path` is copied from `from` in `parent`, where `from` is not a file.
    CopySource {
        /// The path changed.
        path: RepoPath,
        /// The path it says it was copied from.
        from: RepoPath,
        /// The parent it says it was copied from.
        parent: ChangesetId,
    },
    /// Its changes do not apply to the tree of its first parent, by the rules of the tree
    /// of a changeset (see [`urd_derive`]).
    Tree(urd_derive::Refusal),
    /// It changes `path`, and its maker does not write `region`, which holds the path, or
    /// whose folder the path holds (a file written at a directory replaces what is in it).
    /// An engine checks it only for a caller ([`Engine::checked_for`]).
    ///
    /// [`Engine::checked_for`]: crate::Engine::checked_for
    NotWriter {
        /// The path changed.
        path: RepoPath,
        /// A region the maker does not write: the outermost, if there are several.
        region: RegionId,
    },
    /// It holds a conflict at `path`, which only a changeset of a workspace may: one made
    /// for a ref, or for no workspace, is refused.
    Conflicted {
        /// The path of the conflict.
        path: RepoPath,
    },
    /// It holds a conflict at `path` whose object is not in the namespace of the path:
    /// the repository makes conflicts, and keeps them where it keeps the path's contents.
    MissingConflict {
        /// The path of the conflict.
        path: RepoPath,
        /// The conflict it names.
        conflict: ConflictId,
    },
    /// Its provenance names a model, and the model, the session or the agent is not what an
    /// agent may give (see [`urd_types::agent`]): the error names the part. A provenance
    /// that names no model is not checked.
    BadProvenance(AgentError),
}

/// A store that failed or is busy. The call may or may not have happened in part (see
/// the rules of [`RepoApi`](crate::RepoApi)); doing it again is safe.
#[derive(Clone, Debug)]
pub enum Failure {
    /// The store of objects failed.
    Objects(StoreError),
    /// The metadata store failed.
    Meta(MetaError),
}

/// Something stored is wrong, or missing though the rules say it is there. A retry will
/// not help.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Damage {
    /// A value of the engine's state does not decode.
    State(StateError),
    /// A derived value, or something it names, is missing or wrong; or a known changeset
    /// lacks its object or one of its derived values.
    Derived(DeriveError),
    /// A stored tree lacks a node, or holds a wrong one.
    Tree {
        /// The root of the directory whose layout is wrong.
        root: TreeId,
        /// What the reader found.
        error: ReadError,
    },
    /// A stored list of file changes lacks a node, or holds a wrong one, though it was
    /// checked whole when its changeset was created.
    ChangeList {
        /// The top node of the list.
        top: FileChangeListId,
        /// What the reader found.
        error: ReadError,
    },
    /// A record of a content, its info or the alias of its git blob id, does not decode, or
    /// contradicts the bytes of the content; or the store gave a content's id other bytes;
    /// [`ContentError`] says which.
    Content(ContentError),
    /// The store of objects gave what it can't hold: an object of another type under an
    /// id, an object that does not decode, or a refusal of what the engine checked first.
    Objects(StoreError),
    /// The metadata store refused a transaction of the engine, or found its file damaged.
    Meta(MetaError),
    /// A key of the index of changesets is not the prefix of the index followed by the 32
    /// bytes of an id.
    IndexKey {
        /// The key.
        key: Vec<u8>,
    },
    /// A key of a ref, a tag or a workspace whose name is not a name ([`RefName`],
    /// [`WorkspaceName`]).
    NameKey {
        /// The key.
        key: Vec<u8>,
    },
    /// A key that says refs or tags are named below a directory, with none below it.
    Directory {
        /// The key.
        key: Vec<u8>,
    },
    /// A key of the map of a source whose id is not an id of a source ([`SourceId`]):
    /// longer than one can be.
    MapKey {
        /// The key.
        key: Vec<u8>,
    },
    /// An entry of the log of a workspace that the workspace, or the entry after it, names
    /// as the version before, and that is not there; or a key of a log that is not its
    /// prefix and a version.
    LogEntry {
        /// The key.
        key: Vec<u8>,
    },
    /// A comparison of two trees found a node missing or wrong on one side, or a file whose
    /// path is longer than a path can be.
    Diff {
        /// The tree compared from: `None` for the tree of no file.
        before: Option<TreeId>,
        /// The tree compared to.
        after: Option<TreeId>,
        /// What the comparison found: the side, and the node at fault.
        error: DiffError<Infallible>,
    },
}

/// A call to a repository across a network that did not reach it, or whose answer did not
/// come back whole: what a client of a server gives where an engine would answer. No store
/// failed, and nothing says whether the call happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transport {
    /// What failed.
    pub kind: TransportKind,
    /// What the network, or the server, said: for a person, not to act on.
    pub detail: String,
}

/// What failed between a client and a server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TransportKind {
    /// No connection could be made: nothing listens, the host is unknown or unreachable.
    /// The call did not happen.
    Unreachable,
    /// The connection broke during the call: reset, closed, or the server went away. The
    /// call may or may not have happened.
    Broken,
    /// No answer came in time. The call may or may not have happened.
    TimedOut,
    /// The answer is not one the call can have: bytes that do not decode, a value of the
    /// wrong shape, an error the call can't give. A server of another version, or not a
    /// repository's server at all.
    Malformed,
    /// The server has no repository of the name asked for.
    NoRepository,
    /// The server refused the call before a repository saw it, for a reason of its own: a
    /// request it could not read, a protocol it does not speak, a failure of the server
    /// itself. The detail gives the server's code and words.
    Rejected,
    /// The server takes no call without a good token, and the call had none: no token, one
    /// that does not read, one of another server, an expired or revoked one. The call did
    /// not happen; another token is needed.
    Unauthenticated,
    /// The call's token is good, and does not allow the call: a write with a token that
    /// reads, a call of another repository. The call did not happen.
    Denied,
}

/// Why [`Engine::init`](crate::Engine::init) or [`Engine::open`](crate::Engine::open)
/// failed.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum OpenError {
    /// The metadata store holds no state of the engine: the repository was not made, or
    /// its making stopped before the engine's. [`Engine::init`](crate::Engine::init) makes
    /// it.
    NotInitialised,
    /// The metadata store holds the state of another format of the engine: a later
    /// version made it. Nothing is changed.
    UnknownFormat {
        /// The value of [`FORMAT_KEY`](crate::state::FORMAT_KEY).
        found: Vec<u8>,
    },
    /// The metadata store failed.
    Failed(MetaError),
}

impl Error {
    /// Whether the error says a store failed or is busy, or that the network failed on the
    /// way, and the call is worth a retry.
    pub fn is_retry(&self) -> bool {
        match self {
            Self::Failed(_) => true,
            Self::Transport(transport) => transport.kind.is_retry(),
            _ => false,
        }
    }

    /// The damage `damage`.
    pub(crate) fn damaged(damage: Damage) -> Self {
        Self::Damaged(Box::new(damage))
    }

    /// A failure of the store of objects: a failure proper, or damage; a write in a bubble
    /// in the trash, the workspace's drop.
    pub(crate) fn objects(error: StoreError) -> Self {
        match error {
            StoreError::Failed(_) => Self::Failed(Failure::Objects(error)),
            StoreError::InTrash { .. } => Self::Refused(Refusal::WorkspaceDropped {
                name: None,
                removed: false,
            }),
            StoreError::BeingRemoved { .. } => Self::Refused(Refusal::WorkspaceDropped {
                name: None,
                removed: true,
            }),
            _ => Self::damaged(Damage::Objects(error)),
        }
    }

    /// A failure of the metadata store: a failure proper, or damage.
    pub(crate) fn meta(error: MetaError) -> Self {
        match error {
            MetaError::Invalid(_) | MetaError::Corrupt(_) | MetaError::RevisionExhausted => {
                Self::damaged(Damage::Meta(error))
            }
            _ => Self::Failed(Failure::Meta(error)),
        }
    }

    /// A failure of a read or a write of the records of contents: the store's failure, or
    /// damage.
    pub(crate) fn content(error: ContentError) -> Self {
        match error {
            ContentError::Store(error) => Self::objects(error),
            error => Self::damaged(Damage::Content(error)),
        }
    }

    /// A failure of a derivation, other than a refusal of the changeset: the store's
    /// failure, or damage.
    pub(crate) fn derive(error: DeriveError) -> Self {
        match error {
            DeriveError::Store(error) => Self::objects(error),
            error => Self::damaged(Damage::Derived(error)),
        }
    }
}

impl From<StateError> for Error {
    fn from(error: StateError) -> Self {
        Self::damaged(Damage::State(error))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(refusal) => write!(f, "refused: {refusal}"),
            Self::Unknown(id) => write!(f, "changeset {id} is not known"),
            Self::Moved { now: None } => f.write_str(
                "the workspace is not at the version expected: there is no such workspace",
            ),
            Self::Moved {
                now:
                    Some(Workspace {
                        head: None,
                        version,
                    }),
            } => write!(
                f,
                "the workspace is not at the version expected: it is at version {version}, \
                 with no head"
            ),
            Self::Moved {
                now:
                    Some(Workspace {
                        head: Some(head),
                        version,
                    }),
            } => write!(
                f,
                "the workspace is not at the version expected: it is at version {version}, \
                 at {head}"
            ),
            Self::RefMoved { now: None } => {
                f.write_str("the ref is not as expected: there is no such ref")
            }
            Self::RefMoved { now: Some(now) } => write!(
                f,
                "the ref is not as expected: it is at version {}, at {}, moving {}",
                now.version,
                now.head,
                match now.rules.moves {
                    crate::Moves::Forward => "only forward",
                    crate::Moves::Anywhere => "anywhere",
                }
            ),
            Self::Failed(failure) => failure.fmt(f),
            Self::Damaged(damage) => write!(f, "the repository is damaged: {damage}"),
            Self::Transport(transport) => transport.fmt(f),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Refused(refusal) => Some(refusal),
            Self::Failed(failure) => Some(failure),
            Self::Damaged(damage) => Some(&**damage),
            Self::Transport(transport) => Some(transport),
            Self::Unknown(_) | Self::Moved { .. } | Self::RefMoved { .. } => None,
        }
    }
}

/// Writes `paths`, each between backquotes, separated by commas.
fn write_paths(f: &mut fmt::Formatter<'_>, paths: &[RepoPath]) -> fmt::Result {
    for (n, path) in paths.iter().enumerate() {
        if n > 0 {
            f.write_str(", ")?;
        }
        write!(f, "`{path}`")?;
    }
    Ok(())
}

impl fmt::Display for Refusal {
    #[allow(clippy::too_many_lines, reason = "one refusal after another")]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyItems { count, max } => {
                write!(f, "{count} items in one call, more than {max}")
            }
            Self::TooManyBytes { bytes, max } => {
                write!(f, "{bytes} bytes in one call, more than {max}")
            }
            Self::NotAChangeList { index, error } => write!(
                f,
                "item {index} is not a node of a list of file changes: {error}"
            ),
            Self::EmptyBatch => f.write_str("a batch of no changesets"),
            Self::Changeset { index, id, why } => {
                write!(f, "changeset {index} of the batch, {id}: {why}")
            }
            Self::ZeroLimit => f.write_str("a limit of 0: a page holds at least one item"),
            Self::UnknownTree { tree } => write!(f, "no tree {tree} to list"),
            Self::UnknownRegion { region } => {
                write!(f, "no region {region} in the repository")
            }
            Self::TooWide {
                include,
                exclude,
                max,
            } => write!(
                f,
                "the rest of the history is too wide to page: {include} changesets to start \
                 from and {exclude} to stop at, more than {max} on one side"
            ),
            Self::UnknownChangeset(id) => write!(f, "changeset {id} is not known"),
            Self::RefClash { name, other } => write!(
                f,
                "the ref {name} can't be made beside the ref {other}: one name would be a \
                 directory of the other"
            ),
            Self::TagClash { name, other } => write!(
                f,
                "the tag {name} can't be made beside the tag {other}: one name would be a \
                 directory of the other"
            ),
            Self::NotForward { name, head, to } => write!(
                f,
                "the ref {name} moves only forward, and {to} does not descend from its head, \
                 {head}"
            ),
            Self::Conflicted { changeset, paths } => {
                write!(
                    f,
                    "the tree of {changeset} holds conflicts, which no ref takes: "
                )?;
                write_paths(f, paths)
            }
            Self::TagExists { name, there } => write!(
                f,
                "the tag {name} is there already, at {}{}",
                there.changeset,
                if there.annotation.is_some() {
                    ", annotated"
                } else {
                    ""
                }
            ),
            Self::TagTooLarge { len, max } => {
                write!(f, "a tag of {len} bytes, more than {max}")
            }
            Self::SourceDeclared { source, recorded } => write!(
                f,
                "the source {source} is declared with another configuration, whose hash is \
                 {recorded}"
            ),
            Self::Undeclared { source } => write!(f, "the source {source} is not declared"),
            Self::MapUnknown {
                index,
                id,
                changeset,
            } => write!(
                f,
                "entry {index}, of {id}, names changeset {changeset}, which is not known"
            ),
            Self::MapConflict {
                index,
                id,
                mapped,
                given,
            } => write!(
                f,
                "entry {index} maps {id} to {given}, and it is mapped to {mapped}"
            ),
            Self::WorkspaceExists { .. }
            | Self::NoSuchVersion { .. }
            | Self::NotOwner { .. }
            | Self::WorkspaceDropped { .. }
            | Self::OwnerTooLong { .. } => workspace_text(self, f),
            Self::NotReader { region } => write!(
                f,
                "the contents of region {region} are read only by its readers, and you are \
                 not one"
            ),
            Self::NotWriter { region } => write!(
                f,
                "the contents of region {region} are written only by its writers, and you are \
                 not one"
            ),
            Self::Region { region, why } => write!(f, "region {region}: {why}"),
            Self::ChangedDuringCall => f.write_str(
                "the repository changed while the call ran, each time it tried: send it again",
            ),
            Self::Attestation(why) => write!(f, "attestation: {why}"),
            Self::Land(why) => write!(f, "{why}"),
            Self::NoSuchParent { .. }
            | Self::MergeNeedsParent { .. }
            | Self::CopyFromMissing { .. }
            | Self::Conflicts { .. } => made_text(self, f),
            Self::Attachment(why) => write!(f, "attachment: {why}"),
            Self::RefRules(why) => write!(f, "{why}"),
            Self::Amend(why) => write!(f, "amend: {why}"),
            Self::Sync(why) => write!(f, "sync: {why}"),
        }
    }
}

impl fmt::Display for RegionRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FolderTaken { other } => {
                write!(f, "its folder is the folder of region {other}")
            }
            Self::FolderInHistory { changeset } => write!(
                f,
                "its folder has files in history (in changeset {changeset}), and a region is \
                 declared over a folder with none"
            ),
            Self::FolderFixed { folder } => write!(
                f,
                "its folder is `{folder}`, and a region keeps its folder: remove it and make \
                 another"
            ),
            Self::BadUser { user } => write!(
                f,
                "{user:?} can't be a user of a region: a name is 1 to {} bytes, with no comma \
                 and no control character",
                crate::MAX_USER_LEN
            ),
            Self::TooLarge { len, max } => {
                write!(f, "the regions would take {len} bytes, more than {max}")
            }
        }
    }
}

impl StdError for RegionRefusal {}

impl StdError for Refusal {}

/// The text of a refusal of a changeset the repository makes.
fn made_text(refusal: &Refusal, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match refusal {
        Refusal::NoSuchParent {
            changeset,
            parent,
            parents,
        } => write!(
            f,
            "changeset {changeset} has {parents} parents, counted from 1: no parent {parent}"
        ),
        Refusal::MergeNeedsParent { changeset, parents } => write!(
            f,
            "changeset {changeset} is a merge of {parents} parents: name the parent whose \
             side its changes are taken against"
        ),
        Refusal::CopyFromMissing { path, from } => write!(
            f,
            "`{path}` is copied from `{from}`, which is not a file of the parent"
        ),
        Refusal::Conflicts { conflicts, more } => {
            write!(f, "the merge does not settle ")?;
            for (index, conflict) in conflicts.iter().enumerate() {
                if index > 0 {
                    f.write_str(", ")?;
                }
                write!(f, "`{}` ({})", conflict.path, conflict.kind.word())?;
            }
            if *more {
                f.write_str(", and more")?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The text of a refusal of a call on a workspace.
fn workspace_text(refusal: &Refusal, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match refusal {
        Refusal::WorkspaceExists { name, owner } => {
            write!(
                f,
                "the workspace {name} exists already{}",
                whose(owner.as_ref(), ", ")
            )
        }
        Refusal::NoSuchVersion { name, version } => {
            write!(
                f,
                "the log of the workspace {name} has no version {version}"
            )
        }
        Refusal::NotOwner { name, owner } => write!(
            f,
            "the workspace {name} is {}: only its owner, or a token that administers the \
             repository, writes it",
            match owner {
                Some(_) => whose(owner.as_ref(), ""),
                None => "another's".to_owned(),
            }
        ),
        Refusal::OwnerTooLong { len, max } => {
            write!(f, "a workspace's owner of {len} bytes, more than {max}")
        }
        Refusal::WorkspaceDropped { name, removed } => {
            match name {
                Some(name) => write!(f, "the workspace {name} was dropped")?,
                None => f.write_str("the workspace was dropped")?,
            }
            if *removed {
                f.write_str(", and its objects are gone from the trash")
            } else {
                f.write_str(": `urd ws undelete` brings it back while it is in the trash")
            }
        }
        _ => Ok(()),
    }
}

/// `owner`'s, after `before`, for a message that names a workspace's owner; nothing if
/// there is none.
fn whose(owner: Option<&String>, before: &str) -> String {
    owner.map_or_else(String::new, |user| format!("{before}{user}'s"))
}

impl fmt::Display for ChangesetRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong { len } => write!(
                f,
                "{len} bytes, more than an object may be, {}",
                urd_types::frame::MAX_PAYLOAD_LEN
            ),
            Self::Undecodable(error) => write!(f, "it does not decode: {error}"),
            Self::UnknownParent(parent) => write!(f, "its parent {parent} is not known"),
            Self::Snapshot => f.write_str("it is a snapshot, which a repository can't hold yet"),
            Self::MissingNode(node) => {
                write!(f, "node {node} of its list of file changes is missing")
            }
            Self::ChangeList(error) => {
                write!(
                    f,
                    "its list of file changes is not whole and right: {error}"
                )
            }
            Self::NotWriter { path, region } => write!(
                f,
                "`{path}` is written only by the writers of region {region}, and you are not one"
            ),
            Self::Conflicted { path } => write!(
                f,
                "`{path}` holds a conflict, which only a changeset of a workspace may hold"
            ),
            Self::MissingConflict { path, conflict } => {
                write!(f, "`{path}` names conflict {conflict}, which is missing")
            }
            Self::MissingContent { path, content } => {
                write!(f, "`{path}` names contents {content}, which are missing")
            }
            Self::WrongSize {
                path,
                content,
                stated,
                actual,
            } => write!(
                f,
                "`{path}` states a size of {stated} bytes, but its contents {content} are \
                 {actual} bytes long"
            ),
            Self::CopySource { path, from, parent } => write!(
                f,
                "`{path}` is copied from `{from}` in {parent}, which is not a file there"
            ),
            Self::Tree(refusal) => refusal.fmt(f),
            Self::BadProvenance(error) => write!(f, "its provenance is refused: {error}"),
        }
    }
}

impl StdError for ChangesetRefusal {}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Objects(error) => write!(f, "the store of objects failed: {error}"),
            Self::Meta(error) => write!(f, "the metadata store failed: {error}"),
        }
    }
}

impl StdError for Failure {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Objects(error) => Some(error),
            Self::Meta(error) => Some(error),
        }
    }
}

impl fmt::Display for Damage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::State(error) => error.fmt(f),
            Self::Derived(error) => error.fmt(f),
            Self::Content(error) => error.fmt(f),
            Self::Tree { root, error } => write!(f, "the tree {root}: {error}"),
            Self::ChangeList { top, error } => {
                write!(f, "the list of file changes {top}: {error}")
            }
            Self::Objects(error) => write!(f, "the store of objects: {error}"),
            Self::Meta(error) => write!(f, "the metadata store: {error}"),
            Self::IndexKey { key } => write!(
                f,
                "the key \"{}\" of the index of changesets is not that of an id",
                key.escape_ascii()
            ),
            Self::NameKey { key } => write!(
                f,
                "the key \"{}\" holds no name of a ref, a tag or a workspace",
                key.escape_ascii()
            ),
            Self::Directory { key } => write!(
                f,
                "the key \"{}\" says a name is below a directory, and none is",
                key.escape_ascii()
            ),
            Self::MapKey { key } => write!(
                f,
                "the key \"{}\" of a map holds no id of a source",
                key.escape_ascii()
            ),
            Self::LogEntry { key } => write!(
                f,
                "the entry \"{}\" of the log of a workspace is named and not there",
                key.escape_ascii()
            ),
            Self::Diff {
                before,
                after,
                error,
            } => write!(
                f,
                "the comparison of {} with {}: {error}",
                Tree(*before),
                Tree(*after)
            ),
        }
    }
}

impl StdError for Damage {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::State(error) => Some(error),
            Self::Derived(error) => Some(error),
            Self::Content(error) => Some(error),
            Self::Tree { error, .. } | Self::ChangeList { error, .. } => Some(error),
            Self::Objects(error) => Some(error),
            Self::Meta(error) => Some(error),
            Self::IndexKey { .. }
            | Self::NameKey { .. }
            | Self::Directory { .. }
            | Self::MapKey { .. }
            | Self::LogEntry { .. } => None,
            Self::Diff { error, .. } => Some(error),
        }
    }
}

/// A tree in a message: its root, or the tree of no file.
struct Tree(Option<TreeId>);

impl fmt::Display for Tree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(root) => write!(f, "the tree {root}"),
            None => f.write_str("the tree of no file"),
        }
    }
}

impl TransportKind {
    /// Whether a call that failed so is worth sending again: the network may do better the
    /// next time, and every write can be sent twice. An answer that does not read, or a
    /// refusal of the server, comes back the same.
    pub const fn is_retry(self) -> bool {
        match self {
            Self::Unreachable | Self::Broken | Self::TimedOut => true,
            Self::Malformed
            | Self::NoRepository
            | Self::Rejected
            | Self::Unauthenticated
            | Self::Denied => false,
        }
    }
}

impl fmt::Display for TransportKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unreachable => "the server can't be reached",
            Self::Broken => "the connection to the server broke",
            Self::TimedOut => "the server did not answer in time",
            Self::Malformed => "the server's answer does not read",
            Self::NoRepository => "the server has no such repository",
            Self::Rejected => "the server refused the call",
            Self::Unauthenticated => "the server takes no call without a good token",
            Self::Denied => "the token does not allow the call",
        })
    }
}

impl fmt::Display for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.detail.is_empty() {
            self.kind.fmt(f)
        } else {
            write!(f, "{}: {}", self.kind, self.detail)
        }
    }
}

impl StdError for Transport {}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInitialised => f.write_str("the repository holds no state of the engine"),
            Self::UnknownFormat { found } => write!(
                f,
                "the state of the engine is of an unknown format, \"{}\"",
                found.escape_ascii()
            ),
            Self::Failed(error) => write!(f, "the metadata store failed: {error}"),
        }
    }
}

impl StdError for OpenError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Failed(error) => Some(error),
            Self::NotInitialised | Self::UnknownFormat { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Error, Transport, TransportKind};

    /// The failure of the network of kind `kind`, with `detail`.
    fn transport(kind: TransportKind, detail: &str) -> Error {
        Error::Transport(Transport {
            kind,
            detail: detail.to_owned(),
        })
    }

    #[test]
    fn a_call_that_may_succeed_the_next_time_is_worth_a_retry() {
        for kind in [
            TransportKind::Unreachable,
            TransportKind::Broken,
            TransportKind::TimedOut,
        ] {
            assert!(transport(kind, "").is_retry(), "{kind:?}");
        }
        for kind in [
            TransportKind::Malformed,
            TransportKind::NoRepository,
            TransportKind::Rejected,
            TransportKind::Unauthenticated,
            TransportKind::Denied,
        ] {
            assert!(!transport(kind, "").is_retry(), "{kind:?}");
        }
    }

    #[test]
    fn a_token_refused_says_which_way() {
        assert_eq!(
            transport(TransportKind::Unauthenticated, "the token has expired").to_string(),
            "the server takes no call without a good token: the token has expired"
        );
        assert_eq!(
            transport(TransportKind::Denied, "").to_string(),
            "the token does not allow the call"
        );
    }

    #[test]
    fn the_text_says_what_failed_then_what_the_network_said() {
        assert_eq!(
            transport(TransportKind::Broken, "connection reset").to_string(),
            "the connection to the server broke: connection reset"
        );
        assert_eq!(
            transport(TransportKind::NoRepository, "").to_string(),
            "the server has no such repository"
        );
    }

    #[test]
    fn the_failure_of_the_network_is_the_source() {
        let error = transport(TransportKind::TimedOut, "after 60s");
        let source = std::error::Error::source(&error).map(ToString::to_string);
        assert_eq!(
            source.as_deref(),
            Some("the server did not answer in time: after 60s")
        );
    }
}
