//! The interface every caller reaches a repository through, and the plain values it takes
//! and gives.

use std::collections::BTreeMap;
use std::future::Future;

use urd_derive::{ContentInfo, NoGitTree};
use urd_git::oid::Oid;
use urd_store::{Namespace, RegionId};
use urd_text::Settled;
use urd_types::Hash;
use urd_types::agent::{Agent, ModelPattern};
use urd_types::changeset::{Changeset, FileChange, FileKind, Person, Timestamp};
use urd_types::id::{ChangeId, ChangesetId, ContentId, FileChangeListId, IdPrefix, TreeId};
use urd_types::path::{Name, RepoPath};
use urd_types::shard::Change;
use urd_types::tree::{Entry, File, Leaf};

use crate::{
    Error, RefName, Refusal, Region, RegionAccess, RegionLogPage, RegionMap, SourceId,
    SourceIdPrefix, SourceName, WorkspaceName,
};

/// The most items one call of [`put_contents`](RepoApi::put_contents),
/// [`put_change_lists`](RepoApi::put_change_lists), [`has_contents`](RepoApi::has_contents),
/// [`content_infos`](RepoApi::content_infos),
/// [`contents_of_git_blobs`](RepoApi::contents_of_git_blobs) or
/// [`changesets`](RepoApi::changesets) may hold.
pub const MAX_ITEMS: usize = 1024;

/// The most bytes one call of [`put_contents`](RepoApi::put_contents) or
/// [`put_change_lists`](RepoApi::put_change_lists) may hold, all its items together: the
/// largest object, [`MAX_PAYLOAD_LEN`](urd_types::frame::MAX_PAYLOAD_LEN). So a call holds
/// one content of the largest size, or many small ones.
pub const MAX_CALL_BYTES: u64 = urd_types::frame::MAX_PAYLOAD_LEN as u64;

/// The most changesets one batch of [`create_changesets`](RepoApi::create_changesets) may
/// hold.
pub const MAX_BATCH: usize = 1024;

/// The most entries one [`Listing`] holds: a larger limit is cut to it.
pub const MAX_LISTING: usize = 1000;

/// The most changesets [`Found::Several`] gives, and the most entries
/// [`FoundMapped::Several`] gives.
pub const MAX_MATCHES: usize = 10;

/// The most items one page of history or of changes holds: a larger limit is cut to it.
pub const MAX_PAGE: usize = 1000;

/// The most changesets each side of a range of history may name, in a question and in the
/// rest of a page: [`RepoApi::history`] refuses more.
pub const MAX_RANGE: usize = 16_384;

/// The most entries one call of [`map_ids`](RepoApi::map_ids) may hold: with the two
/// operations on the source's declaration that keep two writes of one map one after the
/// other, a transaction stays within the 1,024 operations of the metadata store's.
pub const MAX_ENTRIES: usize = 1000;

/// A ref: its head, its rules, and its version.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Ref {
    /// The changeset it is at: a known one, never none.
    pub head: ChangesetId,
    /// How it may move, and what may land on it.
    pub rules: RefRules,
    /// The version of its key in the metadata store: the revision of the transaction that
    /// last made, moved it or changed its rules. A move names the version it expects; no
    /// ref has version 0.
    pub version: u64,
}

/// The most approvals a ref's rules may ask of a changeset.
pub const MAX_APPROVALS: u32 = 64;

/// The most path prefixes a ref's rule of approvals may name.
pub const MAX_APPROVAL_PATHS: usize = 64;

/// The most users a rule of a ref may name: those whose attestations of a tree count
/// ([`Tested::by`]), the approvers ([`Approvals::approvers`]), or the users a rule of who
/// approves names ([`Approvals::by`]).
pub const MAX_RULE_USERS: usize = 64;

/// The most models one entry of a rule of who approves may name ([`ApproveBy::models`]).
pub const MAX_RULE_MODELS: usize = 16;

/// The rules of a ref, set when it is made and changed by an admin
/// ([`set_ref_rules`](RepoApi::set_ref_rules)). Kept as a map in the ref's value, so that a
/// later rule is a new key: a rule absent is off, so a ref made before a rule existed keeps
/// its behaviour.
///
/// The rules besides [`moves`](Self::moves) are rules of lands ([`has_land_rules`]): a ref
/// that has one moves only by a land ([`land`](RepoApi::land)), which checks them inside
/// the round that moves the ref, against the rules read with its head.
///
/// [`has_land_rules`]: Self::has_land_rules
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct RefRules {
    /// How it moves.
    pub moves: Moves,
    /// A land needs an attestation of the tree the ref would move to, by one of the users
    /// it names: see [`Tested`]. Boxed, as [`approvals`](Self::approvals) is.
    pub tested: Option<Box<Tested>>,
    /// A land needs approvals of the changesets of its stack: see [`Approvals`]. Boxed, so
    /// that a ref, which an error may hold, stays small.
    pub approvals: Option<Box<Approvals>>,
    /// A land is refused for any file that both its stack and what landed on the ref since
    /// its base changed, even one a merge would settle.
    pub strict: bool,
    /// A land must be squashed ([`LandRequest::squash`](crate::LandRequest::squash)).
    pub squash: bool,
}

impl RefRules {
    /// Whether it has a rule of lands: one besides [`moves`](Self::moves). Such a ref moves
    /// only by a land.
    pub fn has_land_rules(&self) -> bool {
        self.tested.is_some() || self.approvals.is_some() || self.strict || self.squash
    }

    /// Whether a land on the ref may merge a file that both its stack and the ref changed:
    /// not on a `strict` ref, nor on one that needs approvals, as the merge would land
    /// lines nobody approved.
    pub fn merges(&self) -> bool {
        !self.strict && self.approvals.is_none()
    }
}

/// The rule of a tested tree of a ref: a land needs an attestation of the kind
/// [`kind`](Self::kind) of the tree the ref would move to (the tree of the last changeset it
/// lands, after the rebase and any merge), holding when it lands, by one of the users
/// [`by`](Self::by) names. Anyone who reads a repository may attest; the rule says whose
/// attestations of a tree count, as a list of CI's users.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Tested {
    /// The kind of attestation that counts (`ci` from the command line).
    pub kind: crate::AttestationKind,
    /// The users whose attestations count: at least one, at most [`MAX_RULE_USERS`], kept
    /// in their order, each once.
    pub by: Vec<String>,
}

/// The rule of approvals of a ref: each changeset of a stack that changes a path under
/// [`paths`](Self::paths) (any path, if none) needs [`count`](Self::count) attestations of
/// the kind [`kind`](Self::kind) of its change, by its patch id, holding when it lands, by
/// users who write the repository, among [`approvers`](Self::approvers) if it names some.
/// Whether a user writes the repository is what the attestation recorded when it was made
/// ([`Attestation::writer`](crate::Attestation::writer)).
///
/// An attestation is by a person, or by an agent working for them
/// ([`Attestation::agent`](crate::Attestation::agent)). [`by`](Self::by) says, for
/// everyone and per user, whose count: the person's, an agent's, or either, and of which
/// models. They count once per identity ([`Counting::PerIdentity`], the default): the
/// person is one, each model and id of their agents another, so a person and their agent
/// count as two; or once per person ([`Counting::PerPerson`]). The approvals of the
/// changeset's own people count unless [`refuse_self`](Self::refuse_self) says otherwise:
/// any user named as its author (by name or email), the owner of the workspace it lands
/// from, and the user who lands it, and their agents.
///
/// A rule kept before agents and this choice existed reads with the defaults: either
/// counts, per identity, and the changeset's own people too, which they did not then.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Approvals {
    /// How many: at least 1, at most [`MAX_APPROVALS`].
    pub count: u32,
    /// The kind of attestation that counts (`approval` from the command line).
    pub kind: crate::AttestationKind,
    /// The path prefixes that need them, a path or a directory each, at most
    /// [`MAX_APPROVAL_PATHS`]: none for every path.
    pub paths: Vec<RepoPath>,
    /// The users whose approvals count, at most [`MAX_RULE_USERS`], kept in their order,
    /// each once: none for any user who writes the repository.
    pub approvers: Vec<String>,
    /// Whether the approvals of the changeset's own people are refused: its author, the
    /// owner of the workspace, who lands it, and their agents. They count if not.
    pub refuse_self: bool,
    /// Who may approve, for everyone and per user: the entry of the user if there is one,
    /// else the one for everyone, else either, of any model. Kept with the one for everyone
    /// first, then by user, each once, at most [`MAX_RULE_USERS`] users.
    pub by: Vec<ApproveBy>,
    /// How the approvals are counted.
    pub counting: Counting,
}

/// Who may approve, for one user or for everyone: an entry of [`Approvals::by`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ApproveBy {
    /// The user it is for: none for everyone, a user's entry winning over it.
    pub user: Option<String>,
    /// Whose approvals count: the person's, an agent's, or either.
    pub approver: Approver,
    /// The models an agent's approval must be of, one of them matching: any, if none. At
    /// most [`MAX_RULE_MODELS`], kept in their order, each once; none with
    /// [`Approver::Person`].
    pub models: Vec<ModelPattern>,
}

/// Whose approvals count: a person's, an agent's, or either.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Approver {
    /// Either the person's or an agent's: the default.
    #[default]
    Either,
    /// The person's alone.
    Person,
    /// An agent's alone.
    Agent,
}

/// How approvals are counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Counting {
    /// Once per identity: the person, and each model and id of their agents, the same model
    /// without an id being one. The default.
    #[default]
    PerIdentity,
    /// Once per person, whoever of the person and their agents gave it.
    PerPerson,
}

impl Approvals {
    /// The rule of `count` approvals of `kind` of every changeset, by any writer, the rest
    /// as by default.
    pub fn new(count: u32, kind: crate::AttestationKind) -> Self {
        Self {
            count,
            kind,
            paths: Vec::new(),
            approvers: Vec::new(),
            refuse_self: false,
            by: Vec::new(),
            counting: Counting::PerIdentity,
        }
    }

    /// Who may approve for `user`, and of which models: the entry of the user, else the one
    /// for everyone, else either, of any model.
    pub fn approver_for(&self, user: &str) -> (Approver, &[ModelPattern]) {
        let entry = self
            .by
            .binary_search_by(|entry| entry.user.as_deref().cmp(&Some(user)))
            .ok()
            .or_else(|| {
                self.by
                    .first()
                    .filter(|entry| entry.user.is_none())
                    .map(|_| 0)
            });
        entry.map_or((Approver::Either, &[][..]), |n| {
            (self.by[n].approver, &self.by[n].models[..])
        })
    }

    /// Whether a change to `path` needs approvals.
    pub fn covers(&self, path: &RepoPath) -> bool {
        self.paths.is_empty()
            || self
                .paths
                .iter()
                .any(|prefix| prefix == path || prefix.is_ancestor_of(path))
    }
}

/// How a ref moves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Moves {
    /// Only forward: the new head descends from the current one, so that nothing it was at
    /// is left behind. The default.
    #[default]
    Forward,
    /// To any known changeset.
    Anywhere,
}

/// A page of refs, by name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefsPage {
    /// The refs, in the order of names.
    pub refs: Vec<(RefName, Ref)>,
    /// Whether more refs follow the last one: the next page starts after its name.
    pub more: bool,
}

/// A tag: a known changeset, and perhaps an annotation. Made once, never moved.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Tag {
    /// The changeset it names.
    pub changeset: ChangesetId,
    /// What an annotated tag says besides.
    pub annotation: Option<Annotation>,
}

/// The annotation of a tag: who made it and when, why, and what an import keeps besides.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Annotation {
    /// Who made the tag, and when: none for a tag that does not say, as git's oldest
    /// tags, which have no tagger line.
    pub tagger: Option<Tagger>,
    /// The message.
    pub message: String,
    /// Namespaced extra data, with the rules of a changeset's: text keys, bytes. An import
    /// keeps here what a tag needs to be written back as it was.
    pub extra: BTreeMap<String, Vec<u8>>,
}

/// Who made a tag, and when: the two together, as git's tagger line holds them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Tagger {
    /// The person.
    pub person: Person,
    /// When, as a changeset's times are kept.
    pub time: Timestamp,
}

/// A page of tags, by name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TagsPage {
    /// The tags, in the order of names.
    pub tags: Vec<(RefName, Tag)>,
    /// Whether more tags follow the last one: the next page starts after its name.
    pub more: bool,
}

/// A page of tags, by name, each with the changeset it names only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TagChangesetsPage {
    /// The tags, in the order of names, each with the changeset it names.
    pub tags: Vec<(RefName, ChangesetId)>,
    /// Whether more tags follow the last one: the next page starts after its name.
    pub more: bool,
}

/// A workspace: its head, and its version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Workspace {
    /// The changeset it is at: `None` in a repository without history.
    pub head: Option<ChangesetId>,
    /// The version of its key in the metadata store: the revision of the transaction that
    /// last moved it. A creation names the version it expects; no workspace has version 0.
    pub version: u64,
}

/// A workspace with what a reader is shown of it: its head and version, as [`Workspace`]
/// gives them, and who owns it, where its work started, when it was made and last moved.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct WorkspaceInfo {
    /// The changeset it is at: `None` in a repository without history.
    pub head: Option<ChangesetId>,
    /// The version of its key in the metadata store, as [`Workspace::version`].
    pub version: u64,
    /// Who owns it: the user who made it. `None` for a workspace made before owners were
    /// kept, as the workspace a repository starts with, or made by an engine that acted for
    /// no one.
    pub owner: Option<String>,
    /// Where its work started: the changeset it was made at, or the parent of the first
    /// changeset of the creation that made it.
    pub base: Option<ChangesetId>,
    /// When it was made, in milliseconds since the Unix epoch, if that is known.
    pub made: Option<i64>,
    /// When its head last moved, in milliseconds since the Unix epoch, if that is known.
    pub moved: Option<i64>,
    /// The ref its work goes onto: given at its making
    /// ([`RepoApi::make_workspace`]), or set since
    /// ([`RepoApi::set_workspace_onto`]). What a working copy's sync and land of it take
    /// when they are not given one. `None` for a workspace made without one, or before the
    /// ref was kept: the caller takes a ref of its own then.
    pub onto: Option<RefName>,
    /// The bubble its unlanded objects go to: `None` for a workspace made before bubbles,
    /// whose objects go to the permanent store (see [Bubbles](crate#bubbles)).
    pub bubble: Option<urd_store::BubbleId>,
    /// When it expires, in milliseconds since the Unix epoch: `None` unless someone set one
    /// ([`RepoApi::set_workspace_expiry`]).
    pub expires: Option<i64>,
    /// How many bytes its bubble takes in the store, if it has one and the answer counted
    /// them: a page of [`RepoApi::workspaces`] does.
    pub bytes: Option<u64>,
}

impl WorkspaceInfo {
    /// Its head and its version.
    pub fn workspace(&self) -> Workspace {
        Workspace {
            head: self.head,
            version: self.version,
        }
    }
}

/// A page of workspaces, by name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspacesPage {
    /// The workspaces, in the order of names.
    pub workspaces: Vec<(WorkspaceName, WorkspaceInfo)>,
    /// Whether more workspaces follow the last one: the next page starts after its name.
    pub more: bool,
}

/// One version of a workspace, as its log keeps it: the move that made it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LogEntry {
    /// The version: the revision of the transaction that moved the head.
    pub version: u64,
    /// The move.
    pub moved: crate::state::Move,
}

/// A page of the log of a workspace, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogPage {
    /// The entries, each before the one that came before it.
    pub entries: Vec<LogEntry>,
    /// Whether older entries follow the last one: the next page starts before its version.
    pub more: bool,
}

/// A page of the moves of a workspace's name after a version, oldest first: those of the
/// workspace of that name and of every one before it, deleted since, as their log keeps them
/// ([`RepoApi::workspace_moves`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MovesPage {
    /// The entries, each after the one before it.
    pub entries: Vec<LogEntry>,
    /// Whether later entries follow the last one: the next page starts after its version.
    pub more: bool,
}

/// What a creation of changesets gives: the workspace after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Created {
    /// The head: the last changeset of the batch.
    pub head: ChangesetId,
    /// The version of the workspace with this head.
    pub version: u64,
}

/// A page of the entries of a directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listing {
    /// The entries, in the order of names.
    pub entries: Vec<(Name, Entry)>,
    /// Whether more entries follow the last one: the next page starts after its name.
    pub more: bool,
}

/// The known changesets whose ids start with a prefix.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Found {
    /// No known changeset.
    None,
    /// Exactly one.
    One(ChangesetId),
    /// Two or more.
    Several {
        /// The first of them in the order of ids, at most [`MAX_MATCHES`].
        first: Vec<ChangesetId>,
        /// Whether more follow them.
        more: bool,
    },
}

/// The entries of the map of a source whose ids start with a prefix: each id, with the
/// changeset it became.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FoundMapped {
    /// No entry.
    None,
    /// Exactly one.
    One(SourceId, ChangesetId),
    /// Two or more.
    Several {
        /// The first of them in the order of ids, at most [`MAX_MATCHES`].
        first: Vec<(SourceId, ChangesetId)>,
        /// Whether more follow them.
        more: bool,
    },
}

/// A range of history: the changesets of `include` and their ancestors, but those of
/// `exclude` and their ancestors.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct HistoryRange {
    /// The changesets the range starts from.
    pub include: Vec<ChangesetId>,
    /// The changesets the range stops at: they and their ancestors are left out.
    pub exclude: Vec<ChangesetId>,
}

/// A page of a range of history, and the range of what follows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryPage {
    /// The changesets of the page with their ids, highest generation first, then smaller
    /// id: each comes after every one of its descendants in the range.
    pub changesets: Vec<(ChangesetId, Changeset)>,
    /// The range of the changesets that follow the page, in the same order, as
    /// [`RepoApi::history`] takes it: `None` when the page ends the range.
    pub rest: Option<HistoryRange>,
}

/// A page of the file changes a changeset lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChangesPage {
    /// The changes, in the order of paths.
    pub changes: Vec<(RepoPath, FileChange)>,
    /// Whether more changes follow the last one: the next page starts after its path.
    pub more: bool,
}

/// A page of the files that differ between two changesets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilesPage {
    /// The files, in the order of paths: each added, removed, or changed, with what each
    /// side holds there.
    pub files: Vec<(RepoPath, Change<File>)>,
    /// The paths of the page where either tree holds a conflict, in the order of paths,
    /// each with what both trees hold there: so that a conflicted path is marked, never
    /// passed by. A file replaced by a conflict, or a conflict by a file, is in both lists:
    /// in `files` as the file removed or added.
    pub conflicted: Vec<(RepoPath, Change<Leaf>)>,
    /// Whether more files follow the last one: the next page starts after its path.
    pub more: bool,
}

/// The interface every caller reaches a repository through: the command line on a local
/// repository today, a server's handlers and a client across a network later. No caller
/// knows where the repository is, nor whether the engine runs in its own process.
///
/// # The rules
///
/// 1. **Plain values in, plain values out**: ids, bytes, names, numbers. Nothing borrowed
///    from a store, no callback: nothing a network could not carry.
/// 2. **Errors are data** ([`Error`]): a refusal says which item, which changeset of the
///    batch, which path and which rule; a lost race gives the workspace as it is now.
/// 3. **Every write can be sent twice.** [`put_contents`](Self::put_contents) and
///    [`put_change_lists`](Self::put_change_lists) of stored items succeed with the same
///    answer. Their calls are **not atomic**: after an error some items may be stored, and
///    sending the call again is safe. [`create_changesets`](Self::create_changesets) sent
///    again after it succeeded succeeds again with the same head.
/// 4. **Bounds**: [`MAX_ITEMS`], [`MAX_CALL_BYTES`], [`MAX_BATCH`], [`MAX_LISTING`],
///    [`MAX_MATCHES`], [`MAX_PAGE`], [`MAX_RANGE`]. A content is at most
///    [`MAX_PAYLOAD_LEN`](urd_types::frame::MAX_PAYLOAD_LEN) bytes. A page of history or of
///    changes asked with a limit of 0 is refused.
/// 5. A read **at** a changeset, and a question on one, needs a known one: an unknown one
///    is [`Error::Unknown`], not an empty answer. A path the tree lacks is `None`, or an
///    empty listing.
/// 6. **Contents live in a namespace** ([`Namespace`]): the public one, or a region's, which
///    protects the contents of the files of its folders. The methods that move the bytes of
///    files, or say what a namespace holds of them, have a form that takes the namespace
///    ([`has_contents_in`](Self::has_contents_in), [`put_contents_in`](Self::put_contents_in),
///    [`put_framed_contents_in`](Self::put_framed_contents_in),
///    [`read_content_in`](Self::read_content_in), [`content_infos_in`](Self::content_infos_in),
///    [`contents_of_git_blobs_in`](Self::contents_of_git_blobs_in)); the forms without one
///    are the public namespace's. A caller that has a path finds its namespace in the
///    regions of the repository ([`RegionMap::namespace_of`](crate::RegionMap::namespace_of)).
///    A region the repository does not have is refused
///    ([`Refusal::UnknownRegion`](crate::Refusal::UnknownRegion)), and so is every region by
///    an implementation that keeps none: the default of each form that takes a namespace.
///    Everything else (changesets, trees, listings, sizes) is public.
///
/// The futures are `Send`, so that a caller may run them on any task.
pub trait RepoApi: Send + Sync {
    /// Whether the repository holds the contents named by each of `ids`, in their order.
    ///
    /// # Errors
    ///
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) past [`MAX_ITEMS`];
    /// [`Error::Failed`] if the store fails.
    fn has_contents(
        &self,
        ids: &[ContentId],
    ) -> impl Future<Output = Result<Vec<bool>, Error>> + Send;

    /// Puts `contents`, the bytes of files, and gives their ids in their order, with the
    /// info of each, its size and its git blob id ([`ContentInfo`]), and the alias from its
    /// git blob id to it. Contents put already succeed again, with the same id: found with
    /// their records, nothing is written.
    ///
    /// Each content is hashed once, its id and its git blob id in one pass. The records of
    /// each are read first, then the contents, the infos and the aliases are written, each
    /// step **at the same time** for the whole call and started once the step before is
    /// durable: so a store that groups its writes makes a few syncs for a thousand small
    /// contents, not a thousand, and an info names only a stored content, an alias only a
    /// content with its info. A call is not atomic: after an error, some contents may be
    /// stored, some with their records; the same call again finishes the work.
    ///
    /// A content whose git blob id is held by the alias of another content (two contents
    /// with one git blob id, which only a break of SHA-1 past its detection of collision
    /// attacks can make) is stored with its info, and has no alias: the alias stays with the
    /// other, and the call succeeds. Nothing in a repository needs the alias, only what reads
    /// from git and what writes to it.
    ///
    /// # Errors
    ///
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) past [`MAX_ITEMS`],
    /// [`Refusal::TooManyBytes`](crate::Refusal::TooManyBytes) past [`MAX_CALL_BYTES`]:
    /// then nothing is stored. [`Error::Failed`] if the store fails, for the first content
    /// in order whose step failed. [`Error::Damaged`] if a record is wrong.
    fn put_contents(
        &self,
        contents: Vec<Vec<u8>>,
    ) -> impl Future<Output = Result<Vec<ContentId>, Error>> + Send;

    /// Puts `contents` as [`put_contents`](Self::put_contents) does, each given as its
    /// bytes and a frame of them as another store holds them (see [`urd_types::frame`]):
    /// what a server is sent by a client that copies its store, which compressed each
    /// content once already. The answer, the bounds (on the bytes, not the frames) and the
    /// errors are those of [`put_contents`](Self::put_contents).
    ///
    /// The caller has checked each frame: that it decodes, and that its payload unpacks to
    /// the bytes given with it. A store that keeps its objects in frames may keep the frame
    /// as it came, rather than compress the content again; any other store, and the
    /// default, puts the bytes alone.
    ///
    /// # Errors
    ///
    /// Those of [`put_contents`](Self::put_contents).
    fn put_framed_contents(
        &self,
        contents: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> impl Future<Output = Result<Vec<ContentId>, Error>> + Send {
        self.put_contents(contents.into_iter().map(|(bytes, _)| bytes).collect())
    }

    /// Whether the namespace `ns` holds the contents named by each of `ids`, in their order:
    /// in the public namespace, the answer of [`has_contents`](Self::has_contents).
    ///
    /// The default answers in the public namespace with `has_contents`, and refuses every
    /// region's.
    ///
    /// # Errors
    ///
    /// Those of [`has_contents`](Self::has_contents);
    /// [`Refusal::UnknownRegion`](crate::Refusal::UnknownRegion) for a region the repository
    /// does not have.
    fn has_contents_in(
        &self,
        ns: &Namespace,
        ids: &[ContentId],
    ) -> impl Future<Output = Result<Vec<bool>, Error>> + Send {
        async move {
            match ns.region() {
                None => self.has_contents(ids).await,
                Some(region) => Err(unknown_region(region)),
            }
        }
    }

    /// Puts `contents` in the namespace `ns`, each with its records there: in the public
    /// namespace, what [`put_contents`](Self::put_contents) does. The records of a namespace
    /// say what it holds and nothing of another: the same bytes put in two namespaces are
    /// stored in each.
    ///
    /// The default puts in the public namespace with `put_contents`, and refuses every
    /// region's.
    ///
    /// # Errors
    ///
    /// Those of [`put_contents`](Self::put_contents);
    /// [`Refusal::UnknownRegion`](crate::Refusal::UnknownRegion) for a region the repository
    /// does not have: then nothing is stored.
    fn put_contents_in(
        &self,
        ns: &Namespace,
        contents: Vec<Vec<u8>>,
    ) -> impl Future<Output = Result<Vec<ContentId>, Error>> + Send {
        async move {
            match ns.region() {
                None => self.put_contents(contents).await,
                Some(region) => Err(unknown_region(region)),
            }
        }
    }

    /// Puts `contents`, each given with a frame of it, in the namespace `ns`: in the public
    /// namespace, what [`put_framed_contents`](Self::put_framed_contents) does.
    ///
    /// The default puts in the public namespace with `put_framed_contents`, and in a
    /// region's with [`put_contents_in`](Self::put_contents_in), the bytes alone.
    ///
    /// # Errors
    ///
    /// Those of [`put_contents_in`](Self::put_contents_in).
    fn put_framed_contents_in(
        &self,
        ns: &Namespace,
        contents: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> impl Future<Output = Result<Vec<ContentId>, Error>> + Send {
        async move {
            if ns.is_public() {
                return self.put_framed_contents(contents).await;
            }
            let bytes = contents.into_iter().map(|(bytes, _)| bytes).collect();
            self.put_contents_in(ns, bytes).await
        }
    }

    /// Puts `nodes`, the encoded nodes of sharded lists of file changes
    /// ([`FileChangeList`](urd_types::changeset::FileChangeList)), and gives their ids in
    /// their order. Each must decode as a node, alone; nothing else is checked here: a list
    /// is checked whole when a changeset that names it is created. Like
    /// [`put_contents`](Self::put_contents), the nodes of one call are put at the same
    /// time, and a call is not atomic.
    ///
    /// # Errors
    ///
    /// The refusals of [`put_contents`](Self::put_contents), and
    /// [`Refusal::NotAChangeList`](crate::Refusal::NotAChangeList) for the first node that
    /// does not decode: then nothing is stored. [`Error::Failed`] if the store fails.
    fn put_change_lists(
        &self,
        nodes: Vec<Vec<u8>>,
    ) -> impl Future<Output = Result<Vec<FileChangeListId>, Error>> + Send;

    /// The contents named `id`, or `None` if the repository does not hold them.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if the store fails.
    fn read_content(
        &self,
        id: ContentId,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Error>> + Send;

    /// The contents named `id` in the namespace `ns`, or `None` if the repository does not
    /// hold them there: in the public namespace, the answer of
    /// [`read_content`](Self::read_content).
    ///
    /// The default reads the public namespace with `read_content`, and refuses every
    /// region's.
    ///
    /// # Errors
    ///
    /// Those of [`read_content`](Self::read_content);
    /// [`Refusal::UnknownRegion`](crate::Refusal::UnknownRegion) for a region the repository
    /// does not have.
    fn read_content_in(
        &self,
        ns: &Namespace,
        id: ContentId,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Error>> + Send {
        async move {
            match ns.region() {
                None => self.read_content(id).await,
                Some(region) => Err(unknown_region(region)),
            }
        }
    }

    /// The info of each of the contents `ids` in the namespace `ns`, from their records
    /// there: in the public namespace, the answer of [`content_infos`](Self::content_infos).
    /// `None` for contents the namespace does not hold.
    ///
    /// The default reads the public namespace with `content_infos`, and refuses every
    /// region's.
    ///
    /// # Errors
    ///
    /// Those of [`content_infos`](Self::content_infos);
    /// [`Refusal::UnknownRegion`](crate::Refusal::UnknownRegion) for a region the repository
    /// does not have.
    fn content_infos_in(
        &self,
        ns: &Namespace,
        ids: &[ContentId],
    ) -> impl Future<Output = Result<Vec<Option<ContentInfo>>, Error>> + Send {
        async move {
            match ns.region() {
                None => self.content_infos(ids).await,
                Some(region) => Err(unknown_region(region)),
            }
        }
    }

    /// The contents of the namespace `ns` whose git blob ids are `blobs`, from their aliases
    /// there: in the public namespace, the answer of
    /// [`contents_of_git_blobs`](Self::contents_of_git_blobs).
    ///
    /// The default reads the public namespace with `contents_of_git_blobs`, and refuses
    /// every region's.
    ///
    /// # Errors
    ///
    /// Those of [`contents_of_git_blobs`](Self::contents_of_git_blobs);
    /// [`Refusal::UnknownRegion`](crate::Refusal::UnknownRegion) for a region the repository
    /// does not have.
    fn contents_of_git_blobs_in(
        &self,
        ns: &Namespace,
        blobs: &[Oid],
    ) -> impl Future<Output = Result<Vec<Option<ContentId>>, Error>> + Send {
        async move {
            match ns.region() {
                None => self.contents_of_git_blobs(blobs).await,
                Some(region) => Err(unknown_region(region)),
            }
        }
    }

    /// Whether the public copy of each of `ids` is withdrawn, in their order: `None` if the
    /// repository withdrew no public copy at all.
    ///
    /// Declaring a region over a folder with files in history copies their contents into
    /// the region's namespace, then withdraws their public copies that no public path uses,
    /// in any changeset: the public namespace then holds no such content for any read. The
    /// content calls of the public namespace answer as if it were missing; what serves
    /// objects by their ids beside a repository asks this first. A put of the bytes in the
    /// public namespace makes them public again.
    ///
    /// The default withdrew nothing.
    ///
    /// # Errors
    ///
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) past [`MAX_ITEMS`];
    /// [`Error::Failed`] if the store fails; [`Error::Damaged`] if a record is wrong.
    fn withdrawn(
        &self,
        ids: &[ContentId],
    ) -> impl Future<Output = Result<Option<Vec<bool>>, Error>> + Send {
        let _ = ids;
        std::future::ready(Ok(None))
    }

    /// The info of each of the contents `ids`, in their order: its size and its git blob
    /// id, read from its record, not from the content. `None` for contents the repository
    /// does not hold.
    ///
    /// The records are read at the same time. A content stored without its info (a put
    /// stopped between the two, or a content put straight into a store) is read once, whole,
    /// and its info and its alias written: so the answer is `None` only for contents that
    /// are not stored. Such contents are read one at a time.
    ///
    /// # Errors
    ///
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) past [`MAX_ITEMS`];
    /// [`Error::Failed`] if the store fails; [`Error::Damaged`] if a record is wrong.
    fn content_infos(
        &self,
        ids: &[ContentId],
    ) -> impl Future<Output = Result<Vec<Option<ContentInfo>>, Error>> + Send;

    /// The contents whose git blob ids are `blobs`, in their order: `None` for a git blob
    /// id that names no content the repository holds. One record read for each, at the same
    /// time.
    ///
    /// A content gets its alias with its info: one stored without them (a put stopped
    /// before them) is found once a put of it, or a read of its info, wrote them.
    ///
    /// # Errors
    ///
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) past [`MAX_ITEMS`];
    /// [`Error::Failed`] if the store fails; [`Error::Damaged`] if a record is wrong.
    fn contents_of_git_blobs(
        &self,
        blobs: &[Oid],
    ) -> impl Future<Output = Result<Vec<Option<ContentId>>, Error>> + Send;

    /// The workspace `name`, or `None` if there is none.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if the store fails, [`Error::Damaged`] if its value does not
    /// decode.
    fn workspace(
        &self,
        name: &WorkspaceName,
    ) -> impl Future<Output = Result<Option<Workspace>, Error>> + Send;

    /// Creates `changesets`, the encoded objects, parents before children, and moves the
    /// head of `workspace` to the last of them, if the workspace is at version `expected`.
    /// An `expected` of 0 says that there is no workspace of that name yet: the creation
    /// makes it.
    ///
    /// Each changeset is checked, in order: it decodes; its parents are known, or come
    /// earlier in the batch; it is not a snapshot; its sharded list of file changes, if it
    /// has one, is whole and right; every changed file's contents are there with the size
    /// it states; every copy's source is a file of the parent it names; its changes apply
    /// to the tree of its first parent. Then it is stored and made known, its tree derived
    /// with those of the batch and the objects of the batch written together (see [the crate
    /// documentation](crate#creating-changesets)). When every changeset passed, one
    /// transaction moves the head. A batch whose last changeset is the head already, at
    /// version `expected`, moves nothing.
    ///
    /// The size of each changed file is checked against the info of its contents, which
    /// says it without reading them: a creation reads no content, unless one has no info
    /// (put before its info was written), which is read once and its info healed.
    ///
    /// **All or nothing for the head**: after a refusal or an error, the head did not
    /// move. The changesets made known before it stay known, and nothing names them: that
    /// is harmless. A refusal makes the changesets before it known first; after a failure,
    /// those checked before it may not be known yet, and the same call again makes them
    /// known.
    ///
    /// **Sent twice**: when the version is no longer `expected` but the head is the last
    /// changeset of the batch, the answer is the workspace as it is. So a creation whose
    /// answer was lost succeeds again with the same head.
    ///
    /// # Errors
    ///
    /// [`Refusal::EmptyBatch`](crate::Refusal::EmptyBatch),
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) past [`MAX_BATCH`], and
    /// [`Refusal::Changeset`](crate::Refusal::Changeset) for the first changeset refused;
    /// [`Error::Moved`] if the race is lost; [`Error::Failed`] if a store fails;
    /// [`Error::Damaged`] if something stored is wrong.
    fn create_changesets(
        &self,
        workspace: &WorkspaceName,
        changesets: Vec<Vec<u8>>,
        expected: u64,
    ) -> impl Future<Output = Result<Created, Error>> + Send;

    /// Makes `changesets`, the encoded objects, parents before children, known, and moves
    /// nothing: what an import does with a history that no workspace is on. Gives their
    /// ids, in their order.
    ///
    /// Each changeset is checked as [`create_changesets`](Self::create_changesets) checks
    /// it, by the same code, in the same order, and made known alike; it costs what a
    /// creation costs, less the transaction that moves the head. A changeset known already
    /// is taken as it is: sent again, the call gives the same ids.
    ///
    /// **Not all or nothing**: after a refusal or an error, the changesets made known before
    /// it stay known, and nothing names them, as after a creation refused. A refusal makes
    /// the changesets before it known first; after a failure, those checked before it may
    /// not be known yet, and the same call again makes them known.
    ///
    /// # Errors
    ///
    /// [`Refusal::EmptyBatch`](crate::Refusal::EmptyBatch),
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) past [`MAX_BATCH`], and
    /// [`Refusal::Changeset`](crate::Refusal::Changeset) for the first changeset refused;
    /// [`Error::Failed`] if a store fails; [`Error::Damaged`] if something stored is wrong.
    fn put_changesets(
        &self,
        changesets: Vec<Vec<u8>>,
    ) -> impl Future<Output = Result<Vec<ChangesetId>, Error>> + Send;

    /// Who the repository takes the caller for: the user an engine acts for
    /// ([`Engine::acting_for`](crate::Engine::acting_for)), the user of the token a server
    /// checked; `None` when it knows no one.
    ///
    /// # Errors
    ///
    /// None from an engine; a client gives the failures of the network.
    fn caller(&self) -> impl Future<Output = Result<Option<String>, Error>> + Send;

    /// The regions of the repository: each folder protected, by whom. The map is public:
    /// any reader of the repository reads it.
    ///
    /// The default has none: an implementation that keeps no regions, as the forms of the
    /// content calls that take a namespace refuse every region by default.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if the store fails; [`Error::Damaged`] if the record of the regions
    /// does not decode.
    fn regions(&self) -> impl Future<Output = Result<RegionMap, Error>> + Send {
        std::future::ready(Ok(RegionMap::new()))
    }

    /// The regions of the repository as the caller sees them: the map, and which regions the
    /// caller reads and writes ([`RegionAccess`]). An engine that checks its user
    /// ([`Engine::checked_for`](crate::Engine::checked_for)) says it for that user, and a
    /// server for the user of the caller's token; an engine that checks no one reads and
    /// writes every region.
    ///
    /// The default says it from [`regions`](Self::regions) for [`caller`](Self::caller),
    /// every region read and written where the caller is no one.
    ///
    /// # Errors
    ///
    /// As [`regions`](Self::regions).
    fn region_access(&self) -> impl Future<Output = Result<RegionAccess, Error>> + Send {
        let regions = self.regions();
        let caller = self.caller();
        async move {
            let map = regions.await?;
            let user = caller.await?;
            Ok(RegionAccess::of(map, user.as_deref()))
        }
    }

    /// The region `id`, if the repository has it.
    ///
    /// # Errors
    ///
    /// As [`regions`](Self::regions).
    fn region(&self, id: &RegionId) -> impl Future<Output = Result<Option<Region>, Error>> + Send {
        let regions = self.regions();
        async move { Ok(regions.await?.get(id).cloned()) }
    }

    /// Makes `region`, or changes the people of the region of its id, and gives it as the
    /// repository keeps it: every writer among the readers. A region that is already so
    /// changes nothing. Each change is logged, with the caller ([`region_log`](Self::region_log)).
    ///
    /// A region made over a folder with no file in any changeset the repository knows is
    /// active at once. Over a folder with files in history it is copying
    /// ([`RegionState::Copying`](crate::RegionState::Copying)): the contents of every past
    /// version of them are copied into its namespace in the background, then the public
    /// copies that no public path uses are withdrawn, and it is active (logged, by no
    /// one). The folder of a region never changes. One transaction, on the condition of the
    /// version of the regions it read: a changeset made known meanwhile was checked against
    /// the regions it read, and the change runs again.
    ///
    /// A server lets only a token that administers the repository change its regions.
    ///
    /// # Errors
    ///
    /// [`Refusal::Region`](crate::Refusal::Region), with the rule
    /// ([`RegionRefusal`](crate::RegionRefusal)): a folder taken by another region,
    /// another folder for a region that exists, a user name that breaks the rules, regions
    /// too large to keep;
    /// [`Refusal::ChangedDuringCall`](crate::Refusal::ChangedDuringCall) if the regions,
    /// or the changesets known, changed under it each time it ran; [`Error::Failed`] if a store fails. The default refuses
    /// every region as [`Refusal::UnknownRegion`](crate::Refusal::UnknownRegion): an
    /// implementation that keeps no regions.
    fn set_region(&self, region: &Region) -> impl Future<Output = Result<Region, Error>> + Send {
        std::future::ready(Err(unknown_region(&region.id)))
    }

    /// Removes the region `id`: its contents are copied to the namespace its files fall in
    /// without it (that of the region around it, or the public one, where their withdrawn
    /// public copies are public again), then the record is removed and logged, then the
    /// region's namespace is dropped. Every reader of its files reads them all along. A
    /// copy of the history of its folder still running stops first.
    ///
    /// Stopped between two steps, a contents may be in both namespaces, which is harmless;
    /// a region's namespace that the repository no longer has is dropped when a server
    /// opens it ([`Engine::finish_region_removals`](crate::Engine::finish_region_removals)).
    ///
    /// # Errors
    ///
    /// [`Refusal::UnknownRegion`](crate::Refusal::UnknownRegion) if the repository has no
    /// region `id`; [`Refusal::ChangedDuringCall`](crate::Refusal::ChangedDuringCall) as
    /// [`set_region`](Self::set_region); [`Error::Failed`] if a store fails. The default
    /// has no region to remove.
    fn remove_region(&self, id: &RegionId) -> impl Future<Output = Result<(), Error>> + Send {
        std::future::ready(Err(unknown_region(id)))
    }

    /// A page of the log of the regions, the oldest change first: of the region `region`
    /// only if given, of the changes after the sequence `after` if given, at most `limit`,
    /// cut to [`MAX_PAGE`].
    ///
    /// # Errors
    ///
    /// [`Refusal::ZeroLimit`](crate::Refusal::ZeroLimit) for a limit of 0;
    /// [`Error::Failed`] if the store fails; [`Error::Damaged`] if an entry does not
    /// decode. The default logs nothing.
    fn region_log(
        &self,
        region: Option<&RegionId>,
        after: Option<u64>,
        limit: usize,
    ) -> impl Future<Output = Result<RegionLogPage, Error>> + Send {
        let _ = (region, after);
        std::future::ready(if limit == 0 {
            Err(Error::Refused(Refusal::ZeroLimit))
        } else {
            Ok(RegionLogPage::default())
        })
    }

    /// Makes the workspace `name` at the known changeset `base` (`None` for a workspace
    /// with no head, in a repository without history), owned by the caller, its work going
    /// onto the ref `onto` if given ([`WorkspaceInfo::onto`]), and gives it. The ref need
    /// not be there yet: the repository's first land may make it.
    ///
    /// One transaction, on the condition that there is no workspace `name`: it puts the
    /// workspace, notes it among its owner's, and appends the first entry of its log.
    ///
    /// # Errors
    ///
    /// [`Refusal::UnknownChangeset`](crate::Refusal::UnknownChangeset) if `base` is not
    /// known; [`Refusal::WorkspaceExists`](crate::Refusal::WorkspaceExists), with its
    /// owner, if there is a workspace `name`;
    /// [`Refusal::OwnerTooLong`](crate::Refusal::OwnerTooLong) if the caller's name is
    /// longer than a key holds; [`Error::Failed`] if the store fails.
    fn make_workspace(
        &self,
        name: &WorkspaceName,
        base: Option<ChangesetId>,
        onto: Option<&RefName>,
    ) -> impl Future<Output = Result<WorkspaceInfo, Error>> + Send;

    /// The workspace `name` with its owner, its base and its times, or `None` if there is
    /// none. One read of the metadata store.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if the store fails, [`Error::Damaged`] if its value does not
    /// decode.
    fn workspace_info(
        &self,
        name: &WorkspaceName,
    ) -> impl Future<Output = Result<Option<WorkspaceInfo>, Error>> + Send;

    /// A page of the workspaces whose names come after `after`, if given, in the order of
    /// names: all of them, or those of `owner` only; at most `limit`, cut to [`MAX_PAGE`];
    /// and whether more follow. One scan of the metadata store, of the page and one more
    /// key; for one owner's, the reads of the page's workspaces besides, at once.
    ///
    /// # Errors
    ///
    /// [`Refusal::ZeroLimit`](crate::Refusal::ZeroLimit) for a limit of 0;
    /// [`Error::Failed`] if the store fails, [`Error::Damaged`] if a key or a value is not
    /// a workspace's.
    fn workspaces(
        &self,
        owner: Option<&str>,
        after: Option<&WorkspaceName>,
        limit: usize,
    ) -> impl Future<Output = Result<WorkspacesPage, Error>> + Send;

    /// A page of the log of the workspace `name`, newest first: the entries of versions
    /// below `before`, if given, else from its version; at most `limit`, cut to
    /// [`MAX_PAGE`]. The log is read from the newest entry back, each entry naming the
    /// version before it: one read per entry. It stops at the entry that made the
    /// workspace: a workspace deleted and made again shows its new log.
    ///
    /// # Errors
    ///
    /// [`Refusal::ZeroLimit`](crate::Refusal::ZeroLimit) for a limit of 0;
    /// [`Error::Moved`] with none if there is no workspace `name`;
    /// [`Refusal::NoSuchVersion`](crate::Refusal::NoSuchVersion) if `before` is not a
    /// version of its log; [`Error::Failed`] if the store fails, [`Error::Damaged`] if an
    /// entry does not decode.
    fn workspace_log(
        &self,
        name: &WorkspaceName,
        before: Option<u64>,
        limit: usize,
    ) -> impl Future<Output = Result<LogPage, Error>> + Send;

    /// A page of the moves of the name `name` after the version `after`, oldest first: the
    /// entries of the log of the workspace of that name whose versions come after `after`,
    /// and of those of the same name before it, deleted since, each once, at most `limit`,
    /// cut to [`MAX_PAGE`]; and whether more follow. `after` need not be a version of the
    /// log: 0 reads it from its first entry. One scan of the metadata store, whatever the
    /// versions between.
    ///
    /// What a watch of workspaces reads: the moves after a version a watcher held, and those
    /// it would otherwise miss. Unlike [`workspace_log`](Self::workspace_log), it reads
    /// through a deletion and a making again, and the name need not have a workspace now.
    ///
    /// The default reads nothing, and answers `None`: an implementation that keeps no log
    /// by version, whose workspaces no server watches.
    ///
    /// # Errors
    ///
    /// [`Refusal::ZeroLimit`](crate::Refusal::ZeroLimit) for a limit of 0;
    /// [`Error::Failed`] if the store fails, [`Error::Damaged`] if an entry does not
    /// decode.
    fn workspace_moves(
        &self,
        name: &WorkspaceName,
        after: u64,
        limit: usize,
    ) -> impl Future<Output = Result<Option<MovesPage>, Error>> + Send {
        let _ = (name, after);
        std::future::ready(if limit == 0 {
            Err(Error::Refused(Refusal::ZeroLimit))
        } else {
            Ok(None)
        })
    }

    /// Puts the head of the workspace `name` back to that of the entry of its log of
    /// version `version`, if the workspace is at version `expected`, as a new version: one
    /// transaction, which puts the workspace and appends the entry of the restore. Nothing
    /// is lost: the restore is itself an entry of the log, which a restore can undo. A
    /// restore of the version the last entry moved from undoes that entry, and its entry
    /// says so ([`Cause::Undone`](crate::state::Cause::Undone)); any other is a
    /// [`Cause::Restored`](crate::state::Cause::Restored).
    ///
    /// # Errors
    ///
    /// [`Error::Moved`] with the workspace as it is if it is not at version `expected`, or
    /// with none if there is no workspace `name`;
    /// [`Refusal::NoSuchVersion`](crate::Refusal::NoSuchVersion) if its log has no entry
    /// of version `version`; [`Error::Failed`] if the store fails; [`Error::Damaged`] if
    /// something stored is wrong.
    fn restore_workspace(
        &self,
        name: &WorkspaceName,
        version: u64,
        expected: u64,
    ) -> impl Future<Output = Result<WorkspaceInfo, Error>> + Send;

    /// Deletes the workspace `name`, if it is at version `expected`: drops it. One
    /// transaction removes it, its note among its owner's and its expiry, appends the entry
    /// of the deletion to its log, and keeps what it was, marked dropped; then its bubble
    /// goes to the trash (see [Bubbles](crate#bubbles)). Its log stays, and its changesets
    /// with their objects stay in the trash for
    /// [`Engine::trash_days`](crate::Engine::trash_days) days, during which
    /// [`undelete_workspace`](Self::undelete_workspace) brings it all back.
    ///
    /// # Errors
    ///
    /// [`Error::Moved`] with the workspace as it is if it is not at version `expected`, or
    /// with none if there is no workspace `name`; [`Error::Failed`] if the store fails;
    /// [`Error::Damaged`] if its value does not decode.
    fn delete_workspace(
        &self,
        name: &WorkspaceName,
        expected: u64,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Brings back the workspace `name`, dropped less than
    /// [`Engine::trash_days`](crate::Engine::trash_days) days ago: its bubble out of the
    /// trash first, then, in one transaction, the workspace as it was, its head and its
    /// owner, with an entry of its log. An expiry that passed is taken away, so that it is
    /// not dropped again at once.
    ///
    /// # Errors
    ///
    /// [`Refusal::WorkspaceExists`](crate::Refusal::WorkspaceExists) if a workspace has the
    /// name now; [`Error::Moved`] with none if none has it, and none was dropped under it;
    /// [`Refusal::WorkspaceDropped`](crate::Refusal::WorkspaceDropped), saying its objects
    /// are gone, if it was dropped too long ago; [`Error::Failed`] if a store fails. The default keeps no workspace dropped:
    /// [`Error::Moved`] with none.
    fn undelete_workspace(
        &self,
        name: &WorkspaceName,
    ) -> impl Future<Output = Result<WorkspaceInfo, Error>> + Send {
        let _ = name;
        std::future::ready(Err(Error::Moved { now: None }))
    }

    /// Sets when the workspace `name`, at version `expected`, expires, in milliseconds since
    /// the Unix epoch, or that it never does for `None`. A workspace expires only when
    /// someone set it so: once the time passes, a server drops it as a deletion does, and
    /// its objects stay in the trash as long. One transaction writes the record and one
    /// entry of its log, its head where it was ([`Cause::Retargeted`](crate::state::Cause::Retargeted));
    /// an expiry set already changes nothing, and answers the version given.
    ///
    /// # Errors
    ///
    /// [`Error::Moved`] with the workspace as it is if it is not at version `expected`, or
    /// with none if there is no workspace `name`;
    /// [`Refusal::WorkspaceDropped`](crate::Refusal::WorkspaceDropped) if it was dropped;
    /// [`Error::Failed`] if the store fails. The default keeps no expiry: [`Error::Moved`]
    /// with none.
    fn set_workspace_expiry(
        &self,
        name: &WorkspaceName,
        expires: Option<i64>,
        expected: u64,
    ) -> impl Future<Output = Result<WorkspaceInfo, Error>> + Send {
        let _ = (name, expires, expected);
        std::future::ready(Err(Error::Moved { now: None }))
    }

    /// Sets the ref the work of the workspace `name` goes onto ([`WorkspaceInfo::onto`]),
    /// `onto` or none, if the workspace is at version `expected`, as a new version: one
    /// transaction, which puts the workspace and appends the entry of the setting to its
    /// log ([`Cause::Retargeted`](crate::state::Cause::Retargeted)), whose heads before and
    /// after are its head. The head does not move, nor the times of the workspace. The ref
    /// need not be there. A ref the workspace has already changes nothing: the answer is
    /// the workspace as it is, at its version.
    ///
    /// A restore or an undo puts back a head, never the ref: an undo of a setting moves
    /// nothing but the version.
    ///
    /// Who may set it is checked as for the other writes of a workspace: a server lets its
    /// owner, and a token that administers the repository, or any writer for a workspace of
    /// no owner.
    ///
    /// # Errors
    ///
    /// [`Error::Moved`] with the workspace as it is if it is not at version `expected`, or
    /// with none if there is no workspace `name`; [`Error::Failed`] if the store fails;
    /// [`Error::Damaged`] if its value does not decode.
    fn set_workspace_onto(
        &self,
        name: &WorkspaceName,
        onto: Option<&RefName>,
        expected: u64,
    ) -> impl Future<Output = Result<WorkspaceInfo, Error>> + Send;

    /// The ref `name`, or `None` if there is none. One read of the metadata store.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if the store fails, [`Error::Damaged`] if its value does not
    /// decode.
    fn reference(&self, name: &RefName) -> impl Future<Output = Result<Option<Ref>, Error>> + Send;

    /// A page of the refs whose names come after `after`, if given, in the order of names:
    /// at most `limit`, cut to [`MAX_PAGE`]; and whether more follow. One scan of the
    /// metadata store, of the page and one more key.
    ///
    /// # Errors
    ///
    /// [`Refusal::ZeroLimit`](crate::Refusal::ZeroLimit) for a limit of 0;
    /// [`Error::Failed`] if the store fails, [`Error::Damaged`] if a key or a value is not
    /// a ref's.
    fn refs(
        &self,
        after: Option<&RefName>,
        limit: usize,
    ) -> impl Future<Output = Result<RefsPage, Error>> + Send;

    /// Makes the ref `name` at the known changeset `head`, with `rules`, and gives it.
    ///
    /// One transaction: on the condition that there is no ref `name`, none named as one of
    /// its directories and none below it, it puts the ref, notes each of its directories,
    /// and appends the first entry of its log. A changeset known without its index entry
    /// gets it first.
    ///
    /// **Sent twice**: a ref there already at `head` with `rules` is the answer, as it is.
    /// A ref there otherwise, made by another call first, is the lost race.
    ///
    /// # Errors
    ///
    /// [`Refusal::UnknownChangeset`](crate::Refusal::UnknownChangeset) if `head` is not
    /// known; [`Refusal::RefClash`](crate::Refusal::RefClash), naming the other ref, if one
    /// is named as a directory of `name` or below it;
    /// [`Refusal::RefRules`](crate::Refusal::RefRules) for rules that break a bound;
    /// [`Error::RefMoved`] with the ref if it is there at another changeset or with other
    /// rules; [`Error::Failed`] if the store fails; [`Error::Damaged`] if something stored is
    /// wrong.
    fn make_ref(
        &self,
        name: &RefName,
        head: ChangesetId,
        rules: RefRules,
    ) -> impl Future<Output = Result<Ref, Error>> + Send;

    /// Moves the ref `name` to the known changeset `to`, if it is at version `expected`,
    /// and gives it.
    ///
    /// A ref that moves only forward ([`Moves::Forward`]) moves only to a changeset that
    /// descends from its head, as [`is_ancestor`](Self::is_ancestor) says, reading graph
    /// records only. Then one transaction, on the condition of the version: it puts the
    /// ref and appends the entry of its log. A ref at `to` already moves nothing. A ref
    /// with rules of lands ([`RefRules::has_land_rules`]) moves only by a land.
    ///
    /// **Sent twice**: when the version is no longer `expected` but the ref is at `to`, the
    /// answer is the ref as it is, as a creation of changesets answers.
    ///
    /// # Errors
    ///
    /// [`Refusal::UnknownChangeset`](crate::Refusal::UnknownChangeset) if `to` is not
    /// known; [`Error::RefMoved`] with the ref as it is if it is not at version `expected`
    /// (no ref is at version 0), or with none if there is no ref `name`;
    /// [`Refusal::NotForward`](crate::Refusal::NotForward) if it moves only forward and `to`
    /// does not descend from its head;
    /// [`RefRulesRefusal::LandsOnly`](crate::RefRulesRefusal::LandsOnly) if it has rules of
    /// lands; [`Error::Failed`] if a store fails; [`Error::Damaged`] if something stored is
    /// wrong.
    fn move_ref(
        &self,
        name: &RefName,
        to: ChangesetId,
        expected: u64,
    ) -> impl Future<Output = Result<Ref, Error>> + Send;

    /// Sets the rules of the ref `name` to `rules`, if it is at version `expected`, and
    /// gives it: its head as it was, its new rules and version.
    ///
    /// One transaction, on the condition of the version: it puts the ref with its new rules
    /// and appends to its log who changed them, when, and the rules before and after
    /// ([`RefRulesChange`](crate::state::RefRulesChange)). A land reads the rules with the
    /// ref, and moves it on the condition of the version it read: a land and a change of
    /// the rules never cross, and no land is judged by rules that were not the ref's. Rules
    /// as they are already change nothing. A server lets only a token that administers the
    /// repository set them.
    ///
    /// **Sent twice**: when the version is no longer `expected` but the ref has `rules`, the
    /// answer is the ref as it is.
    ///
    /// # Errors
    ///
    /// [`Refusal::RefRules`](crate::Refusal::RefRules) for rules that break a bound, a
    /// tested tree that names no user, or a user's name that breaks the rules of a user (see
    /// [`RefRulesRefusal`](crate::RefRulesRefusal)); [`Error::RefMoved`] with the ref as it
    /// is if it is not at version `expected`, or with none if there is no ref `name`;
    /// [`Error::Failed`] if a store fails; [`Error::Damaged`] if its value does not decode.
    /// The default keeps no rules of lands
    /// ([`RefRulesRefusal::NotKept`](crate::RefRulesRefusal::NotKept)).
    fn set_ref_rules(
        &self,
        name: &RefName,
        rules: RefRules,
        expected: u64,
    ) -> impl Future<Output = Result<Ref, Error>> + Send {
        let _ = (name, rules, expected);
        std::future::ready(Err(Error::Refused(Refusal::RefRules(
            crate::RefRulesRefusal::NotKept,
        ))))
    }

    /// The tag `name`, or `None` if there is none. One read of the metadata store.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if the store fails, [`Error::Damaged`] if its value does not
    /// decode.
    fn tag(&self, name: &RefName) -> impl Future<Output = Result<Option<Tag>, Error>> + Send;

    /// A page of the tags whose names come after `after`, if given, as
    /// [`refs`](Self::refs) gives refs.
    ///
    /// # Errors
    ///
    /// As [`refs`](Self::refs).
    fn tags(
        &self,
        after: Option<&RefName>,
        limit: usize,
    ) -> impl Future<Output = Result<TagsPage, Error>> + Send;

    /// A page of the tags whose names come after `after`, if given, as
    /// [`tags`](Self::tags) gives them, but each with the changeset it names only: what a
    /// caller that shows the tags at each changeset needs, without their annotations, which
    /// an import fills with the whole tag of git. The same scan as [`tags`](Self::tags), of
    /// the page and one more key; no annotation is decoded, nothing of it is copied out.
    ///
    /// Each value is read only as far as its changeset, which is checked as the full read
    /// checks it ([`decode_tag_changeset`](crate::state::decode_tag_changeset)): the same
    /// changeset, read from the same bytes, and a value whose head is not a tag's is damage,
    /// never another changeset. What it leaves to the full read is the annotation past its
    /// first byte: a tag whose annotation alone is damaged gives its changeset here, and
    /// [`tags`](Self::tags) and [`tag`](Self::tag) refuse it.
    ///
    /// # Errors
    ///
    /// As [`refs`](Self::refs): [`Refusal::ZeroLimit`](crate::Refusal::ZeroLimit) for a
    /// limit of 0; [`Error::Failed`] if the store fails, [`Error::Damaged`] if a key is not a
    /// tag's or the head of a value is not a tag's.
    fn tag_changesets(
        &self,
        after: Option<&RefName>,
        limit: usize,
    ) -> impl Future<Output = Result<TagChangesetsPage, Error>> + Send;

    /// Makes the tag `name`, `tag`, at a known changeset. A tag is made once, and never
    /// moved: made again with the same value, it succeeds and writes nothing.
    ///
    /// One transaction, on the condition that there is no tag `name`, none named as one of
    /// its directories and none below it. Its value is at most the largest value of the
    /// metadata store.
    ///
    /// # Errors
    ///
    /// [`Refusal::TagTooLarge`](crate::Refusal::TagTooLarge) past the largest value;
    /// [`Refusal::UnknownChangeset`](crate::Refusal::UnknownChangeset) if its changeset is
    /// not known; [`Refusal::Conflicted`](crate::Refusal::Conflicted) if its tree, or an
    /// ancestor's, holds conflicts, as a ref refuses it;
    /// [`Refusal::TagExists`](crate::Refusal::TagExists) with what is there if
    /// it is there with another value; [`Refusal::TagClash`](crate::Refusal::TagClash)
    /// naming the other tag if one is named as a directory of `name` or below it;
    /// [`Error::Failed`] if the store fails; [`Error::Damaged`] if something stored is
    /// wrong.
    fn make_tag(&self, name: &RefName, tag: Tag) -> impl Future<Output = Result<(), Error>> + Send;

    /// Declares the source `source` of an import, with `config`, the hash of the
    /// configuration of the import, as the caller computes it: the same configuration gives
    /// the same changesets. Declared again with the same hash, it succeeds and writes
    /// nothing. The declaration comes before any entry of the source's map.
    ///
    /// # Errors
    ///
    /// [`Refusal::SourceDeclared`](crate::Refusal::SourceDeclared) with the hash recorded,
    /// if it is declared with another; [`Error::Failed`] if the store fails;
    /// [`Error::Damaged`] if its declaration does not decode.
    fn declare_source(
        &self,
        source: &SourceName,
        config: Hash,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// The hash of the configuration `source` was declared with, or `None` if it is not
    /// declared. One read of the metadata store.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if the store fails, [`Error::Damaged`] if its declaration does not
    /// decode.
    fn declaration(
        &self,
        source: &SourceName,
    ) -> impl Future<Output = Result<Option<Hash>, Error>> + Send;

    /// Writes `entries` into the map of `source`: each id the source gave a commit, and the
    /// known changeset it became. An entry is set once.
    ///
    /// The declaration is read, then the entries at the same time, then the changesets of
    /// those not mapped are looked up, each once, at the same time. Then, in the order of
    /// the call: an id mapped already (or earlier in the call)
    /// to the same changeset is success, to another is refused; a new one must name a known
    /// changeset. The new entries are then written in **one transaction**, all or none,
    /// with the declaration of the source put again unchanged on the condition of its
    /// version: two writes of one map at once are one after the other, and the later reads
    /// again what the first wrote.
    ///
    /// # Errors
    ///
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) past [`MAX_ENTRIES`];
    /// [`Refusal::Undeclared`](crate::Refusal::Undeclared) if `source` is not declared;
    /// [`Refusal::MapConflict`](crate::Refusal::MapConflict) for the first entry that gives
    /// a mapped id another changeset, naming both, and
    /// [`Refusal::MapUnknown`](crate::Refusal::MapUnknown) for the first that names a
    /// changeset not known: then nothing is written; [`Error::Failed`] if a store fails, or
    /// if other writes of the same map came between this one's reads and its transaction
    /// 16 times in a row (sending it again is safe); [`Error::Damaged`] if something stored
    /// is wrong.
    fn map_ids(
        &self,
        source: &SourceName,
        entries: Vec<(SourceId, ChangesetId)>,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// The changesets the ids `ids` of `source` became, in their order: `None` for an id
    /// not mapped. One read of the metadata store for each, at the same time; no
    /// transaction.
    ///
    /// # Errors
    ///
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) past [`MAX_ITEMS`];
    /// [`Error::Failed`] if the store fails, [`Error::Damaged`] if an entry does not
    /// decode.
    fn mapped_ids(
        &self,
        source: &SourceName,
        ids: &[SourceId],
    ) -> impl Future<Output = Result<Vec<Option<ChangesetId>>, Error>> + Send;

    /// The entries of the map of `source` whose ids start with `prefix`, each with the
    /// changeset it became: none, one, or the first [`MAX_MATCHES`] of several in the order
    /// of ids, and whether more follow. What a person names a commit of a source by: the
    /// first digits of its id there.
    ///
    /// The entries of a map lie in the order of their ids, so the answer is **one scan** of
    /// the map over the ids the prefix names, of at most [`MAX_MATCHES`]` + 1` entries,
    /// whatever the size of the map; no transaction. A source not declared, or with no
    /// entry, answers none: [`declaration`](Self::declaration) tells the two apart. A whole
    /// id answers itself, and the longer ids of the map that start with it, if a source
    /// gives ids of several lengths: the shortest comes first.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if the store fails; [`Error::Damaged`] if a key of the map holds
    /// no id ([`Damage::MapKey`](crate::Damage::MapKey)) or an entry does not decode.
    fn find_mapped_ids(
        &self,
        source: &SourceName,
        prefix: &SourceIdPrefix,
    ) -> impl Future<Output = Result<FoundMapped, Error>> + Send;

    /// The changesets `ids`, decoded, in their order: `None` for one the repository does
    /// not know.
    ///
    /// # Errors
    ///
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) past [`MAX_ITEMS`];
    /// [`Error::Failed`] if a store fails, [`Error::Damaged`] if a known changeset can't
    /// be read.
    fn changesets(
        &self,
        ids: &[ChangesetId],
    ) -> impl Future<Output = Result<Vec<Option<Changeset>>, Error>> + Send;

    /// The entry at `path` in the tree of changeset `at`: a file or a directory, or `None`
    /// if the tree has none there.
    ///
    /// # Errors
    ///
    /// [`Error::Unknown`] if `at` is not known; [`Error::Failed`] if a store fails;
    /// [`Error::Damaged`] if the tree can't be read.
    fn entry(
        &self,
        at: ChangesetId,
        path: &RepoPath,
    ) -> impl Future<Output = Result<Option<Entry>, Error>> + Send;

    /// The entries of the directory `dir` (the root if `None`) in the tree of changeset
    /// `at`, in the order of names, starting after the name `after` if one is given: at
    /// most `limit` entries, cut to [`MAX_LISTING`]. A path that is not a directory of the
    /// tree gives an empty listing.
    ///
    /// It reads one node per level of the directory's layout to find its place, never the
    /// entries before it.
    ///
    /// # Errors
    ///
    /// [`Error::Unknown`] if `at` is not known; [`Error::Failed`] if a store fails;
    /// [`Error::Damaged`] if the tree can't be read.
    fn list_dir(
        &self,
        at: ChangesetId,
        dir: Option<&RepoPath>,
        after: Option<&Name>,
        limit: usize,
    ) -> impl Future<Output = Result<Listing, Error>> + Send;

    /// The id of the tree of changeset `at`: its top directory, which
    /// [`list_tree`](Self::list_tree) lists as [`list_dir`](Self::list_dir) lists the top
    /// of `at`. Two directories with the same id hold the same entries, to any depth: a
    /// caller that kept what it found in one may know the other without listing it.
    ///
    /// It reads the tree's mapping only, never a node of the tree.
    ///
    /// # Errors
    ///
    /// [`Error::Unknown`] if `at` is not known; [`Error::Failed`] if a store fails;
    /// [`Error::Damaged`] if a known changeset has no tree.
    fn root_tree(&self, at: ChangesetId) -> impl Future<Output = Result<TreeId, Error>> + Send;

    /// Git's id of the tree of changeset `at`, or why it has none: the tree git writes for
    /// its files, with what it keeps outside Urd's tree (see
    /// [`GitTree`](urd_derive::GitTree)). For a changeset imported from git, it is the
    /// tree its commit names, which proves the import.
    ///
    /// It is a derived value: derived on the way if it is not, with that of every
    /// ancestor that lacks it, and stored. A changeset whose first parent's is derived
    /// reads the directories where its tree differs, and those on the way to what is kept
    /// outside Urd's tree, not the whole tree. Of the entries of those directories, it
    /// reads the git ids that the engine's cache does not hold
    /// ([`GitIdCache`](crate::GitIdCache)): asked of each changeset of a line in order, the
    /// ids of what changed.
    ///
    /// Why a tree has no git id is an answer, not an error ([`NoGitTree`]): a file whose
    /// contents have no git blob id, an entry kept outside where Urd's tree has a file, or
    /// what is kept outside damaged in the changeset or an ancestor.
    ///
    /// # Errors
    ///
    /// [`Error::Unknown`] if `at` is not known; [`Error::Failed`] if a store fails;
    /// [`Error::Damaged`] if something stored is wrong.
    fn git_tree(
        &self,
        at: ChangesetId,
    ) -> impl Future<Output = Result<Result<Oid, NoGitTree>, Error>> + Send;

    /// The entries of the stored directory `tree`, as [`list_dir`](Self::list_dir) gives
    /// those of a directory of a changeset: in the order of names, starting after the name
    /// `after` if one is given, at most `limit` entries, cut to [`MAX_LISTING`].
    ///
    /// `tree` is the id of a directory that a listing gave, in an [`Entry::Dir`]: so a walk
    /// of a whole tree lists each directory by the id its parent's listing gave, and reads
    /// each node once, where [`list_dir`](Self::list_dir) would read the tree from its top
    /// for each directory. It reads one node per level of the directory's layout to find
    /// its place, never the entries before it.
    ///
    /// # Errors
    ///
    /// [`Refusal::UnknownTree`](crate::Refusal::UnknownTree) if the repository holds no
    /// object of that id; [`Error::Failed`] if a store fails; [`Error::Damaged`] if the
    /// tree can't be read.
    fn list_tree(
        &self,
        tree: TreeId,
        after: Option<&Name>,
        limit: usize,
    ) -> impl Future<Output = Result<Listing, Error>> + Send;

    /// The known changesets whose ids start with `prefix`: none, one, or the first
    /// [`MAX_MATCHES`] of several in the order of ids, and whether more follow.
    ///
    /// A prefix of 64 digits is an id: it is found if it is known, as every question takes
    /// a changeset given. A shorter one is one scan of the index of changesets over the ids
    /// it names, of at most [`MAX_MATCHES`]` + 1` keys, whatever the number of changesets:
    /// it finds a changeset once it has its index entry. A creation stopped between the
    /// two leaves one known without it, found by its whole id only until the call is sent
    /// again or a child of it is created.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if the store fails; [`Error::Damaged`] if a key of the index is not
    /// that of an id.
    fn find_changesets(
        &self,
        prefix: &IdPrefix,
    ) -> impl Future<Output = Result<Found, Error>> + Send;

    /// A page of the range of history `include` minus `exclude` (see [`HistoryRange`]), of
    /// at most `limit` changesets, cut to [`MAX_PAGE`], and the range of what follows.
    ///
    /// The changesets come highest generation first, then smaller id: each after all its
    /// descendants of the range. The rest of a page is itself a range, of at most
    /// [`MAX_RANGE`] changesets each side, whatever the length of the history: the page
    /// after it is [`history`](Self::history) on its two lists. A page that ends the range
    /// has no rest, even when it is full.
    ///
    /// It reads the changesets of the page, and graph records: those of the changesets
    /// given, the parents of each changeset it gives, and those it takes to bring the
    /// excluded side down to it, which `urd-graph` bounds.
    ///
    /// # Errors
    ///
    /// [`Refusal::ZeroLimit`](crate::Refusal::ZeroLimit) for a limit of 0;
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) for a side of more than
    /// [`MAX_RANGE`] changesets; [`Refusal::TooWide`](crate::Refusal::TooWide) if the rest
    /// would name more than [`MAX_RANGE`] on a side; [`Error::Unknown`] for the first
    /// changeset of `exclude`, then of `include`, that is not known; [`Error::Failed`] if
    /// the store fails; [`Error::Damaged`] if a changeset or a record is missing below a
    /// known changeset, or a record contradicts the records it names.
    fn history(
        &self,
        include: &[ChangesetId],
        exclude: &[ChangesetId],
        limit: usize,
    ) -> impl Future<Output = Result<HistoryPage, Error>> + Send;

    /// Whether `ancestor` is `of` or an ancestor of it: a changeset is its own ancestor.
    ///
    /// It reads graph records only, as many as `urd-graph` bounds: a small multiple of the
    /// logarithm of the length of the history.
    ///
    /// # Errors
    ///
    /// [`Error::Unknown`] for the first of `ancestor` and `of` that is not known;
    /// [`Error::Failed`] if the store fails; [`Error::Damaged`] if a record is missing below
    /// a known changeset, or contradicts the records it names.
    fn is_ancestor(
        &self,
        ancestor: ChangesetId,
        of: ChangesetId,
    ) -> impl Future<Output = Result<bool, Error>> + Send;

    /// The merge bases of `a` and `b`: their common ancestors that are no ancestor of
    /// another common ancestor, highest generation first, then smaller id. None if their
    /// histories share nothing; `a` alone if `a` is an ancestor of `b`.
    ///
    /// # Errors
    ///
    /// As [`is_ancestor`](Self::is_ancestor), `a` looked at before `b`.
    fn merge_bases(
        &self,
        a: ChangesetId,
        b: ChangesetId,
    ) -> impl Future<Output = Result<Vec<ChangesetId>, Error>> + Send;

    /// The changeset `n` first parents down from `of`: `of` itself for 0, `None` past the
    /// root of its line of first parents.
    ///
    /// # Errors
    ///
    /// As [`is_ancestor`](Self::is_ancestor).
    fn first_parent_ancestor(
        &self,
        of: ChangesetId,
        n: u64,
    ) -> impl Future<Output = Result<Option<ChangesetId>, Error>> + Send;

    /// A page of the file changes changeset `of` lists, in the order of paths, of the
    /// paths after `after` if given, at most `limit`, cut to [`MAX_PAGE`]; and whether more
    /// follow.
    ///
    /// A list held in the changeset is read with it. A sharded list is read from its top
    /// node down to the page: one node per level to find its place, then the nodes of the
    /// page.
    ///
    /// # Errors
    ///
    /// [`Refusal::ZeroLimit`](crate::Refusal::ZeroLimit) for a limit of 0;
    /// [`Error::Unknown`] if `of` is not known; [`Error::Failed`] if a store fails;
    /// [`Error::Damaged`] if the changeset or a node of its list is missing or wrong.
    fn file_changes(
        &self,
        of: ChangesetId,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> impl Future<Output = Result<ChangesPage, Error>> + Send;

    /// A page of the files that differ between the trees of `from` and `to`, in the order
    /// of paths, of the paths after `after` if given, at most `limit`, cut to [`MAX_PAGE`];
    /// and whether more follow. `None` stands for a tree of no file: from `None`, every
    /// file is added. A file is changed when its contents, its size or its kind differ; a
    /// path that is a file on one side and a directory on the other gives the file, added
    /// or removed, and the files below it. A path where either tree holds a conflict is in
    /// [`FilesPage::conflicted`], with what each holds: those up to the page's last file,
    /// and after it on the last page; only files count toward `limit`.
    ///
    /// It reads the nodes of the two trees where they differ, in proportion to the files
    /// that differ and to the depth of the trees, and one node per level to find the place
    /// of a page. The same changeset twice differs in nothing, and reads no tree.
    ///
    /// # Errors
    ///
    /// [`Refusal::ZeroLimit`](crate::Refusal::ZeroLimit) for a limit of 0;
    /// [`Error::Unknown`] for the first of `from` and `to` that is not known;
    /// [`Error::Failed`] if a store fails; [`Error::Damaged`] if a tree is missing or wrong
    /// ([`Damage::Diff`](crate::Damage::Diff) says which side).
    fn changed_files(
        &self,
        from: Option<ChangesetId>,
        to: Option<ChangesetId>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> impl Future<Output = Result<FilesPage, Error>> + Send;

    /// Attests the subject `about` of the known changeset `of`, as `kind`, for the caller,
    /// with `note` (at most [`MAX_NOTE`](crate::MAX_NOTE) bytes; an empty one is none) and
    /// the expiry `expires`, in milliseconds since the Unix epoch, and gives the attestation
    /// as the repository keeps it ([`Attestation`](crate::Attestation)).
    ///
    /// The subject is the changeset's change, by its patch id
    /// ([`Changeset::patch_id`](urd_types::changeset::Changeset::patch_id)), which a clean
    /// rebase keeps; or its tree. The author is the caller, as the repository knows it (the
    /// user an engine acts for, the user of the token a server checked), never one the call
    /// names; the time is the repository's. An agent working for the caller names itself
    /// with `agent` ([`Agent`](urd_types::agent::Agent)), declared, not checked: the caller
    /// and each identity of their agents (its model and id, not its program) keep one
    /// attestation each. The same user, with the same agent or none, attesting the same
    /// kind of the same subject again replaces the attestation, revoked or not, with a new
    /// time. An expiry at or before that time is kept, expired at once.
    ///
    /// One transaction, which logs the attestation ([`attestation_log`](Self::attestation_log)),
    /// after reading the changeset, and its list of changes whole if it is sharded. A server
    /// lets any caller who reads the repository attest: whether an attestation counts is for
    /// the rules of a ref to say.
    ///
    /// # Errors
    ///
    /// [`Error::Unknown`] if `of` is not known;
    /// [`Refusal::Attestation`](crate::Refusal::Attestation) with
    /// [`AttestationRefusal`](crate::AttestationRefusal): no caller, a caller whose name
    /// breaks the rules of a user, a note too long; [`Error::Failed`] if a store fails;
    /// [`Error::Damaged`] if the changeset or its list is missing or wrong. The default keeps
    /// no attestations
    /// ([`AttestationRefusal::NotKept`](crate::AttestationRefusal::NotKept)).
    fn attest(
        &self,
        of: ChangesetId,
        about: crate::About,
        kind: &crate::AttestationKind,
        note: Option<&str>,
        expires: Option<i64>,
        agent: Option<&Agent>,
    ) -> impl Future<Output = Result<crate::Attestation, Error>> + Send {
        let _ = (of, about, kind, note, expires, agent);
        std::future::ready(Err(not_kept()))
    }

    /// The attestations of the known changeset `of` ([`Attestations`](crate::Attestations)): of its change, by
    /// its patch id, so those of every changeset with the same changes, as one rebased; and
    /// of its tree, so those of every changeset of that tree. Revoked and expired ones are
    /// given too, with the repository's time to measure expiries against. Each list is by
    /// kind, then by user.
    ///
    /// It reads the changeset, its list of changes whole if it is sharded, and its tree's
    /// record, then scans the attestations of each subject: one key each.
    ///
    /// # Errors
    ///
    /// [`Error::Unknown`] if `of` is not known; [`Error::Failed`] if a store fails;
    /// [`Error::Damaged`] if something stored is wrong. The default keeps no attestations.
    fn attestations(
        &self,
        of: ChangesetId,
    ) -> impl Future<Output = Result<crate::Attestations, Error>> + Send {
        let _ = of;
        std::future::ready(Err(not_kept()))
    }

    /// Revokes the attestation of the kind `kind` by the user `by` of the subject `about` of
    /// the known changeset `of`, the one `agent` made for them if given (by its model and
    /// id), else theirs as a person, and gives it as the repository keeps it: with who
    /// revoked it (the caller) and when. Revoked already, it is given as it is, and nothing
    /// changes.
    ///
    /// One transaction, which logs the revocation, on the condition that the attestation is
    /// as read: one made again meanwhile is read again. A server lets the author revoke an
    /// attestation, and a token that administers the repository revoke any.
    ///
    /// # Errors
    ///
    /// [`Error::Unknown`] if `of` is not known;
    /// [`Refusal::Attestation`](crate::Refusal::Attestation): no such attestation, no
    /// caller, and on a server a caller who is neither its author nor an admin;
    /// [`Error::Failed`] if a store fails. The default keeps no attestations.
    fn revoke(
        &self,
        of: ChangesetId,
        about: crate::About,
        kind: &crate::AttestationKind,
        by: &str,
        agent: Option<&Agent>,
    ) -> impl Future<Output = Result<crate::Attestation, Error>> + Send {
        let _ = (of, about, kind, by, agent);
        std::future::ready(Err(not_kept()))
    }

    /// Attests the stored tree `tree`, as [`attest`](Self::attest) attests the tree of a
    /// changeset: for a tree that no known changeset has yet, as the one a land refused on
    /// a `tested` ref names ([`LandRefusal::Untested`](crate::LandRefusal::Untested)), which
    /// CI reads by its id ([`list_tree`](Self::list_tree)) and attests.
    ///
    /// # Errors
    ///
    /// [`Refusal::UnknownTree`](crate::Refusal::UnknownTree) if the repository holds no
    /// tree of that id; the refusals of [`attest`](Self::attest). The default keeps no
    /// attestations.
    fn attest_tree(
        &self,
        tree: TreeId,
        kind: &crate::AttestationKind,
        note: Option<&str>,
        expires: Option<i64>,
        agent: Option<&Agent>,
    ) -> impl Future<Output = Result<crate::Attestation, Error>> + Send {
        let _ = (tree, kind, note, expires, agent);
        std::future::ready(Err(not_kept()))
    }

    /// Revokes the attestation of the kind `kind` by the user `by`, or by `agent` for them,
    /// of the tree `tree`, as [`revoke`](Self::revoke) revokes one of the tree of a
    /// changeset.
    ///
    /// # Errors
    ///
    /// The refusals of [`revoke`](Self::revoke). The default keeps no attestations.
    fn revoke_tree(
        &self,
        tree: TreeId,
        kind: &crate::AttestationKind,
        by: &str,
        agent: Option<&Agent>,
    ) -> impl Future<Output = Result<crate::Attestation, Error>> + Send {
        let _ = (tree, kind, by, agent);
        std::future::ready(Err(not_kept()))
    }

    /// A page of the log of attestations, the oldest first: each attestation as a call made
    /// or revoked it, after the sequence `after` if given, at most `limit`, cut to
    /// [`MAX_PAGE`]. One scan.
    ///
    /// # Errors
    ///
    /// [`Refusal::ZeroLimit`](crate::Refusal::ZeroLimit) for a limit of 0;
    /// [`Error::Failed`] if the store fails; [`Error::Damaged`] if an entry does not decode.
    /// The default logs nothing.
    fn attestation_log(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> impl Future<Output = Result<crate::AttestationLogPage, Error>> + Send {
        let _ = after;
        std::future::ready(if limit == 0 {
            Err(Error::Refused(Refusal::ZeroLimit))
        } else {
            Ok(crate::AttestationLogPage::default())
        })
    }

    /// Lands the stack of a workspace onto a ref, as `request` says: rebases it onto the
    /// ref's head, and moves the ref and the workspace to the last changeset it made, in
    /// one transaction (see [`land`](crate::land)).
    ///
    /// The stack is the workspace's first-parent chain from its head down to the first
    /// changeset in the ref. Each path it changes is checked against what landed on the ref
    /// since its base, by the entries of the two trees there, reading no contents; each
    /// changeset is checked as [`create_changesets`](Self::create_changesets) checks one,
    /// against the regions as they are; then the transaction, on the conditions of the
    /// versions of the ref and of the workspace. Lost to another land, it checks again
    /// against the new head, at most [`LAND_ATTEMPTS`](crate::LAND_ATTEMPTS) times. An
    /// empty stack moves nothing ([`Landed::up_to_date`](crate::Landed::up_to_date)).
    ///
    /// **Sent twice**: when the workspace is no longer at `expected` because this land moved
    /// it, the answer is the same.
    ///
    /// # Errors
    ///
    /// [`Refusal::Land`](crate::Refusal::Land) for a conflict, a merge or a snapshot in the
    /// stack, a changeset landed already, or a bound passed;
    /// [`Refusal::Changeset`](crate::Refusal::Changeset), naming the changeset of the
    /// stack, for a check of a creation that fails (a path the caller does not write);
    /// [`Error::Moved`] if the workspace is not at `expected`; [`Error::RefMoved`] with
    /// none if there is no such ref; [`Refusal::ChangedDuringCall`](crate::Refusal::ChangedDuringCall)
    /// if the ref kept moving under it; [`Error::Failed`] if a store fails. The default
    /// refuses every land ([`LandRefusal::Unsupported`](crate::LandRefusal::Unsupported)):
    /// an implementation that does not land.
    fn land(
        &self,
        request: crate::LandRequest,
    ) -> impl Future<Output = Result<crate::Landed, Error>> + Send {
        let _ = request;
        std::future::ready(Err(Error::Refused(Refusal::Land(Box::new(
            crate::LandRefusal::Unsupported,
        )))))
    }

    /// Makes one changeset of the files `call` gives, on its workspace, if the workspace is
    /// at the version it expects: what a bot or an agent that changes a few files sends,
    /// with no working copy. See [`CommitFiles`] for what it holds, and [the crate
    /// documentation](crate#changesets-the-repository-makes) for how it is made.
    ///
    /// The changeset's parent is the workspace's head, or, for a call that makes the
    /// workspace (`expected` 0), the base the call names, or none. Its changes are the
    /// edits, each recorded as given; its author is the call's, else the caller
    /// ([`caller`](Self::caller)); its time is the repository's; its change id is new. It is
    /// then created as [`create_changesets`](Self::create_changesets) creates a batch of
    /// one, through the same checks: so a path the caller does not write, contents named
    /// that are not there, a deletion of a file that is not there, are refused as they
    /// would be there.
    ///
    /// **Landed in the same call**, if `land` names a ref: once the changeset is made, the
    /// workspace's stack lands onto the ref as [`land`](Self::land) lands it, through the
    /// same queue and checks, not squashed; the answer's `landed` says what landed, and
    /// where the workspace is now. A land refused leaves the workspace at the changeset
    /// made, and the call answers with the land's refusal.
    ///
    /// **Sent twice**: when the workspace is no longer at `expected`, but its head is the
    /// changeset this call made from the head at `expected`, the answer is the workspace as
    /// it is. A call that lands is answered so too when the move after its changeset was
    /// its land: the land, asked again, answers as it did.
    ///
    /// # Errors
    ///
    /// [`Error::RefMoved`] with none, before anything is made, if `land` names a ref the
    /// repository does not have;
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) past [`MAX_ITEMS`] edits;
    /// [`Refusal::TooManyBytes`](crate::Refusal::TooManyBytes) past [`MAX_INLINE_BYTES`]
    /// of contents given inline; [`Refusal::UnknownChangeset`](crate::Refusal::UnknownChangeset)
    /// for a base not known, and [`Error::RefMoved`] with none for a base ref the
    /// repository does not have; [`Refusal::CopyFromMissing`](crate::Refusal::CopyFromMissing)
    /// for a copy of a path that is not a file of the parent; then the refusals of
    /// [`create_changesets`](Self::create_changesets), [`Error::Moved`] for a lost race,
    /// [`Error::Failed`] and [`Error::Damaged`]; then those of [`land`](Self::land), the
    /// changeset made.
    fn commit_files(
        &self,
        call: CommitFiles,
    ) -> impl Future<Output = Result<Committed, Error>> + Send;

    /// Makes one changeset on the workspace of `call`, if it is at the version it expects,
    /// that undoes the changeset `call` names, against its first parent or the parent it
    /// names, applied on the workspace's head. See [`Revert`], and [the crate
    /// documentation](crate#changesets-the-repository-makes) for how its files are merged.
    ///
    /// Its message is `Revert "<subject>"`, a blank line, and `This reverts changeset
    /// <id>.`; its author is the call's, else the caller; its time is the repository's; its
    /// change id is new. It lands in the same call, and answers when sent twice, as
    /// [`commit_files`](Self::commit_files).
    ///
    /// # Errors
    ///
    /// [`Error::Unknown`] for a changeset not known;
    /// [`Refusal::NoSuchParent`](crate::Refusal::NoSuchParent) for a parent it does not
    /// have; [`Refusal::Conflicts`](crate::Refusal::Conflicts) for the files that the merge
    /// does not settle: then nothing is made; a refusal
    /// [`Refusal::Changeset`](crate::Refusal::Changeset) of
    /// [`NotWriter`](crate::ChangesetRefusal::NotWriter), naming the changeset reverted, if
    /// it changes a path the caller does not write; then as
    /// [`commit_files`](Self::commit_files).
    fn revert(&self, call: Revert) -> impl Future<Output = Result<Applied, Error>> + Send;

    /// Makes one changeset on the workspace of `call`, if it is at the version it expects,
    /// that applies the changes of the changeset `call` names, against its first parent or
    /// the parent it names, on the workspace's head: a cherry-pick. See [`Graft`].
    ///
    /// It keeps the changeset's author, author time, message and provenance; its committer
    /// is the repository's ([`Engine::with_committer`](crate::Engine::with_committer)), at
    /// the repository's time; its change id is new; its `extra` holds
    /// [`GRAFT_FROM`], the id of the changeset grafted. Its files are merged as a revert's
    /// are. It lands in the same call, and answers when sent twice, as
    /// [`commit_files`](Self::commit_files).
    ///
    /// # Errors
    ///
    /// As [`revert`](Self::revert), and
    /// [`Refusal::MergeNeedsParent`](crate::Refusal::MergeNeedsParent) for a merge whose
    /// parent the call does not name.
    fn graft(&self, call: Graft) -> impl Future<Output = Result<Applied, Error>> + Send;

    /// Makes a new version of the changeset of the stack of the workspace of `call`, if the
    /// workspace is at the version it expects: the changeset with the files the call edits,
    /// or the message it gives, its change id kept; and the changesets above it, each
    /// rebased onto the one below, its change id kept too. The workspace moves to the new
    /// version, or the last changeset rebased, in one transaction. See [`Amend`] for what
    /// the call holds, and [the crate documentation](crate#amending) for how it is made.
    ///
    /// The changeset is on the workspace's first-parent chain, at most
    /// [`MAX_STACK`](crate::MAX_STACK) from its head, and not in the ref `call.onto`, if the
    /// call names one: what the ref holds is not amended, as a land onto it would not take
    /// it. The new version keeps the changeset's parents,
    /// author, author time, change id, provenance and extra data; its committer is the
    /// call's, else the caller ([`caller`](Self::caller)), and its commit time the
    /// repository's; a signature, which covered the old version, is dropped. The edits are
    /// of the changeset's own tree: each path holds what its edit says. The changesets
    /// above are rebased path by path, as a land rebases a stack onto what landed: a path
    /// that the new version changed, and that a changeset above changes too, is merged as
    /// a land merges a file both sides changed (with the merger of the engine, if it has
    /// one, [`Engine::with_merger`](crate::Engine::with_merger)); a file that does not
    /// settle refuses the whole amend, naming the paths, and nothing moves.
    ///
    /// Each changeset is created as [`create_changesets`](Self::create_changesets) creates
    /// one, through the same checks: so a path, of the edits or of a changeset rebased,
    /// that the caller does not write, contents named that are not there, a deletion of a
    /// file that is not there, are refused as they would be there. The transaction that
    /// moves the workspace appends the entry of its log ([`Cause::Amended`]) and records
    /// each version made under its change id ([`change_versions`](Self::change_versions)).
    ///
    /// Edits that leave the changeset's files as they are, with no message or the same
    /// one, change nothing: the answer is the workspace as it is ([`Amended::changed`]).
    ///
    /// **Not answered when sent twice**: a call whose answer was lost finds the workspace
    /// moved, as a restore does.
    ///
    /// # Errors
    ///
    /// [`Error::RefMoved`] with none if `call.onto` names no ref;
    /// [`Refusal::TooManyItems`](crate::Refusal::TooManyItems) past [`MAX_ITEMS`] edits;
    /// [`Refusal::TooManyBytes`](crate::Refusal::TooManyBytes) past [`MAX_INLINE_BYTES`] of
    /// contents given inline; [`Error::Moved`] if the workspace is not at the version
    /// expected; [`Refusal::Amend`](crate::Refusal::Amend) for a changeset not of the
    /// stack, a stack with a merge, a snapshot or too long, and the paths that do not
    /// settle; [`Refusal::CopyFromMissing`](crate::Refusal::CopyFromMissing) for a copy of
    /// a path that is not a file of the changeset; the refusals of
    /// [`create_changesets`](Self::create_changesets), [`Error::Failed`] and
    /// [`Error::Damaged`]. The default refuses every amend
    /// ([`AmendRefusal::Unsupported`](crate::AmendRefusal::Unsupported)).
    ///
    /// [`Cause::Amended`]: crate::state::Cause::Amended
    fn amend(&self, call: Amend) -> impl Future<Output = Result<Amended, Error>> + Send {
        let _ = call;
        std::future::ready(Err(Error::Refused(Refusal::Amend(Box::new(
            crate::AmendRefusal::Unsupported,
        )))))
    }

    /// Rebases the stack of the workspace `call` names onto a newer base, if the workspace
    /// is at the version it expects: what a working copy's sync asks of a server, with no
    /// files sent. The stack is the workspace's first-parent chain from its head down to,
    /// not including, the newest changeset the new base holds (its base); each of its
    /// changesets is made again on the one below, the first on the new base, keeping its
    /// change id, author and message, committed by `call.committer` now.
    ///
    /// Each path the stack changes, or copies from, that the new base changed since the
    /// stack's base is checked as a land checks it, and a file both changed is merged as a
    /// land merges it (the ladder, without commands; the syntax-tree merge, sandboxed; the
    /// known resolutions of the ref, when the new base is a ref's head). What does not
    /// settle is kept: a conflict object stored in the path's namespace
    /// ([`Conflict`](urd_types::conflict::Conflict)), named by a file change of the last
    /// changeset of the stack that changes the path, in place of its own; the changesets
    /// above carry on from it, and the workspace holds the conflict until a changeset
    /// replaces it. No ref takes a changeset whose tree holds one. A conflict the stack
    /// holds already, at a path the new base changed again, is merged again: its base and
    /// our side, against the new base's file.
    ///
    /// One transaction moves the head, appends the entry of the workspace's log
    /// ([`Cause::Synced`]), so that an undo puts the old head back, and records each
    /// changeset rebased as a version of its change ([`VersionCause::Rebase`]). A stack on
    /// the new base already moves nothing; a workspace of no changesets of its own moves to
    /// the new base.
    ///
    /// # Errors
    ///
    /// [`Error::RefMoved`] with none if `call.onto` names no ref;
    /// [`Refusal::UnknownChangeset`](crate::Refusal::UnknownChangeset) for a changeset the
    /// repository does not know; [`Refusal::Conflicted`](crate::Refusal::Conflicted) for a
    /// new base whose tree, or an ancestor's, holds conflicts; [`Error::Moved`] if the
    /// workspace is not at the version expected; [`Refusal::Sync`](crate::Refusal::Sync)
    /// for a stack with a merge, a snapshot or too long, and the clashes no conflict holds;
    /// the refusals of [`create_changesets`](Self::create_changesets), [`Error::Failed`]
    /// and [`Error::Damaged`]. The default refuses every sync
    /// ([`SyncRefusal::Unsupported`](crate::SyncRefusal::Unsupported)).
    ///
    /// [`Cause::Synced`]: crate::state::Cause::Synced
    fn sync(&self, call: SyncRequest) -> impl Future<Output = Result<Synced, Error>> + Send {
        let _ = call;
        std::future::ready(Err(Error::Refused(Refusal::Sync(Box::new(
            crate::SyncRefusal::Unsupported,
        )))))
    }

    /// The conflict object `id` in the namespace `ns`, if it holds it: read with the rights
    /// of the namespace, as [`read_content_in`](Self::read_content_in) reads contents. A
    /// conflict lives in the namespace of its path.
    ///
    /// The default holds none: an implementation that keeps no conflicts.
    ///
    /// # Errors
    ///
    /// The refusals of the namespace ([`Refusal::UnknownRegion`](crate::Refusal::UnknownRegion),
    /// [`Refusal::NotReader`](crate::Refusal::NotReader)), [`Error::Failed`] if the store
    /// fails, [`Error::Damaged`] if the object does not decode.
    fn read_conflict_in(
        &self,
        ns: &Namespace,
        id: urd_types::id::ConflictId,
    ) -> impl Future<Output = Result<Option<urd_types::conflict::Conflict>, Error>> + Send {
        let _ = (ns, id);
        std::future::ready(Ok(None))
    }

    /// The conflicts the tree of `at` holds: each path where the sides of a merge disagree,
    /// with its conflict object and why the other side changed it, in the order of paths;
    /// none for a changeset of a ref. One read of the record of the changeset's conflicts,
    /// then one lookup a path, and one read of each changeset of the other side it names,
    /// once (see [`ConflictAt::why`]).
    ///
    /// The default holds none: an implementation that keeps no conflicts.
    ///
    /// # Errors
    ///
    /// [`Error::Unknown`] for a changeset the repository does not know; [`Error::Failed`]
    /// if the store fails, [`Error::Damaged`] if the record or the tree does not decode.
    fn conflicts(
        &self,
        at: ChangesetId,
    ) -> impl Future<Output = Result<Vec<ConflictAt>, Error>> + Send {
        let _ = at;
        std::future::ready(Ok(Vec::new()))
    }

    /// A page of the versions of the change `change`, oldest first: each changeset the
    /// repository made of it, with why, from which version, when and by whom
    /// ([`ChangeVersion`]); at most `limit`, cut to [`MAX_PAGE`]; and whether more follow.
    /// With `after` none, the page starts with the first version, the changeset its author
    /// made, which the first version recorded names; with a revision, it starts after the
    /// version of that revision ([`ChangeVersion::revision`]).
    ///
    /// A change none of whose changesets was amended, rebased or landed has no recorded
    /// version: the page is empty. One scan of the metadata store, and the read of the
    /// first version's changeset.
    ///
    /// The default reads nothing, and answers an empty page: an implementation that keeps
    /// no versions.
    ///
    /// # Errors
    ///
    /// [`Refusal::ZeroLimit`](crate::Refusal::ZeroLimit) for a limit of 0;
    /// [`Error::Failed`] if the store fails, [`Error::Damaged`] if an entry does not
    /// decode.
    fn change_versions(
        &self,
        change: ChangeId,
        after: Option<u64>,
        limit: usize,
    ) -> impl Future<Output = Result<VersionsPage, Error>> + Send {
        let _ = (change, after);
        std::future::ready(if limit == 0 {
            Err(Error::Refused(Refusal::ZeroLimit))
        } else {
            Ok(VersionsPage::default())
        })
    }

    /// Sets the attachment of `subject` of the kind `kind` named `name` to the contents
    /// `content`, for the caller, and gives it as the repository keeps it
    /// ([`Attachment`](crate::Attachment)), with its new version.
    ///
    /// `expected` is the version the caller read, or `None` for an attachment that is not
    /// there yet. The contents must be in the repository, put as a file's
    /// ([`put_contents`](Self::put_contents)), readable, and at most
    /// [`MAX_ATTACHMENT_BYTES`](crate::MAX_ATTACHMENT_BYTES) long. A subject holds at most
    /// [`MAX_ATTACHMENTS`](crate::MAX_ATTACHMENTS); a workspace must be there. The author is
    /// the caller, as the repository knows it, never one the call names; the time is the
    /// repository's.
    ///
    /// One transaction, which logs the write ([`attachment_log`](Self::attachment_log)),
    /// after reading the attachment, the counts of its subject and of its contents, and the
    /// contents' info; a write of the same subject between the read and the write makes it
    /// read again. A server lets a caller who writes a workspace set its attachments, one who
    /// writes the repository those of a change, and one who administers it the repository's.
    ///
    /// # Errors
    ///
    /// [`Refusal::Attachment`](crate::Refusal::Attachment) with
    /// [`AttachmentRefusal`](crate::AttachmentRefusal): another version found, contents the
    /// repository lacks or too long, a subject full, a workspace not there, no caller;
    /// [`Refusal::ChangedDuringCall`](crate::Refusal::ChangedDuringCall) if other writes of
    /// the subject kept coming between its read and its write; [`Error::Failed`] if a store
    /// fails; [`Error::Damaged`] if something stored is wrong. The default keeps no
    /// attachments ([`AttachmentRefusal::NotKept`](crate::AttachmentRefusal::NotKept)).
    fn set_attachment(
        &self,
        subject: &crate::AttachSubject,
        kind: &crate::AttachmentKind,
        name: &crate::AttachmentName,
        content: ContentId,
        expected: Option<u64>,
    ) -> impl Future<Output = Result<crate::Attachment, Error>> + Send {
        let _ = (subject, kind, name, content, expected);
        std::future::ready(Err(attachments_not_kept()))
    }

    /// The attachment of `subject` of the kind `kind` named `name`, if there is one. One
    /// read.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if the store fails; [`Error::Damaged`] if its value does not
    /// decode. The default keeps no attachments.
    fn attachment(
        &self,
        subject: &crate::AttachSubject,
        kind: &crate::AttachmentKind,
        name: &crate::AttachmentName,
    ) -> impl Future<Output = Result<Option<crate::Attachment>, Error>> + Send {
        let _ = (subject, kind, name);
        std::future::ready(Err(attachments_not_kept()))
    }

    /// The attachments of `subject`, of the kind `kind` alone if given, by kind then by
    /// name: at most [`MAX_ATTACHMENTS`](crate::MAX_ATTACHMENTS). One scan. A workspace
    /// that is not there has none.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if the store fails; [`Error::Damaged`] if a value does not decode.
    /// The default keeps no attachments.
    fn attachments(
        &self,
        subject: &crate::AttachSubject,
        kind: Option<&crate::AttachmentKind>,
    ) -> impl Future<Output = Result<Vec<crate::Attachment>, Error>> + Send {
        let _ = (subject, kind);
        std::future::ready(Err(attachments_not_kept()))
    }

    /// Removes the attachment of `subject` of the kind `kind` named `name`, for the caller,
    /// if it is at the version `expected` (at any version for `None`), and gives it as it
    /// was. Its contents stay, as any contents no longer named: the log names them.
    ///
    /// One transaction, which logs the removal.
    ///
    /// # Errors
    ///
    /// [`Refusal::Attachment`](crate::Refusal::Attachment): no such attachment, another
    /// version, no caller; [`Refusal::ChangedDuringCall`](crate::Refusal::ChangedDuringCall);
    /// [`Error::Failed`] if a store fails. The default keeps no attachments.
    fn remove_attachment(
        &self,
        subject: &crate::AttachSubject,
        kind: &crate::AttachmentKind,
        name: &crate::AttachmentName,
        expected: Option<u64>,
    ) -> impl Future<Output = Result<crate::Attachment, Error>> + Send {
        let _ = (subject, kind, name, expected);
        std::future::ready(Err(attachments_not_kept()))
    }

    /// Redacts the attachment of `subject` of the kind `kind` named `name`, for the caller,
    /// for `reason` (1 to [`MAX_REASON`](crate::MAX_REASON) bytes), and says what it did
    /// ([`Redacted`](crate::Redacted)).
    ///
    /// The attachment is removed, if it is there. Every entry of the log that names it, and
    /// every version of its history, keeps who did what and when, and gains who redacted
    /// it, when and why, but no longer names its contents; one more entry logs the
    /// redaction, and one more version, if it has a history. Each of the contents those
    /// entries and the attachment named is deleted: no read by its id finds it
    /// ([`read_content`](Self::read_content), [`has_contents`](Self::has_contents),
    /// [`content_infos`](Self::content_infos), [`withdrawn`](Self::withdrawn)) until its
    /// bytes are put again. Unless another attachment holds it, or a file at a public path
    /// of a changeset, which it walks every changeset's tree to learn: then it is kept, and
    /// the answer says why. An attachment removed before is redacted all the same. Sent
    /// again, it finds nothing left to do.
    ///
    /// One transaction, or one for each 128 contents or 256 entries past those, each with
    /// the versions of its history the entries made; the first removes the attachment and
    /// logs the redaction. Each is made on the conditions
    /// that no attachment came to hold what it deletes, and that no changeset was made known
    /// and no region changed since the walk: else it reads again. A server lets only a
    /// token that administers the repository redact.
    ///
    /// # Errors
    ///
    /// [`Refusal::Attachment`](crate::Refusal::Attachment): no reason or one too long, no
    /// caller, no such attachment and nothing of it in the log;
    /// [`Refusal::ChangedDuringCall`](crate::Refusal::ChangedDuringCall) if the repository
    /// kept changing under it; [`Error::Failed`] if a store fails; [`Error::Damaged`] if
    /// something stored is wrong. The default keeps no attachments.
    fn redact_attachment(
        &self,
        subject: &crate::AttachSubject,
        kind: &crate::AttachmentKind,
        name: &crate::AttachmentName,
        reason: &str,
    ) -> impl Future<Output = Result<crate::Redacted, Error>> + Send {
        let _ = (subject, kind, name, reason);
        std::future::ready(Err(attachments_not_kept()))
    }

    /// A page of the history of the attachment of `subject` of the kind `kind` named
    /// `name`, the newest first: every version it had, each as the transaction of that
    /// version left it ([`AttachmentVersion`](crate::AttachmentVersion)), before the
    /// version `before` if given, at most `limit`, cut to [`MAX_PAGE`].
    ///
    /// A set, a removal and a redaction are each a version, and an attachment removed keeps
    /// its history, which a new set continues. A redaction strips every version of it of
    /// its contents, as it strips the log. The history of a workspace's attachments goes
    /// with it: a workspace made again under its name starts with none. One scan, and one
    /// read more for a page that starts before a version.
    ///
    /// # Errors
    ///
    /// [`Refusal::ZeroLimit`](crate::Refusal::ZeroLimit) for a limit of 0;
    /// [`Refusal::Attachment`](crate::Refusal::Attachment) with
    /// [`AttachmentRefusal::NoSuchVersion`](crate::AttachmentRefusal::NoSuchVersion) if
    /// `before` is no version of its history; [`Error::Failed`] if the store fails;
    /// [`Error::Damaged`] if a version does not decode. The default keeps no attachments.
    fn attachment_history(
        &self,
        subject: &crate::AttachSubject,
        kind: &crate::AttachmentKind,
        name: &crate::AttachmentName,
        before: Option<u64>,
        limit: usize,
    ) -> impl Future<Output = Result<crate::AttachmentHistoryPage, Error>> + Send {
        let _ = (subject, kind, name, before, limit);
        std::future::ready(Err(attachments_not_kept()))
    }

    /// The attachment of `subject` of the kind `kind` named `name` as it was at the version
    /// `version` of its history: the contents a set of that version gave it, its author and
    /// time. Two reads, three for an attachment of a workspace.
    ///
    /// # Errors
    ///
    /// [`Refusal::Attachment`](crate::Refusal::Attachment) with
    /// [`AttachmentRefusal::NoSuchVersion`](crate::AttachmentRefusal::NoSuchVersion) for
    /// a version it never had, a removal or a redaction, and with
    /// [`AttachmentRefusal::Redacted`](crate::AttachmentRefusal::Redacted) for one whose
    /// contents were redacted; [`Error::Failed`] if the store fails; [`Error::Damaged`] if
    /// what it reads does not decode. The default keeps no attachments.
    fn attachment_version(
        &self,
        subject: &crate::AttachSubject,
        kind: &crate::AttachmentKind,
        name: &crate::AttachmentName,
        version: u64,
    ) -> impl Future<Output = Result<crate::Attachment, Error>> + Send {
        let _ = (subject, kind, name, version);
        std::future::ready(Err(attachments_not_kept()))
    }

    /// A page of the log of attachments, the oldest first: what each call did, after the
    /// sequence `after` if given, at most `limit`, cut to [`MAX_PAGE`]. One scan.
    ///
    /// # Errors
    ///
    /// [`Refusal::ZeroLimit`](crate::Refusal::ZeroLimit) for a limit of 0;
    /// [`Error::Failed`] if the store fails; [`Error::Damaged`] if an entry does not decode.
    /// The default logs nothing.
    fn attachment_log(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> impl Future<Output = Result<crate::AttachmentLogPage, Error>> + Send {
        let _ = after;
        std::future::ready(if limit == 0 {
            Err(Error::Refused(Refusal::ZeroLimit))
        } else {
            Ok(crate::AttachmentLogPage::default())
        })
    }
}

/// The refusal of a call on attestations by an implementation that keeps none.
fn not_kept() -> Error {
    Error::Refused(Refusal::Attestation(crate::AttestationRefusal::NotKept))
}

/// The refusal of a call on attachments by an implementation that keeps none.
fn attachments_not_kept() -> Error {
    Error::Refused(Refusal::Attachment(crate::AttachmentRefusal::NotKept))
}

/// The refusal of a call in the namespace of `region`, which the repository does not have.
pub(crate) fn unknown_region(region: &RegionId) -> Error {
    Error::Refused(Refusal::UnknownRegion {
        region: region.clone(),
    })
}

/// The most bytes of files one call of [`commit_files`](RepoApi::commit_files) may carry
/// inline, all its edits together: larger contents are put first
/// ([`put_contents`](RepoApi::put_contents)), and named by their ids.
pub const MAX_INLINE_BYTES: u64 = 4 << 20;

/// The most conflicts a refusal of a revert or a graft names
/// ([`Refusal::Conflicts`](crate::Refusal::Conflicts)): past them, it says more follow.
pub const MAX_CONFLICTS: usize = 1000;

/// The most lines a version of a file may have for a revert or a graft to merge it: a file
/// with more on any side is a conflict
/// ([`MergeConflictKind::TooLarge`](crate::MergeConflictKind::TooLarge)), as the line diff costs
/// more than its length on a file built for it.
pub const MAX_MERGE_LINES: usize = 100_000;

/// The key of `extra` in which a graft records the changeset it was grafted from: the 32
/// bytes of its id.
pub const GRAFT_FROM: &str = "urd.graft.from";

/// Where the changeset of a call that makes its workspace starts.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Base {
    /// A known changeset.
    Changeset(ChangesetId),
    /// The head of a ref, as it is when the call runs.
    Ref(RefName),
}

/// The contents of a file that an edit puts.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Contents {
    /// These bytes, which the call puts in the namespace of the path.
    Bytes(Vec<u8>),
    /// Contents put before, in the namespace of the path, named by their id.
    Id(ContentId),
}

/// What an edit of [`CommitFiles`] does at its path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Edit {
    /// The path holds this file.
    Put {
        /// Its contents.
        contents: Contents,
        /// Its kind.
        kind: FileKind,
    },
    /// The path holds no file: the parent's is deleted.
    Delete,
    /// The path holds the file that `from` holds in the parent, its contents and its kind,
    /// recorded as a copy of it.
    Copy {
        /// The path in the parent.
        from: RepoPath,
    },
}

/// What [`RepoApi::commit_files`] is given: one changeset's edits, and where to make it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitFiles {
    /// The workspace whose head moves to the changeset.
    pub workspace: WorkspaceName,
    /// The version the workspace must be at; 0 for a workspace not made yet, which the call
    /// makes.
    pub expected: u64,
    /// Where the changeset starts, when the call makes the workspace: read only then. None
    /// for a changeset with no parent.
    pub base: Option<Base>,
    /// The edits, by path.
    pub edits: BTreeMap<RepoPath, Edit>,
    /// The message.
    pub message: String,
    /// The author; the caller if none, as [`RepoApi::caller`] names it, with no email.
    pub author: Option<Person>,
    /// The ref to land the workspace onto once the changeset is made, in the same call, as
    /// [`RepoApi::land`] lands its stack, not squashed: none to land nothing.
    pub land: Option<RefName>,
    /// The agent that commits it for the caller, as it names itself, declared, not
    /// checked: the changeset's provenance is then the agent's ([`Agent::provenance`]);
    /// none for no provenance. Boxed, as [`Amend::agent`] is.
    pub agent: Option<Box<Agent>>,
}

/// What [`RepoApi::revert`] is given: the changeset to undo, and where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revert {
    /// The workspace whose head moves to the changeset made.
    pub workspace: WorkspaceName,
    /// The version the workspace must be at; 0 for a workspace not made yet, made with no
    /// head before.
    pub expected: u64,
    /// The changeset to undo.
    pub changeset: ChangesetId,
    /// The parent it is undone against, counted from 1: the first if none.
    pub parent: Option<u32>,
    /// The author; the caller if none, with no email.
    pub author: Option<Person>,
    /// The ref to land the workspace onto once the changeset is made, in the same call, as
    /// [`RepoApi::land`] lands its stack, not squashed: none to land nothing.
    pub land: Option<RefName>,
}

/// What [`RepoApi::graft`] is given: the changeset whose changes to apply, and where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Graft {
    /// The workspace whose head moves to the changeset made.
    pub workspace: WorkspaceName,
    /// The version the workspace must be at; 0 for a workspace not made yet, made with no
    /// head before.
    pub expected: u64,
    /// The changeset whose changes to apply.
    pub changeset: ChangesetId,
    /// The parent its changes are taken against, counted from 1: the first if none, which
    /// a merge must name.
    pub parent: Option<u32>,
    /// The ref to land the workspace onto once the changeset is made, in the same call, as
    /// [`RepoApi::land`] lands its stack, not squashed: none to land nothing.
    pub land: Option<RefName>,
}

/// What a revert or a graft gives: the workspace after it, and the files it merged.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Applied {
    /// The head: the changeset made.
    pub head: ChangesetId,
    /// The version of the workspace with this head.
    pub version: u64,
    /// The files changed on both sides that the merge settled, in the order of paths.
    pub merged: Vec<MergedFile>,
    /// What the land the call asked for did; none if it asked for none.
    pub landed: Option<crate::Landed>,
}

/// What [`RepoApi::commit_files`] did.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Committed {
    /// The head: the changeset made.
    pub head: ChangesetId,
    /// The version of the workspace with this head, before a land moves it.
    pub version: u64,
    /// What the land the call asked for did; none if it asked for none.
    pub landed: Option<crate::Landed>,
}

/// What [`RepoApi::amend`] is given: the changeset of a workspace's stack to make a new
/// version of, and what changes in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Amend {
    /// The workspace whose stack holds the changeset.
    pub workspace: WorkspaceName,
    /// The version the workspace must be at.
    pub expected: u64,
    /// The ref whose history is not amended: the changeset must be one the ref lacks, as
    /// the stack a land onto it would take. None protects nothing: any changeset of the
    /// workspace's first-parent chain is amended, in a repository with no ref to keep.
    pub onto: Option<RefName>,
    /// The changeset to amend: one of the stack, its head or one below.
    pub target: ChangesetId,
    /// The edits, by path, of the files of the changeset's own tree: each path holds what
    /// its edit says, as [`CommitFiles`] edits the head's. A copy is of a file of the
    /// changeset's tree.
    pub edits: BTreeMap<RepoPath, Edit>,
    /// The new message; none keeps the changeset's.
    pub message: Option<String>,
    /// The committer of the new version and of the changesets rebased; the caller if none,
    /// as [`RepoApi::caller`] names it, with no email.
    pub committer: Option<Person>,
    /// The agent that amends it for the caller, as it names itself: the new version's
    /// provenance is then the agent's ([`Agent::provenance`]); with none, the changeset's
    /// is kept. Those rebased above it keep theirs.
    pub agent: Option<Box<Agent>>,
}

/// What [`RepoApi::amend`] did.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Amended {
    /// The changeset amended, as it was.
    pub old: ChangesetId,
    /// Its new version: the same changeset when nothing changed.
    pub new: ChangesetId,
    /// Each changeset above it, oldest first, with the changeset it became.
    pub rebased: Vec<(ChangesetId, ChangesetId)>,
    /// The files the rebase merged, the new version and a changeset above having changed
    /// them, in the order of the stack, then of paths.
    pub merged: Vec<AmendMergedFile>,
    /// The workspace after the amend: at the new version, or the last changeset rebased.
    pub workspace: Workspace,
}

impl Amended {
    /// Whether the amend made a new version: false when the edits left the changeset as it
    /// was, and nothing moved.
    pub fn changed(&self) -> bool {
        self.old != self.new
    }
}

/// A file the rebase of an amend merged: changed by the new version, and by a changeset
/// above it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AmendMergedFile {
    /// The changeset rebased that holds the merge: the last one above that changes the
    /// path, as it became.
    pub changeset: ChangesetId,
    /// Its path.
    pub path: RepoPath,
    /// The highest step of the ladder that settled it; `None` when the merge by lines
    /// settled it alone, or a side's whole file was taken.
    pub step: Option<urd_text::Step>,
}

/// What [`RepoApi::sync`] is given: the workspace whose stack to rebase, and onto what.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncRequest {
    /// The workspace.
    pub workspace: WorkspaceName,
    /// The version the workspace must be at.
    pub expected: u64,
    /// The new base.
    pub onto: SyncOnto,
    /// The committer of the changesets rebased; the caller if none, as
    /// [`RepoApi::caller`] names it, with no email.
    pub committer: Option<Person>,
}

/// What a sync rebases a stack onto.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SyncOnto {
    /// The head of a ref, as the sync reads it; the ref's known resolutions settle what
    /// they can.
    Ref(RefName),
    /// A changeset the repository knows.
    Changeset(ChangesetId),
}

/// What [`RepoApi::sync`] did.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Synced {
    /// The head of the workspace before.
    pub before: Option<ChangesetId>,
    /// The base the stack was on: the newest changeset of the head's first-parent chain
    /// that the new base holds; none if they share none.
    pub base: Option<ChangesetId>,
    /// The new base.
    pub onto: ChangesetId,
    /// Each changeset of the stack, oldest first, with the changeset it became: none when
    /// the stack was on the new base already, or had no changesets.
    pub rebased: Vec<(ChangesetId, ChangesetId)>,
    /// The files the merge settled, changed on both sides, in the order of the stack, then
    /// of paths; each in the last changeset of the stack that changes it.
    pub merged: Vec<AmendMergedFile>,
    /// What does not settle, kept as conflicts, in the order of the stack, then of paths.
    pub conflicts: Vec<SyncConflict>,
    /// The workspace after the sync: at the version it was if nothing moved.
    pub workspace: Workspace,
}

/// A conflict a sync kept: what both sides did to a path, which the merge does not
/// settle, in the changeset of the stack that changes the path last.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SyncConflict {
    /// The changeset rebased whose file change it is.
    pub changeset: ChangesetId,
    /// The conflict object, in the namespace of the path.
    pub conflict: urd_types::id::ConflictId,
    /// The path, how the sides clash, and the context: the files, the hunks, and the
    /// changesets of the new base that touched it ([`Conflict::context`](crate::Conflict)).
    pub about: crate::Conflict,
}

/// A conflict the tree of a changeset holds, as [`RepoApi::conflicts`] answers it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ConflictAt {
    /// Its path.
    pub path: RepoPath,
    /// Its conflict object, in the namespace of the path.
    pub conflict: urd_types::id::ConflictId,
    /// Why the other side changed the path: its changesets that touched it, newest first,
    /// as the sync that held the conflict answered them, each read as the answer reads it.
    /// None where it is not known: a conflict held before syncs kept why, one past those a
    /// sync answers with context ([`MAX_CONTEXT_FILES`](crate::MAX_CONTEXT_FILES)), or one
    /// that no sync held.
    pub why: Vec<crate::OtherChange>,
}

/// Why a version of a change was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum VersionCause {
    /// Its author made it: the first version.
    Commit,
    /// An amend made it, of the version before ([`RepoApi::amend`]).
    Amend,
    /// An amend of a changeset below it rebased it onto the new version.
    Rebase,
    /// A land made it, of the version that landed ([`RepoApi::land`]): rebased onto the
    /// ref, or the same changeset, landed as it was.
    Land,
}

impl VersionCause {
    /// The cause as a word: `commit`, `amend`, `rebase`, `land`.
    pub const fn word(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Amend => "amend",
            Self::Rebase => "rebase",
            Self::Land => "land",
        }
    }
}

/// One version of a change ([`RepoApi::change_versions`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ChangeVersion {
    /// The changeset.
    pub changeset: ChangesetId,
    /// Why it was made.
    pub cause: VersionCause,
    /// The version it was made from; none for the first.
    pub from: Option<ChangesetId>,
    /// When it was made, in milliseconds since the Unix epoch: for the first version, the
    /// time its changeset says it was committed, or written.
    pub millis: i64,
    /// Who made it: the user the engine acted for; for the first version, which no call of
    /// the repository recorded, none (its changeset names its author).
    pub by: Option<String>,
    /// The revision of the transaction that recorded it; 0 for the first version.
    pub revision: u64,
}

/// A page of the versions of a change, oldest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VersionsPage {
    /// The versions, each after the one it was made from.
    pub versions: Vec<ChangeVersion>,
    /// Whether later versions follow the last one: the next page starts after its revision.
    pub more: bool,
}

/// A file a revert or a graft merged: changed since on the workspace's side too.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MergedFile {
    /// Its path.
    pub path: RepoPath,
    /// What each step of the resolver settled in it, in the order of the steps: none when
    /// the line merge was clean by itself.
    pub settled: Vec<Settled>,
}
