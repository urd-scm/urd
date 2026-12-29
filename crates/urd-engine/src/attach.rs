//! Attachments: named contents tied to the repository, to a workspace or to a change, kept in
//! the metadata store with a log of every one set, removed and redacted.
//!
//! An attachment is a plan, notes, the context of a session: what a platform keeps beside the
//! work, outside every tree and every hash, never exported to git. Its subject is the
//! repository, a workspace by its name, or a change by its change id, so that the plan of a
//! change follows it through amends, rebases and landing. Its kind is the platform's to give
//! a meaning to (`plan`, `notes`, `context`); its name tells several of one kind apart. Its
//! contents are stored as any file's, put first and named by their id.
//!
//! Each attachment has a version, that of its key: a write names the version it expects, or
//! that there is none, and is refused if it finds another. A subject holds at most
//! [`MAX_ATTACHMENTS`], each of at most [`MAX_ATTACHMENT_BYTES`]. The author of a write is
//! the user the engine acts for ([`Engine::acting_for`]), which a server sets from the token
//! it checked. Who may write the attachments of which subject is the server's to check, as
//! it knows the caller's token; nothing here enforces it.
//!
//! Each set, removal and redaction is a version of the attachment, the revision of its
//! transaction, kept in its history with who did it, when, and the contents set or
//! removed, in the transaction of the write: the history lists them newest first, and any
//! version a set made reads back as it was. A removed attachment keeps its history, which a
//! new set continues.
//!
//! The attachments of a workspace go when it is deleted, in the same transaction, and the
//! history of each with them; the log keeps its record. A redaction removes an attachment,
//! keeps who did what in its log entries and its history but no longer the contents, and
//! deletes each of its contents, by withdrawing their public copy, unless another
//! attachment or a file at a public path of a changeset holds them. A put of the same bytes
//! makes them readable again: whoever puts the bytes has them.
//!
//! [`Engine::acting_for`]: crate::Engine::acting_for

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Bound;
use std::str::FromStr;

use urd_env::Env;
use urd_meta::{Cond, Entry, KeyRange, MetaBackend, Outcome, Txn, Write, append_key};
use urd_store::ObjectBackend;
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::path::{PathError, RepoPath};

use crate::engine::Engine;
use crate::query::page_limit;
use crate::region_copy::{Changesets, PublicWalk};
use crate::regions::is_user_name;
use crate::state::{
    ATTACHMENT_LOG_PREFIX, KNOWN_KEY, REDACTED_VALUE, REGIONS_KEY, StateError, StateProblem,
    attachment_count_key, attachment_generation_key, attachment_history_prefix, attachment_key,
    attachment_prefix, attachment_use_key, attachment_version_of, attachment_version_prefix,
    attachment_versions_prefix, decode_attachment, decode_attachment_count,
    decode_attachment_entry, decode_attachment_generation, decode_attachment_note,
    decode_attachment_version, encode_attachment, encode_attachment_count, encode_attachment_entry,
    encode_attachment_generation, encode_attachment_note, encode_attachment_version, withdrawn_key,
    workspace_key, workspace_versions_prefix,
};
use crate::{Damage, Error, InvalidWorkspaceName, Refusal, RepoApi, WorkspaceName};

/// The largest contents of an attachment, in bytes: 4 MiB.
pub const MAX_ATTACHMENT_BYTES: u64 = 4 << 20;

/// The most attachments a subject holds.
pub const MAX_ATTACHMENTS: usize = 64;

/// The longest reason of a redaction, in bytes.
pub const MAX_REASON: usize = 4096;

/// How many times a write reads again what another call wrote between its read and its
/// write.
const ATTEMPTS: usize = 16;

/// The most keys one scan or one read of many keys reads.
const SCAN_PAGE: usize = 256;

/// The most contents one transaction of a redaction deletes or keeps.
const CONTENTS_PER_TXN: usize = 128;

/// The most entries of the log one transaction of a redaction rewrites, with the version of
/// the history each made: with the contents, under the limits of a transaction.
const ENTRIES_PER_TXN: usize = 256;

/// The most versions of a deleted workspace's attachments one transaction deletes.
const SWEEP_PER_TXN: usize = 512;

/// What an attachment is tied to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AttachSubject {
    /// The repository.
    Repo,
    /// A workspace, by its name: its attachments go with it.
    Workspace(WorkspaceName),
    /// A change, by its change id, which every version of the change keeps.
    Change(ChangeId),
}

impl fmt::Display for AttachSubject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repo => f.write_str("the repository"),
            Self::Workspace(name) => write!(f, "the workspace {name}"),
            Self::Change(change) => write!(f, "the change {change}"),
        }
    }
}

/// The kind of an attachment (`plan`, `notes`, `context`): 1 to [`MAX_LEN`](Self::MAX_LEN)
/// bytes of lowercase ASCII letters, digits, `.`, `_` and `-`, starting with a letter or a
/// digit, as the name of a workspace. What a kind means is for a platform to say.
///
/// ```
/// use urd_engine::AttachmentKind;
///
/// assert_eq!(AttachmentKind::new("plan")?.as_str(), "plan");
/// assert!(AttachmentKind::new("Plan").is_err());
/// # Ok::<(), urd_engine::InvalidAttachmentKind>(())
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AttachmentKind(String);

/// Why a string is not an [`AttachmentKind`]: the rule of a workspace's name it breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InvalidAttachmentKind(pub InvalidWorkspaceName);

impl AttachmentKind {
    /// The longest kind, in bytes.
    pub const MAX_LEN: usize = WorkspaceName::MAX_LEN;

    /// `plan`: the kind that a land keeps by default.
    pub const PLAN: &'static str = "plan";

    /// Checks `kind` against the rule.
    ///
    /// # Errors
    ///
    /// The first rule broken, as [`WorkspaceName::new`] says it.
    pub fn new(kind: impl Into<String>) -> Result<Self, InvalidAttachmentKind> {
        WorkspaceName::new(kind)
            .map(|kind| Self(kind.as_str().to_owned()))
            .map_err(InvalidAttachmentKind)
    }

    /// [`PLAN`](Self::PLAN).
    pub fn plan() -> Self {
        Self(Self::PLAN.to_owned())
    }

    /// The kind as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for AttachmentKind {
    type Err = InvalidAttachmentKind;

    fn from_str(kind: &str) -> Result<Self, Self::Err> {
        Self::new(kind)
    }
}

impl fmt::Display for AttachmentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for AttachmentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AttachmentKind({:?})", self.0)
    }
}

impl fmt::Display for InvalidAttachmentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            InvalidWorkspaceName::Empty => f.write_str("a kind can't be empty"),
            InvalidWorkspaceName::TooLong { len } => write!(
                f,
                "a kind of {len} bytes, more than {}",
                AttachmentKind::MAX_LEN
            ),
            InvalidWorkspaceName::Start => f.write_str("a kind starts with a letter or a digit"),
            InvalidWorkspaceName::Byte { position } => write!(
                f,
                "byte {position} of a kind is not a lowercase ASCII letter, a digit, `.`, `_` \
                 or `-`"
            ),
        }
    }
}

impl std::error::Error for InvalidAttachmentKind {}

/// The name of an attachment: a path of the repository's rules (components separated by
/// `/`, none empty, `.` or `..`, no byte 0), of at most [`MAX_LEN`](Self::MAX_LEN) bytes.
///
/// ```
/// use urd_engine::AttachmentName;
///
/// assert_eq!(AttachmentName::new("plans/first.md")?.as_str(), "plans/first.md");
/// assert!(AttachmentName::new("/plan.md").is_err());
/// # Ok::<(), urd_engine::InvalidAttachmentName>(())
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AttachmentName(String);

/// Why a string is not an [`AttachmentName`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InvalidAttachmentName {
    /// Longer than [`AttachmentName::MAX_LEN`] bytes.
    TooLong {
        /// Its length, in bytes.
        len: usize,
    },
    /// Not a path, as [`RepoPath::new`] says.
    Path(PathError),
}

impl AttachmentName {
    /// The longest name, in bytes.
    pub const MAX_LEN: usize = 255;

    /// Checks `name` against the rule.
    ///
    /// # Errors
    ///
    /// The length first, then the first rule of a path broken.
    pub fn new(name: impl Into<String>) -> Result<Self, InvalidAttachmentName> {
        let name = name.into();
        if name.len() > Self::MAX_LEN {
            return Err(InvalidAttachmentName::TooLong { len: name.len() });
        }
        RepoPath::new(&name).map_err(InvalidAttachmentName::Path)?;
        Ok(Self(name))
    }

    /// The name as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for AttachmentName {
    type Err = InvalidAttachmentName;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::new(name)
    }
}

impl fmt::Display for AttachmentName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for AttachmentName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AttachmentName({:?})", self.0)
    }
}

impl fmt::Display for InvalidAttachmentName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong { len } => write!(
                f,
                "a name of {len} bytes, more than {}",
                AttachmentName::MAX_LEN
            ),
            Self::Path(error) => write!(f, "not a name of the rules of a path: {error}"),
        }
    }
}

impl std::error::Error for InvalidAttachmentName {}

/// An attachment as the repository keeps it. Times are milliseconds since the Unix epoch,
/// as the clock of the engine said.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Attachment {
    /// What it is tied to.
    pub subject: AttachSubject,
    /// Its kind.
    pub kind: AttachmentKind,
    /// Its name.
    pub name: AttachmentName,
    /// The id of its contents.
    pub content: ContentId,
    /// The length of its contents, in bytes.
    pub size: u64,
    /// Its version: what a write that replaces or removes it expects. It is the sequence of
    /// the entry of the log that set it.
    pub version: u64,
    /// Who set it last: the user the engine acted for.
    pub by: String,
    /// When.
    pub millis: i64,
}

/// What a call did to attachments, as its entry of the log says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AttachmentAction {
    /// Set, or set again.
    Set,
    /// Removed.
    Removed,
    /// Removed with its workspace, as it was deleted.
    WentWithWorkspace,
    /// Redacted.
    Redacted,
}

/// Who redacted an attachment, when and why.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Redaction {
    /// The user the engine acted for.
    pub by: String,
    /// When, in milliseconds since the Unix epoch.
    pub millis: i64,
    /// Why, as they said it.
    pub reason: String,
}

/// An attachment as an entry of the log names it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LoggedAttachment {
    /// Its kind.
    pub kind: AttachmentKind,
    /// Its name.
    pub name: AttachmentName,
    /// The version of it the entry made: the sequence of the entry, which its history
    /// ([`RepoApi::attachment_history`]) names too.
    pub version: u64,
    /// The contents set or removed; `None` once redacted.
    pub content: Option<ContentId>,
    /// Who redacted it, when and why, once it is.
    pub redaction: Option<Redaction>,
}

/// An entry of the log of attachments: what one call did.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AttachmentLogEntry {
    /// Its place in the log: the revision of the transaction that wrote it. The entries of
    /// the log grow with it.
    pub sequence: u64,
    /// What was done.
    pub action: AttachmentAction,
    /// The subject of the attachments.
    pub subject: AttachSubject,
    /// Who did it: the user the engine acted for, if any. A deletion of a workspace may
    /// act for no one.
    pub by: Option<String>,
    /// When.
    pub millis: i64,
    /// The attachments, by kind then by name: one, but for a workspace deleted, which names
    /// every attachment that went with it.
    pub attachments: Vec<LoggedAttachment>,
}

/// One version of an attachment, as its history keeps it: what the transaction of that
/// version did to it ([`RepoApi::attachment_history`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AttachmentVersion {
    /// The version: the revision of the transaction, the sequence of its entry of the log.
    pub version: u64,
    /// What was done: set, removed or redacted. A workspace deleted takes the history of
    /// its attachments with it, so no history says one went with its workspace.
    pub action: AttachmentAction,
    /// Who did it: the user the engine acted for.
    pub by: String,
    /// When, in milliseconds since the Unix epoch.
    pub millis: i64,
    /// The contents set or removed; `None` for a redaction, and once redacted.
    pub content: Option<ContentId>,
    /// Their length, in bytes; `None` with no contents.
    pub size: Option<u64>,
    /// Who redacted it, when and why: for a version redacted, and for the redaction itself.
    pub redaction: Option<Redaction>,
}

/// A page of the history of an attachment, the newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct AttachmentHistoryPage {
    /// The versions of the page, each older than the one before.
    pub versions: Vec<AttachmentVersion>,
    /// Whether older ones follow: ask again before the version of the last.
    pub more: bool,
}

/// A page of the log of attachments, the oldest first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct AttachmentLogPage {
    /// The entries of the page.
    pub entries: Vec<AttachmentLogEntry>,
    /// Whether more follow: ask again after the sequence of the last.
    pub more: bool,
}

/// Why the contents of a redacted attachment are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KeptBy {
    /// This many other attachments hold them.
    Attachments(u64),
    /// A file at a public path of a changeset holds them.
    Files,
}

/// What became of one of the contents of a redacted attachment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RedactedContent {
    /// The contents.
    pub content: ContentId,
    /// Why they are kept; `None` if they are deleted, and no read by their id finds them.
    pub kept: Option<KeptBy>,
}

/// What a redaction did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Redacted {
    /// The attachment as it was, if it was there: a redaction also strips the log of one
    /// removed before.
    pub attachment: Option<Attachment>,
    /// How many entries of the log no longer name its contents.
    pub entries: usize,
    /// Each of the contents its log and itself named, by id: deleted, or kept and why.
    pub contents: Vec<RedactedContent>,
}

/// Which attachments of a workspace a land keeps for its change
/// ([`keep_attachments`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum KeepAttachments {
    /// Those of the kind [`AttachmentKind::PLAN`]: the default.
    #[default]
    Plans,
    /// Every one.
    All,
}

/// Why a call on attachments is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AttachmentRefusal {
    /// The implementation keeps no attachments: the default of each call.
    NotKept,
    /// The engine acts for no one: a write names its author.
    NoUser,
    /// The user the engine acts for has a name that breaks the rules of a user (see
    /// [`is_user_name`](crate::is_user_name)).
    BadUser {
        /// The name.
        user: String,
    },
    /// The repository does not hold the contents, or holds them redacted: put them first.
    MissingContent {
        /// Their id.
        content: ContentId,
    },
    /// Contents longer than [`MAX_ATTACHMENT_BYTES`].
    TooLarge {
        /// Their length, in bytes.
        size: u64,
        /// The most they may be.
        max: u64,
    },
    /// A new attachment of a subject that holds [`MAX_ATTACHMENTS`] already.
    TooMany {
        /// The most a subject holds.
        max: usize,
    },
    /// An attachment of a workspace that is not there.
    NoWorkspace {
        /// Its name.
        name: WorkspaceName,
    },
    /// No such attachment: nothing to remove or to redact.
    Missing {
        /// The subject.
        subject: AttachSubject,
        /// The kind.
        kind: AttachmentKind,
        /// The name.
        name: AttachmentName,
    },
    /// A write that expected another version of the attachment: `None` for none there.
    Conflict {
        /// The version the call expected.
        expected: Option<u64>,
        /// The version found.
        found: Option<u64>,
    },
    /// A redaction without a reason.
    NoReason,
    /// A reason longer than [`MAX_REASON`] bytes.
    ReasonTooLong {
        /// Its length, in bytes.
        len: usize,
        /// The most it may be.
        max: usize,
    },
    /// A write of an attachment of the repository, or a redaction, by a caller whose token
    /// does not administer the repository: a server's refusal, which an engine in the
    /// caller's process never gives.
    NotAdmin,
    /// A read of a version that is none of the attachment's history with contents: one it
    /// never had, a removal, a redaction, or one of a workspace deleted since.
    NoSuchVersion {
        /// The version asked for.
        version: u64,
    },
    /// A read of a version whose contents were redacted: who did, when and why.
    Redacted(Redaction),
}

impl fmt::Display for AttachmentRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotKept => f.write_str("the repository keeps no attachments"),
            Self::NoUser => f.write_str("an attachment names who set it, and the call has no one"),
            Self::BadUser { user } => write!(
                f,
                "the user {user:?} breaks the rules of a user: 1 to 255 bytes, no comma, no \
                 control character"
            ),
            Self::MissingContent { content } => write!(
                f,
                "the repository does not hold the contents {content}: put them first"
            ),
            Self::TooLarge { size, max } => {
                write!(f, "contents of {size} bytes, more than {max}")
            }
            Self::TooMany { max } => {
                write!(f, "the subject holds {max} attachments, the most it may")
            }
            Self::NoWorkspace { name } => write!(f, "no workspace {name}"),
            Self::Missing {
                subject,
                kind,
                name,
            } => write!(f, "no attachment {kind} {name} of {subject}"),
            Self::Conflict { expected, found } => {
                let version = |version: &Option<u64>| match version {
                    Some(version) => format!("version {version}"),
                    None => "none".to_owned(),
                };
                write!(
                    f,
                    "the attachment is at {}, not at {} as the call expected",
                    version(found),
                    version(expected)
                )
            }
            Self::NoReason => f.write_str("a redaction says why"),
            Self::ReasonTooLong { len, max } => {
                write!(f, "a reason of {len} bytes, more than {max}")
            }
            Self::NotAdmin => f.write_str(
                "only a token that administers the repository writes its own attachments or \
                 redacts one",
            ),
            Self::NoSuchVersion { version } => {
                write!(f, "the attachment has no version {version} with contents")
            }
            Self::Redacted(redaction) => write!(
                f,
                "that version of the attachment was redacted by {}: {}",
                redaction.by, redaction.reason
            ),
        }
    }
}

impl std::error::Error for AttachmentRefusal {}

/// The refusal `why`.
fn refused(why: AttachmentRefusal) -> Error {
    Error::Refused(Refusal::Attachment(why))
}

/// The user `engine` acts for, who writes an attachment.
fn author<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
) -> Result<String, Error> {
    let user = engine
        .actor()
        .ok_or_else(|| refused(AttachmentRefusal::NoUser))?;
    if !is_user_name(user) {
        return Err(refused(AttachmentRefusal::BadUser {
            user: user.to_owned(),
        }));
    }
    Ok(user.to_owned())
}

/// A count of attachments, of a subject or of a content, as read: none if its key is not
/// there.
struct Count {
    /// Its key.
    key: Vec<u8>,
    /// How many.
    n: u64,
    /// The version of its key, if it is there.
    version: Option<u64>,
}

impl Count {
    /// The count at `key`, from its entry.
    fn of(key: Vec<u8>, entry: Option<Entry>) -> Result<Self, StateError> {
        Ok(match entry {
            None => Self {
                key,
                n: 0,
                version: None,
            },
            Some(entry) => Self {
                n: decode_attachment_count(&key, &entry.value)?,
                version: Some(entry.version),
                key,
            },
        })
    }

    /// The condition that it is as read.
    fn condition(&self) -> Cond {
        condition(&self.key, self.version)
    }

    /// The write that makes it `count`: the key removed for none.
    fn write(&self, count: u64) -> Write {
        if count == 0 {
            Write::Delete(self.key.clone())
        } else {
            Write::Put(self.key.clone(), encode_attachment_count(count))
        }
    }
}

/// The condition that `key` is at `version`, or not there for `None`.
fn condition(key: &[u8], version: Option<u64>) -> Cond {
    match version {
        Some(version) => Cond::VersionEq(key.to_vec(), version),
        None => Cond::Absent(key.to_vec()),
    }
}

/// The entries of `keys`, read a page at a time.
async fn read_keys<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    keys: &[Vec<u8>],
) -> Result<Vec<Option<Entry>>, Error> {
    Ok(read_keys_at(engine, keys).await?.1)
}

/// The entries of `keys`, read a page at a time, and the revision of the last page read.
async fn read_keys_at<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    keys: &[Vec<u8>],
) -> Result<(u64, Vec<Option<Entry>>), Error> {
    let mut entries = Vec::with_capacity(keys.len());
    let mut revision = 0;
    for part in keys.chunks(SCAN_PAGE) {
        let read = engine
            .meta
            .get_many(part.to_vec())
            .await
            .map_err(Error::meta)?;
        revision = read.revision;
        entries.extend(read.value);
    }
    Ok((revision, entries))
}

/// The counts of the attachments of each of `contents`, in their order.
async fn uses<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    contents: &[ContentId],
) -> Result<Vec<Count>, Error> {
    let keys: Vec<Vec<u8>> = contents.iter().map(|&c| attachment_use_key(c)).collect();
    let entries = read_keys(engine, &keys).await?;
    keys.into_iter()
        .zip(entries)
        .map(|(key, entry)| Count::of(key, entry).map_err(Error::from))
        .collect()
}

/// The length of the contents `content`, which the repository must hold, readable, and
/// which must be no longer than [`MAX_ATTACHMENT_BYTES`].
async fn size_of<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    content: ContentId,
) -> Result<u64, Error> {
    let infos = RepoApi::content_infos(engine, &[content]).await?;
    match infos.into_iter().next().flatten() {
        None => Err(refused(AttachmentRefusal::MissingContent { content })),
        Some(info) if info.size > MAX_ATTACHMENT_BYTES => {
            Err(refused(AttachmentRefusal::TooLarge {
                size: info.size,
                max: MAX_ATTACHMENT_BYTES,
            }))
        }
        Some(info) => Ok(info.size),
    }
}

/// The writes that log `entry`: appended to the log, and noted under the history of each of
/// its attachments, with the place of the version it makes in the history (`None` for an
/// entry that makes none there).
fn logged(entry: &AttachmentLogEntry, place: Option<u64>) -> Vec<Write> {
    let mut writes = vec![Write::Append {
        prefix: ATTACHMENT_LOG_PREFIX.to_vec(),
        value: encode_attachment_entry(entry),
    }];
    writes.extend(entry.attachments.iter().map(|item| Write::Append {
        prefix: attachment_history_prefix(&entry.subject, &item.kind, &item.name),
        value: encode_attachment_note(place),
    }));
    writes
}

/// Where the versions of an attachment are kept: the prefix of their keys, under the
/// generation of its subject, with the conditions that the generation is as read and the
/// write that makes it, for a workspace that had none.
struct Lineage {
    /// The prefix of the keys of its versions.
    versions: Vec<u8>,
    /// That the generation is as read.
    conditions: Vec<Cond>,
    /// The write of a new generation.
    writes: Vec<Write>,
}

impl Lineage {
    /// The write of the version `version` of the attachment, at the place after `newest`.
    fn version(&self, newest: u64, version: &AttachmentVersion) -> Write {
        Write::Append {
            prefix: attachment_version_prefix(&self.versions, newest + 1),
            value: encode_attachment_version(version),
        }
    }
}

/// The key of the generation of the history of `subject`'s attachments: a workspace's
/// alone, as a workspace made again under a name starts its history again. The repository
/// and a change have one generation, 0.
fn generation_key(subject: &AttachSubject) -> Option<Vec<u8>> {
    match subject {
        AttachSubject::Workspace(name) => Some(attachment_generation_key(name)),
        AttachSubject::Repo | AttachSubject::Change(_) => None,
    }
}

/// Where the versions of the attachment `kind` `name` of `subject` are kept, from the entry
/// of the key of its subject's generation, read at the revision `revision`: for a
/// workspace that has no generation, a new one, `revision`, if `make`, and else none.
///
/// A new generation is the revision of a read that found the workspace there: later than
/// the deletion of any workspace of the name before it, whose versions are under
/// generations earlier than their deletion.
fn lineage(
    subject: &AttachSubject,
    kind: &AttachmentKind,
    name: &AttachmentName,
    generation: Option<Entry>,
    revision: u64,
    make: bool,
) -> Result<Option<Lineage>, Error> {
    let Some(key) = generation_key(subject) else {
        return Ok(Some(Lineage {
            versions: attachment_versions_prefix(subject, 0, kind, name),
            conditions: Vec::new(),
            writes: Vec::new(),
        }));
    };
    Ok(match generation {
        Some(entry) => Some(Lineage {
            versions: attachment_versions_prefix(
                subject,
                decode_attachment_generation(&key, &entry.value)?,
                kind,
                name,
            ),
            conditions: vec![Cond::VersionEq(key, entry.version)],
            writes: Vec::new(),
        }),
        None if make => Some(Lineage {
            versions: attachment_versions_prefix(subject, revision, kind, name),
            conditions: vec![Cond::Absent(key.clone())],
            writes: vec![Write::Put(key, encode_attachment_generation(revision))],
        }),
        None => None,
    })
}

/// The place of the newest version under `versions`: 0 for none. A write reads it after the
/// count of its subject, on whose version it is made: another write of the subject between
/// changes the count, and the write reads again.
async fn newest_place<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    versions: &[u8],
) -> Result<u64, Error> {
    let read = engine
        .meta
        .scan(KeyRange::prefix(versions), 1)
        .await
        .map_err(Error::meta)?;
    match read.value.first() {
        None => Ok(0),
        Some((key, _)) => attachment_version_of(versions, key)
            .map(|(place, _)| place)
            .ok_or_else(|| Error::damaged(Damage::LogEntry { key: key.clone() })),
    }
}

/// The refusal of a read of the version `version`, which is none with contents.
fn no_such_version(version: u64) -> Error {
    refused(AttachmentRefusal::NoSuchVersion { version })
}

/// What a set reads, and the conditions that it is as read: the attachment there, the counts
/// of its subject and of its contents, whether its contents are withdrawn, the version of
/// its workspace, and the generation of its workspace's history.
struct ForSet {
    /// The attachment there, if any.
    old: Option<Attachment>,
    /// The count of the attachments of its subject.
    count: Count,
    /// The count of the attachments that hold its contents.
    used: Count,
    /// That each read is as it was.
    conditions: Vec<Cond>,
    /// The entry of the generation of its workspace's history, if any.
    generation: Option<Entry>,
    /// The revision of the read.
    revision: u64,
}

/// What a set of the attachment at `key` of `subject` to `content` reads.
async fn read_for_set<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    subject: &AttachSubject,
    key: &[u8],
    content: ContentId,
) -> Result<ForSet, Error> {
    let count_key = attachment_count_key(subject);
    let workspace = match subject {
        AttachSubject::Workspace(name) => Some((name, workspace_key(name))),
        _ => None,
    };
    let mut keys = vec![
        key.to_vec(),
        count_key.clone(),
        attachment_use_key(content),
        withdrawn_key(content),
    ];
    if let Some((name, ws_key)) = &workspace {
        keys.extend([ws_key.clone(), attachment_generation_key(name)]);
    }
    let (revision, read) = read_keys_at(engine, &keys).await?;
    let mut read = read.into_iter();
    let (record, count, used, withdrawn) = (read.next(), read.next(), read.next(), read.next());
    let mut conditions = Vec::new();
    if let Some((name, ws_key)) = &workspace {
        let Some(entry) = read.next().flatten() else {
            return Err(refused(AttachmentRefusal::NoWorkspace {
                name: (*name).clone(),
            }));
        };
        conditions.push(Cond::VersionEq(ws_key.clone(), entry.version));
    }
    let generation = read.next().flatten();
    let old = record
        .flatten()
        .map(|entry| decode_attachment(key, &entry.value, entry.version))
        .transpose()?;
    let count = Count::of(count_key, count.flatten())?;
    let used = Count::of(attachment_use_key(content), used.flatten())?;
    conditions.extend([
        condition(key, old.as_ref().map(|old| old.version)),
        count.condition(),
        used.condition(),
        condition(
            &withdrawn_key(content),
            withdrawn.flatten().map(|entry| entry.version),
        ),
    ]);
    Ok(ForSet {
        old,
        count,
        used,
        conditions,
        generation,
        revision,
    })
}

/// See [`RepoApi::set_attachment`](crate::RepoApi::set_attachment).
pub(crate) async fn set<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    subject: &AttachSubject,
    kind: &AttachmentKind,
    name: &AttachmentName,
    content: ContentId,
    expected: Option<u64>,
) -> Result<Attachment, Error> {
    let by = author(engine)?;
    let key = attachment_key(subject, kind, name);
    for _ in 0..ATTEMPTS {
        let size = size_of(engine, content).await?;
        let ForSet {
            old,
            count,
            used,
            mut conditions,
            generation,
            revision,
        } = read_for_set(engine, subject, &key, content).await?;
        let found = old.as_ref().map(|old| old.version);
        if found != expected {
            return Err(refused(AttachmentRefusal::Conflict { expected, found }));
        }
        if old.is_none() && count.n >= MAX_ATTACHMENTS as u64 {
            return Err(refused(AttachmentRefusal::TooMany {
                max: MAX_ATTACHMENTS,
            }));
        }
        let attachment = Attachment {
            subject: subject.clone(),
            kind: kind.clone(),
            name: name.clone(),
            content,
            size,
            version: 0,
            by: by.clone(),
            millis: engine.millis(),
        };
        let mut writes = vec![
            Write::Put(key.clone(), encode_attachment(&attachment)),
            // Put again even when the count stays: writes of one subject are one after the
            // other, and a deletion of its workspace finds every one.
            count.write((count.n + u64::from(old.is_none())).max(1)),
        ];
        match &old {
            Some(old) if old.content == content => {}
            _ => writes.push(used.write(used.n + 1)),
        }
        if let Some(old) = old.as_ref().filter(|old| old.content != content) {
            let before = uses(engine, &[old.content]).await?.remove(0);
            conditions.push(before.condition());
            writes.push(before.write(before.n.saturating_sub(1)));
        }
        // Read after the count of the subject, as `newest_place` says.
        let lineage = lineage(subject, kind, name, generation, revision, true)?
            .ok_or_else(|| Error::damaged(Damage::LogEntry { key: key.clone() }))?;
        let newest = newest_place(engine, &lineage.versions).await?;
        writes.push(lineage.version(
            newest,
            &AttachmentVersion {
                version: 0,
                action: AttachmentAction::Set,
                by: by.clone(),
                millis: attachment.millis,
                content: Some(content),
                size: Some(size),
                redaction: None,
            },
        ));
        conditions.extend(lineage.conditions);
        writes.extend(lineage.writes);
        writes.extend(logged(
            &AttachmentLogEntry {
                sequence: 0,
                action: AttachmentAction::Set,
                subject: subject.clone(),
                by: Some(by.clone()),
                millis: attachment.millis,
                attachments: vec![LoggedAttachment {
                    kind: kind.clone(),
                    name: name.clone(),
                    version: 0,
                    content: Some(content),
                    redaction: None,
                }],
            },
            Some(newest + 1),
        ));
        match engine
            .meta
            .txn(Txn::new(conditions, writes))
            .await
            .map_err(Error::meta)?
        {
            Outcome::Committed { revision } => {
                return Ok(Attachment {
                    version: revision,
                    ..attachment
                });
            }
            // Another write meanwhile: read again.
            Outcome::Conflict { .. } => {}
        }
    }
    Err(Error::Refused(Refusal::ChangedDuringCall))
}

/// See [`RepoApi::attachment`](crate::RepoApi::attachment).
pub(crate) async fn get<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    subject: &AttachSubject,
    kind: &AttachmentKind,
    name: &AttachmentName,
) -> Result<Option<Attachment>, Error> {
    let key = attachment_key(subject, kind, name);
    let read = engine.meta.get(&key).await.map_err(Error::meta)?;
    Ok(read
        .value
        .map(|entry| decode_attachment(&key, &entry.value, entry.version))
        .transpose()?)
}

/// See [`RepoApi::attachments`](crate::RepoApi::attachments).
pub(crate) async fn list<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    subject: &AttachSubject,
    kind: Option<&AttachmentKind>,
) -> Result<Vec<Attachment>, Error> {
    let prefix = attachment_prefix(subject, kind);
    let end = KeyRange::prefix(&prefix).end;
    let mut start = Bound::Included(prefix);
    let mut found = Vec::new();
    loop {
        let read = engine
            .meta
            .scan(KeyRange::new(start, end.clone()), SCAN_PAGE)
            .await
            .map_err(Error::meta)?;
        let more = read.value.len() == SCAN_PAGE;
        let mut last = None;
        for (key, entry) in read.value {
            found.push(decode_attachment(&key, &entry.value, entry.version)?);
            last = Some(key);
        }
        match (more, last) {
            (true, Some(key)) => start = Bound::Excluded(key),
            _ => return Ok(found),
        }
    }
}

/// See [`RepoApi::remove_attachment`](crate::RepoApi::remove_attachment).
pub(crate) async fn remove<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    subject: &AttachSubject,
    kind: &AttachmentKind,
    name: &AttachmentName,
    expected: Option<u64>,
) -> Result<Attachment, Error> {
    let by = author(engine)?;
    let key = attachment_key(subject, kind, name);
    let count_key = attachment_count_key(subject);
    let mut keys = vec![key.clone(), count_key.clone()];
    keys.extend(generation_key(subject));
    for _ in 0..ATTEMPTS {
        let (revision, read) = read_keys_at(engine, &keys).await?;
        let mut read = read.into_iter();
        let (record, count) = (read.next().flatten(), read.next().flatten());
        let generation = read.next().flatten();
        let Some(old) = record
            .map(|entry| decode_attachment(&key, &entry.value, entry.version))
            .transpose()?
        else {
            return Err(refused(AttachmentRefusal::Missing {
                subject: subject.clone(),
                kind: kind.clone(),
                name: name.clone(),
            }));
        };
        if let Some(expected) = expected
            && expected != old.version
        {
            return Err(refused(AttachmentRefusal::Conflict {
                expected: Some(expected),
                found: Some(old.version),
            }));
        }
        let count = Count::of(count_key.clone(), count)?;
        let used = uses(engine, &[old.content]).await?.remove(0);
        let millis = engine.millis();
        // An attachment there was set in its workspace as it is: the workspace is there.
        let lineage = lineage(subject, kind, name, generation, revision, true)?
            .ok_or_else(|| Error::damaged(Damage::LogEntry { key: key.clone() }))?;
        let newest = newest_place(engine, &lineage.versions).await?;
        let mut writes = vec![
            Write::Delete(key.clone()),
            count.write(count.n.saturating_sub(1)),
            used.write(used.n.saturating_sub(1)),
            lineage.version(
                newest,
                &AttachmentVersion {
                    version: 0,
                    action: AttachmentAction::Removed,
                    by: by.clone(),
                    millis,
                    content: Some(old.content),
                    size: Some(old.size),
                    redaction: None,
                },
            ),
        ];
        writes.extend(lineage.writes);
        writes.extend(logged(
            &AttachmentLogEntry {
                sequence: 0,
                action: AttachmentAction::Removed,
                subject: subject.clone(),
                by: Some(by.clone()),
                millis,
                attachments: vec![LoggedAttachment {
                    kind: kind.clone(),
                    name: name.clone(),
                    version: 0,
                    content: Some(old.content),
                    redaction: None,
                }],
            },
            Some(newest + 1),
        ));
        let mut conditions = vec![
            condition(&key, Some(old.version)),
            count.condition(),
            used.condition(),
        ];
        conditions.extend(lineage.conditions);
        match engine
            .meta
            .txn(Txn::new(conditions, writes))
            .await
            .map_err(Error::meta)?
        {
            Outcome::Committed { .. } => return Ok(old),
            Outcome::Conflict { .. } => {}
        }
    }
    Err(Error::Refused(Refusal::ChangedDuringCall))
}

/// What a deletion of a workspace adds to its transaction to take the workspace's
/// attachments with it.
pub(crate) struct Going {
    /// The conditions that the attachments are as read.
    pub(crate) conditions: Vec<Cond>,
    /// The writes that remove them and log it.
    pub(crate) writes: Vec<Write>,
}

/// What a deletion of the workspace `name` by `by` at `millis` adds to its transaction:
/// every attachment of the workspace removed, the counts of their contents lowered, and one
/// entry of the log that names them all. On the condition that the count of the
/// workspace's attachments is as read: every write of one puts it again.
pub(crate) async fn going_with<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &WorkspaceName,
    by: Option<&str>,
    millis: i64,
) -> Result<Going, Error> {
    let subject = AttachSubject::Workspace(name.clone());
    let count_key = attachment_count_key(&subject);
    let generation_key = attachment_generation_key(name);
    let mut read = read_keys(engine, &[count_key.clone(), generation_key.clone()])
        .await?
        .into_iter();
    let (entry, generation) = (read.next().flatten(), read.next().flatten());
    let count = Count::of(count_key, entry)?;
    let mut going = Going {
        conditions: vec![
            count.condition(),
            condition(&generation_key, generation.as_ref().map(|g| g.version)),
        ],
        writes: Vec::new(),
    };
    // The history of its attachments goes with it: without its generation, no read finds
    // it, and `sweep` deletes it after.
    if generation.is_some() {
        going.writes.push(Write::Delete(generation_key));
    }
    if count.version.is_none() {
        return Ok(going);
    }
    let attachments = list(engine, &subject, None).await?;
    let mut held: BTreeMap<ContentId, u64> = BTreeMap::new();
    for attachment in &attachments {
        *held.entry(attachment.content).or_default() += 1;
    }
    let contents: Vec<ContentId> = held.keys().copied().collect();
    for (used, gone) in uses(engine, &contents)
        .await?
        .into_iter()
        .zip(held.values())
    {
        going.conditions.push(used.condition());
        going.writes.push(used.write(used.n.saturating_sub(*gone)));
    }
    going.writes.push(count.write(0));
    going.writes.extend(
        attachments
            .iter()
            .map(|a| Write::Delete(attachment_key(&subject, &a.kind, &a.name))),
    );
    going.writes.extend(logged(
        &AttachmentLogEntry {
            sequence: 0,
            action: AttachmentAction::WentWithWorkspace,
            subject,
            by: by.map(str::to_owned),
            millis,
            attachments: attachments
                .into_iter()
                .map(|a| LoggedAttachment {
                    kind: a.kind,
                    name: a.name,
                    version: 0,
                    content: Some(a.content),
                    redaction: None,
                })
                .collect(),
        },
        None,
    ));
    Ok(going)
}

/// Deletes the versions of the attachments of every workspace named `name` deleted before
/// the revision `deleted`, a transaction of [`SWEEP_PER_TXN`] at a time: what a deletion of
/// the workspace at `deleted` does once done. No read finds them since: their generations
/// are earlier than their workspace's deletion, and gone with it. Those of a workspace made
/// again since are under a later generation, and stay.
///
/// # Errors
///
/// If the store fails: what is left is deleted by the next deletion of a workspace of the
/// name.
pub(crate) async fn sweep<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    name: &WorkspaceName,
    deleted: u64,
) -> Result<(), Error> {
    let prefix = workspace_versions_prefix(name);
    let end = [&prefix[..], &deleted.to_be_bytes()].concat();
    loop {
        let range = KeyRange::new(
            Bound::Included(prefix.clone()),
            Bound::Excluded(end.clone()),
        );
        let read = engine
            .meta
            .scan(range, SWEEP_PER_TXN)
            .await
            .map_err(Error::meta)?;
        let more = read.value.len() == SWEEP_PER_TXN;
        if read.value.is_empty() {
            return Ok(());
        }
        let writes = read
            .value
            .into_iter()
            .map(|(key, _)| Write::Delete(key))
            .collect();
        engine
            .meta
            .txn(Txn::new(Vec::new(), writes))
            .await
            .map_err(Error::meta)?;
        if !more {
            return Ok(());
        }
    }
}

/// The walk of the public paths of every changeset for some contents: which of them a file
/// holds, as the copy of a region's history finds them.
struct HistoryWalk {
    /// The contents looked for.
    wanted: BTreeSet<ContentId>,
    /// Those a public path holds.
    used: BTreeSet<ContentId>,
    /// The walk, which meets each directory once.
    walk: PublicWalk,
    /// The changesets walked.
    read: BTreeSet<ChangesetId>,
    /// The version of [`KNOWN_KEY`] read before the last changesets were listed.
    known: Option<u64>,
    /// The version of the regions the walk knows the public paths of.
    regions: Option<u64>,
}

impl HistoryWalk {
    /// A walk for `wanted`, with the regions as they are now, before any changeset.
    async fn new<E: Env, O: ObjectBackend, M: MetaBackend>(
        engine: &Engine<E, O, M>,
        wanted: BTreeSet<ContentId>,
    ) -> Result<Self, Error> {
        let (regions, version) = engine.read_regions().await?;
        Ok(Self {
            wanted,
            used: BTreeSet::new(),
            walk: PublicWalk::new(&regions),
            read: BTreeSet::new(),
            known: None,
            regions: version,
        })
    }

    /// Walks every changeset known as [`KNOWN_KEY`] is at `known`, that it did not walk.
    async fn catch_up<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
        known: Option<u64>,
    ) -> Result<(), Error> {
        self.known = known;
        let mut changesets = Changesets::after(None);
        loop {
            let page = changesets.next_page(engine).await?;
            if page.is_empty() {
                return Ok(());
            }
            for changeset in page {
                if self.used.len() == self.wanted.len() {
                    // Every one is held: nothing more to learn.
                    return Ok(());
                }
                if !self.read.insert(changeset) {
                    continue;
                }
                let root = engine.tree_of(changeset).await?;
                self.walk
                    .uses(engine, root, &self.wanted, &mut self.used)
                    .await?;
            }
        }
    }
}

/// An attachment's state, as a redaction reads it.
struct Redactable {
    /// The attachment, if it is there.
    record: Option<Attachment>,
    /// The count of its subject's attachments.
    count: Count,
    /// Whether its history notes any entry.
    known: bool,
    /// The entries of its history that still name contents of it.
    targets: Vec<AttachmentLogEntry>,
    /// The place of the version each entry made, by the entry's sequence: those of a
    /// workspace deleted since are no longer there.
    places: BTreeMap<u64, u64>,
    /// Where its versions are kept: none for an attachment of a workspace with no
    /// generation, deleted or with no history since it was made.
    lineage: Option<Lineage>,
}

/// What the redaction of the attachment of `key`, whose history starts with `history`,
/// finds.
async fn redactable<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    subject: &AttachSubject,
    kind: &AttachmentKind,
    name: &AttachmentName,
) -> Result<Redactable, Error> {
    let key = attachment_key(subject, kind, name);
    let count_key = attachment_count_key(subject);
    let mut keys = vec![key.clone(), count_key.clone()];
    keys.extend(generation_key(subject));
    let (revision, read) = read_keys_at(engine, &keys).await?;
    let mut read = read.into_iter();
    let (record, count) = (read.next().flatten(), read.next().flatten());
    let lineage = lineage(subject, kind, name, read.next().flatten(), revision, false)?;
    let record = record
        .map(|entry| decode_attachment(&key, &entry.value, entry.version))
        .transpose()?;
    let count = Count::of(count_key, count)?;
    // The entries of its history, a page of notes at a time.
    let history = attachment_history_prefix(subject, kind, name);
    let end = KeyRange::prefix(&history).end;
    let mut start = Bound::Included(history.clone());
    let mut sequences = Vec::new();
    let mut places = BTreeMap::new();
    loop {
        let read = engine
            .meta
            .scan(KeyRange::new(start, end.clone()), SCAN_PAGE)
            .await
            .map_err(Error::meta)?;
        let more = read.value.len() == SCAN_PAGE;
        let mut last = None;
        for (note, entry) in read.value {
            let sequence = note
                .strip_prefix(&history[..])
                .and_then(|rest| <[u8; 8]>::try_from(rest).ok())
                .map(u64::from_be_bytes)
                .ok_or_else(|| Error::damaged(Damage::LogEntry { key: note.clone() }))?;
            if let Some(place) = decode_attachment_note(&note, &entry.value)? {
                places.insert(sequence, place);
            }
            sequences.push(sequence);
            last = Some(note);
        }
        match (more, last) {
            (true, Some(note)) => start = Bound::Excluded(note),
            _ => break,
        }
    }
    let keys: Vec<Vec<u8>> = sequences
        .iter()
        .map(|&sequence| append_key(ATTACHMENT_LOG_PREFIX, sequence))
        .collect();
    let mut targets = Vec::new();
    for ((key, sequence), entry) in keys
        .iter()
        .zip(&sequences)
        .zip(read_keys(engine, &keys).await?)
    {
        // A note names an entry of the log written in its transaction.
        let entry = entry.ok_or_else(|| Error::damaged(Damage::LogEntry { key: key.clone() }))?;
        let entry = decode_attachment_entry(key, &entry.value, *sequence)?;
        let names = entry
            .attachments
            .iter()
            .any(|item| item.kind == *kind && item.name == *name && item.content.is_some());
        if entry.subject != *subject {
            return Err(StateError {
                key: key.clone(),
                problem: StateProblem::Inconsistent,
            }
            .into());
        }
        if names {
            targets.push(entry);
        }
    }
    Ok(Redactable {
        record,
        count,
        known: !sequences.is_empty(),
        targets,
        places,
        lineage,
    })
}

/// The writes that strip the versions `rewritten` entries made of their contents, each
/// stamped by `stamp`, in the history `lineage` holds: those still there, that still name
/// contents.
async fn stripped_versions<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    lineage: &Lineage,
    places: &BTreeMap<u64, u64>,
    rewritten: &[&AttachmentLogEntry],
    stamp: &Redaction,
) -> Result<Vec<Write>, Error> {
    let keys: Vec<Vec<u8>> = rewritten
        .iter()
        .filter_map(|entry| {
            let place = places.get(&entry.sequence)?;
            Some(append_key(
                &attachment_version_prefix(&lineage.versions, *place),
                entry.sequence,
            ))
        })
        .collect();
    let mut writes = Vec::new();
    for (key, entry) in keys.iter().zip(read_keys(engine, &keys).await?) {
        // A note of an entry of a workspace deleted since names no version that is there.
        let Some(entry) = entry else { continue };
        let (_, version) = decode_attachment_version(&lineage.versions, key, &entry.value)?;
        if version.content.is_some() {
            let stripped = AttachmentVersion {
                content: None,
                size: None,
                redaction: Some(stamp.clone()),
                ..version
            };
            writes.push(Write::Put(
                key.clone(),
                encode_attachment_version(&stripped),
            ));
        }
    }
    Ok(writes)
}

/// The contents of the attachment `kind` `name` that `entry` names, if it names any.
fn content_of(
    entry: &AttachmentLogEntry,
    kind: &AttachmentKind,
    name: &AttachmentName,
) -> Option<ContentId> {
    entry
        .attachments
        .iter()
        .find(|item| item.kind == *kind && item.name == *name)
        .and_then(|item| item.content)
}

/// See [`RepoApi::redact_attachment`](crate::RepoApi::redact_attachment).
#[allow(
    clippy::too_many_lines,
    reason = "one transaction, read, decided and written"
)]
pub(crate) async fn redact<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    subject: &AttachSubject,
    kind: &AttachmentKind,
    name: &AttachmentName,
    reason: &str,
) -> Result<Redacted, Error> {
    let by = author(engine)?;
    if reason.is_empty() {
        return Err(refused(AttachmentRefusal::NoReason));
    }
    if reason.len() > MAX_REASON {
        return Err(refused(AttachmentRefusal::ReasonTooLong {
            len: reason.len(),
            max: MAX_REASON,
        }));
    }
    let stamp = Redaction {
        by: by.clone(),
        millis: engine.millis(),
        reason: reason.to_owned(),
    };
    let key = attachment_key(subject, kind, name);
    let mut answer = Redacted::default();
    let mut decided: BTreeMap<ContentId, Option<KeptBy>> = BTreeMap::new();
    let mut logged_once = false;
    let mut walk: Option<HistoryWalk> = None;
    let mut conflicts = 0;
    loop {
        let found = redactable(engine, subject, kind, name).await?;
        if !found.known && found.record.is_none() && !logged_once {
            return Err(refused(AttachmentRefusal::Missing {
                subject: subject.clone(),
                kind: kind.clone(),
                name: name.clone(),
            }));
        }
        // Its contents: those it holds first, then those its entries name.
        let mut contents: Vec<ContentId> = found.record.iter().map(|r| r.content).collect();
        for entry in &found.targets {
            if let Some(content) = content_of(entry, kind, name)
                && !contents.contains(&content)
            {
                contents.push(content);
            }
        }
        if found.record.is_none() && contents.is_empty() {
            answer.contents = decided
                .into_iter()
                .map(|(content, kept)| RedactedContent { content, kept })
                .collect();
            return Ok(answer);
        }
        contents.truncate(CONTENTS_PER_TXN);
        let held = found.record.as_ref().map(|record| record.content);
        let counts = uses(engine, &contents).await?;
        // Which no other attachment holds: those a file may still hold.
        let others: Vec<u64> = contents
            .iter()
            .zip(&counts)
            .map(|(&content, count)| count.n.saturating_sub(u64::from(held == Some(content))))
            .collect();
        let candidates: BTreeSet<ContentId> = contents
            .iter()
            .zip(&others)
            .filter(|(_, others)| **others == 0)
            .map(|(&content, _)| content)
            .collect();
        let mut read = read_keys(engine, &[KNOWN_KEY.to_vec(), REGIONS_KEY.to_vec()])
            .await?
            .into_iter();
        let known = read.next().flatten().map(|entry| entry.version);
        let regions = read.next().flatten().map(|entry| entry.version);
        if !candidates.is_empty() {
            let fresh = walk
                .as_ref()
                .is_none_or(|walk| walk.regions != regions || !candidates.is_subset(&walk.wanted));
            if fresh {
                walk = Some(HistoryWalk::new(engine, candidates.clone()).await?);
            }
            if let Some(walk) = walk.as_mut()
                && (fresh || walk.known != known)
            {
                walk.catch_up(engine, known).await?;
            }
        }
        let kept: Vec<Option<KeptBy>> = contents
            .iter()
            .zip(&others)
            .map(|(content, &others)| {
                if others > 0 {
                    Some(KeptBy::Attachments(others))
                } else if walk
                    .as_ref()
                    .is_some_and(|walk| walk.used.contains(content))
                {
                    Some(KeptBy::Files)
                } else {
                    None
                }
            })
            .collect();
        let mut conditions = Vec::new();
        let mut writes = Vec::new();
        if let Some(record) = &found.record {
            conditions.push(condition(&key, Some(record.version)));
            conditions.push(found.count.condition());
            writes.push(Write::Delete(key.clone()));
            writes.push(found.count.write(found.count.n.saturating_sub(1)));
        }
        let mut deletes = false;
        for ((&content, count), kept) in contents.iter().zip(&counts).zip(&kept) {
            if held == Some(content) {
                conditions.push(count.condition());
                writes.push(count.write(count.n.saturating_sub(1)));
            }
            if kept.is_none() {
                if held != Some(content) {
                    // No attachment comes to hold it meanwhile.
                    conditions.push(count.condition());
                }
                writes.push(Write::Put(withdrawn_key(content), REDACTED_VALUE.to_vec()));
                deletes = true;
            }
        }
        if deletes && let Some(walk) = &walk {
            // No changeset made known, and no region changed, since the walk.
            conditions.push(condition(KNOWN_KEY, walk.known));
            conditions.push(condition(REGIONS_KEY, walk.regions));
        }
        let rewritten: Vec<&AttachmentLogEntry> = found
            .targets
            .iter()
            .filter(|entry| content_of(entry, kind, name).is_some_and(|c| contents.contains(&c)))
            .take(ENTRIES_PER_TXN)
            .collect();
        for entry in &rewritten {
            let mut stripped = (*entry).clone();
            for item in &mut stripped.attachments {
                if item.kind == *kind && item.name == *name {
                    item.content = None;
                    item.redaction = Some(stamp.clone());
                }
            }
            writes.push(Write::Put(
                append_key(ATTACHMENT_LOG_PREFIX, entry.sequence),
                encode_attachment_entry(&stripped),
            ));
        }
        // Its history, as its log: the versions those entries made, stripped alike.
        let mut place = None;
        if let Some(lineage) = &found.lineage {
            let stripped =
                stripped_versions(engine, lineage, &found.places, &rewritten, &stamp).await?;
            let mut history = !stripped.is_empty();
            writes.extend(stripped);
            if !logged_once {
                // Read after the count of the subject, as `newest_place` says.
                let newest = newest_place(engine, &lineage.versions).await?;
                if newest > 0 {
                    writes.push(lineage.version(
                        newest,
                        &AttachmentVersion {
                            version: 0,
                            action: AttachmentAction::Redacted,
                            by: by.clone(),
                            millis: stamp.millis,
                            content: None,
                            size: None,
                            redaction: Some(stamp.clone()),
                        },
                    ));
                    place = Some(newest + 1);
                    history = true;
                    if found.record.is_none() {
                        // No other write of the subject takes the place meanwhile.
                        conditions.push(found.count.condition());
                    }
                }
            }
            if history {
                conditions.extend(lineage.conditions.iter().cloned());
            }
        }
        if !logged_once {
            writes.extend(logged(
                &AttachmentLogEntry {
                    sequence: 0,
                    action: AttachmentAction::Redacted,
                    subject: subject.clone(),
                    by: Some(by.clone()),
                    millis: stamp.millis,
                    attachments: vec![LoggedAttachment {
                        kind: kind.clone(),
                        name: name.clone(),
                        version: 0,
                        content: None,
                        redaction: Some(stamp.clone()),
                    }],
                },
                place,
            ));
        }
        match engine
            .meta
            .txn(Txn::new(conditions, writes))
            .await
            .map_err(Error::meta)?
        {
            Outcome::Committed { .. } => {
                logged_once = true;
                if answer.attachment.is_none() {
                    answer.attachment = found.record;
                }
                answer.entries += rewritten.len();
                decided.extend(contents.into_iter().zip(kept));
            }
            Outcome::Conflict { .. } => {
                conflicts += 1;
                if conflicts >= ATTEMPTS {
                    return Err(Error::Refused(Refusal::ChangedDuringCall));
                }
            }
        }
    }
}

/// See [`RepoApi::attachment_log`](crate::RepoApi::attachment_log).
pub(crate) async fn log<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    after: Option<u64>,
    limit: usize,
) -> Result<AttachmentLogPage, Error> {
    let limit = page_limit(limit)?;
    let start = match after {
        None => Bound::Included(ATTACHMENT_LOG_PREFIX.to_vec()),
        Some(sequence) => Bound::Excluded(append_key(ATTACHMENT_LOG_PREFIX, sequence)),
    };
    let range = KeyRange::new(start, KeyRange::prefix(ATTACHMENT_LOG_PREFIX).end);
    // One more than the page, to know whether more follow.
    let read = engine
        .meta
        .scan(range, limit + 1)
        .await
        .map_err(Error::meta)?;
    let more = read.value.len() > limit;
    let mut entries = Vec::with_capacity(read.value.len().min(limit));
    for (key, entry) in read.value.into_iter().take(limit) {
        let sequence = key
            .strip_prefix(ATTACHMENT_LOG_PREFIX)
            .and_then(|rest| <[u8; 8]>::try_from(rest).ok())
            .map(u64::from_be_bytes)
            .ok_or_else(|| Error::damaged(Damage::LogEntry { key: key.clone() }))?;
        entries.push(decode_attachment_entry(&key, &entry.value, sequence)?);
    }
    Ok(AttachmentLogPage { entries, more })
}

/// See [`RepoApi::attachment_history`](crate::RepoApi::attachment_history).
///
/// The versions kept start with this version of the engine: it writes no version for the
/// writes before it, as no repository held attachments then. An attachment set before has a
/// history that starts at its next write.
pub(crate) async fn history<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    subject: &AttachSubject,
    kind: &AttachmentKind,
    name: &AttachmentName,
    before: Option<u64>,
    limit: usize,
) -> Result<AttachmentHistoryPage, Error> {
    let limit = page_limit(limit)?;
    let note =
        before.map(|before| append_key(&attachment_history_prefix(subject, kind, name), before));
    let generation = generation_key(subject);
    let keys: Vec<Vec<u8>> = generation.iter().cloned().chain(note.clone()).collect();
    // The repository's and a change's newest page: a scan alone.
    let (revision, read) = if keys.is_empty() {
        (0, Vec::new())
    } else {
        read_keys_at(engine, &keys).await?
    };
    let mut read = read.into_iter();
    let generation = generation.and_then(|_| read.next().flatten());
    let lineage = lineage(subject, kind, name, generation, revision, false)?;
    // Where the page starts: before the version `before`, at the place its note says.
    let from = match (before, &note) {
        (Some(before), Some(note)) => {
            let place = read
                .next()
                .flatten()
                .map(|entry| decode_attachment_note(note, &entry.value))
                .transpose()?
                .flatten()
                .ok_or_else(|| no_such_version(before))?;
            Some((place, before))
        }
        _ => None,
    };
    let Some(lineage) = lineage else {
        // A workspace deleted, or none of its attachments written since it was made.
        return match before {
            Some(before) => Err(no_such_version(before)),
            None => Ok(AttachmentHistoryPage::default()),
        };
    };
    let versions = lineage.versions;
    let skip = from
        .map(|(place, number)| append_key(&attachment_version_prefix(&versions, place), number));
    let start = skip
        .clone()
        .map_or_else(|| Bound::Included(versions.clone()), Bound::Included);
    let range = KeyRange::new(start, KeyRange::prefix(&versions).end);
    // One more than the page, to know whether more follow; and the version `before` first.
    let wanted = limit + 1 + usize::from(skip.is_some());
    let read = engine.meta.scan(range, wanted).await.map_err(Error::meta)?;
    let mut found = read.value.into_iter().peekable();
    if let Some(skip) = skip {
        // A note of a workspace deleted since names a version no longer there.
        if found.next_if(|(key, _)| *key == skip).is_none() {
            return Err(no_such_version(before.unwrap_or_default()));
        }
    }
    let found: Vec<(Vec<u8>, Entry)> = found.collect();
    let more = found.len() > limit;
    let versions = found
        .into_iter()
        .take(limit)
        .map(|(key, entry)| {
            decode_attachment_version(&versions, &key, &entry.value).map(|(_, version)| version)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(AttachmentHistoryPage { versions, more })
}

/// See [`RepoApi::attachment_version`](crate::RepoApi::attachment_version).
pub(crate) async fn version<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    subject: &AttachSubject,
    kind: &AttachmentKind,
    name: &AttachmentName,
    number: u64,
) -> Result<Attachment, Error> {
    let note = append_key(&attachment_history_prefix(subject, kind, name), number);
    let mut keys = vec![note.clone()];
    keys.extend(generation_key(subject));
    let (revision, read) = read_keys_at(engine, &keys).await?;
    let mut read = read.into_iter();
    let place = read
        .next()
        .flatten()
        .map(|entry| decode_attachment_note(&note, &entry.value))
        .transpose()?
        .flatten()
        .ok_or_else(|| no_such_version(number))?;
    let lineage = lineage(subject, kind, name, read.next().flatten(), revision, false)?
        .ok_or_else(|| no_such_version(number))?;
    let key = append_key(&attachment_version_prefix(&lineage.versions, place), number);
    let entry = engine
        .meta
        .get(&key)
        .await
        .map_err(Error::meta)?
        .value
        // A note of a workspace deleted since names a version no longer there.
        .ok_or_else(|| no_such_version(number))?;
    let (_, found) = decode_attachment_version(&lineage.versions, &key, &entry.value)?;
    match found {
        AttachmentVersion {
            action: AttachmentAction::Set,
            content: Some(content),
            size: Some(size),
            by,
            millis,
            ..
        } => Ok(Attachment {
            subject: subject.clone(),
            kind: kind.clone(),
            name: name.clone(),
            content,
            size,
            version: number,
            by,
            millis,
        }),
        AttachmentVersion {
            action: AttachmentAction::Set,
            redaction: Some(redaction),
            ..
        } => Err(refused(AttachmentRefusal::Redacted(redaction))),
        _ => Err(no_such_version(number)),
    }
}

/// Copies the attachments of the workspace `workspace` that `which` names to the change
/// `change`, kind and name kept, through `api`, and gives them as the change now holds them:
/// what a land does so that a plan outlives the workspace it was written in.
///
/// An attachment the change holds already under that kind and name gets a new version.
/// Each copy is one write of [`RepoApi::set_attachment`], on the version read just before:
/// one that another call moved meanwhile is refused with
/// [`AttachmentRefusal::Conflict`], and those copied before stay.
///
/// # Errors
///
/// The errors of [`RepoApi::attachments`], [`RepoApi::attachment`] and
/// [`RepoApi::set_attachment`].
pub async fn keep_attachments<A: RepoApi>(
    api: &A,
    workspace: &WorkspaceName,
    change: ChangeId,
    which: KeepAttachments,
) -> Result<Vec<Attachment>, Error> {
    let from = AttachSubject::Workspace(workspace.clone());
    let to = AttachSubject::Change(change);
    let plans = AttachmentKind::plan();
    let only = match which {
        KeepAttachments::Plans => Some(&plans),
        KeepAttachments::All => None,
    };
    let mut kept = Vec::new();
    for attachment in api.attachments(&from, only).await? {
        let there = api
            .attachment(&to, &attachment.kind, &attachment.name)
            .await?;
        kept.push(
            api.set_attachment(
                &to,
                &attachment.kind,
                &attachment.name,
                attachment.content,
                there.map(|there| there.version),
            )
            .await?,
        );
    }
    Ok(kept)
}
