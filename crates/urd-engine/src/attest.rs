//! Attestations: signed statements of a user about a change or a tree, kept in the
//! metadata store with a log of every one made and revoked.
//!
//! An attestation says "this user vouches for this": an approval of a change, a pass of CI
//! on a tree. A change is named by its patch id ([`PatchId`]), so that an approval made
//! before a clean rebase holds after it, and breaks with any change to the files; a tree by
//! its id, so that a pass of CI covers that exact tree. A caller names both by a changeset,
//! and the engine finds its patch id or its tree.
//!
//! The author of an attestation is the user the engine acts for ([`Engine::acting_for`]),
//! which a server sets from the token it checked: never a user the call names. An agent that
//! works for the user, with the user's token, names itself beside ([`Agent`]): the user and
//! each identity of their agents (its model and its id) keep one attestation each of a
//! subject and kind, which a ref's rules count apart or together. Each records
//! whether its author could write the repository, as the engine was told
//! ([`Engine::writing`]): a server says whether the caller's token writes it. Whether an
//! attestation counts (which users, which kinds, writers only) is for a ref's rules to
//! decide; nothing here enforces one. Who may revoke one (its author, or an admin of the repository) is the
//! server's to check, as it knows the caller's token.
//!
//! [`Engine::acting_for`]: crate::Engine::acting_for
//! [`Engine::writing`]: crate::Engine::writing

use std::fmt;
use std::ops::Bound;
use std::str::FromStr;

use urd_env::Env;
use urd_meta::{Cond, KeyRange, MetaBackend, Outcome, Txn, Write, append_key};
use urd_store::{ObjectBackend, StoreFetch};
use urd_types::agent::Agent;
use urd_types::changeset::FileChanges;
use urd_types::id::{ChangesetId, PatchId, TreeId};
use urd_types::shard::FetchError;

use crate::join::join_all;
use crate::query::page_limit;
use crate::regions::is_user_name;
use crate::state::{
    ATTESTATION_LOG_PREFIX, StateError, StateProblem, attestation_key, attestation_prefix,
    decode_attestation, encode_attestation,
};
use crate::{Damage, Engine, Error, InvalidRefName, RefName, Refusal};

/// The longest note of an attestation, in bytes.
pub const MAX_NOTE: usize = 4096;

/// How many times a revocation reads the record again when another call wrote it between
/// its read and its write.
const REVOKE_ATTEMPTS: usize = 16;

/// The most entries of the log one scan reads.
const SCAN_PAGE: usize = 256;

/// What an attestation is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Subject {
    /// What a changeset does, by its patch id: a clean rebase keeps it, any change to its
    /// files breaks it.
    Change(PatchId),
    /// An exact tree.
    Tree(TreeId),
}

/// Which subject of a changeset a call names: its change, or its tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum About {
    /// Its change, by its patch id. The default.
    #[default]
    Change,
    /// Its tree.
    Tree,
}

/// The kind of an attestation (`approval`, `ci/linux`, `security-review`): with the rule of a
/// ref's name ([`RefName`]), so that a kind is a short name of lowercase letters, digits,
/// `.`, `_` and `-`, in components separated by `/`.
///
/// ```
/// use urd_engine::AttestationKind;
///
/// assert_eq!(AttestationKind::new("ci/linux")?.as_str(), "ci/linux");
/// assert!(AttestationKind::new("CI").is_err());
/// # Ok::<(), urd_engine::InvalidRefName>(())
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AttestationKind(String);

impl AttestationKind {
    /// Checks `name` against the rule of a ref's name.
    ///
    /// # Errors
    ///
    /// The first rule broken, as [`RefName::new`] says it.
    pub fn new(name: impl Into<String>) -> Result<Self, InvalidRefName> {
        RefName::new(name).map(|name| Self(name.as_str().to_owned()))
    }

    /// `approval`: the kind a review gives, and the default of the command line.
    pub fn approval() -> Self {
        Self("approval".to_owned())
    }

    /// `ci`, the kind of attestation of a tree that a ref that needs a tested tree asks for
    /// unless its rules name another.
    pub fn ci() -> Self {
        Self("ci".to_owned())
    }

    /// The kind as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for AttestationKind {
    type Err = InvalidRefName;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::new(name)
    }
}

impl fmt::Display for AttestationKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for AttestationKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AttestationKind({:?})", self.0)
    }
}

/// An attestation: who vouches for what, of which kind, since when and until when; and, once
/// revoked, who revoked it and when. Times are milliseconds since the Unix epoch, as the
/// clock of the engine said.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Attestation {
    /// What it is about.
    pub subject: Subject,
    /// Its kind.
    pub kind: AttestationKind,
    /// Who made it: the user the engine acted for.
    pub by: String,
    /// When it was made, or last made again.
    pub made: i64,
    /// When it stops holding, if it does: from this time on, it is expired.
    pub expires: Option<i64>,
    /// What its author says of it, at most [`MAX_NOTE`] bytes; never empty.
    pub note: Option<String>,
    /// Who revoked it and when, if it is revoked.
    pub revoked: Option<Revoked>,
    /// Whether its author could write the repository when they made it, as the engine was
    /// told ([`Engine::writing`](crate::Engine::writing)): on a server, whether their token
    /// wrote it. Only a writer's approval counts toward a ref's rule of approvals. One made
    /// before this was recorded is not a writer's.
    pub writer: bool,
    /// The agent that made it for its author, as it named itself: none for the author as a
    /// person, as for one made before agents were recorded. Its model and its id are part of
    /// what the attestation is of (with the subject, the kind and the author); its program
    /// is what it was made with last.
    pub agent: Option<Agent>,
}

impl Attestation {
    /// Whether it is expired at `now`: it has an expiry, and `now` is not before it.
    pub fn is_expired_at(&self, now: i64) -> bool {
        self.expires.is_some_and(|expires| expires <= now)
    }

    /// Whether it holds at `now`: neither revoked nor expired.
    pub fn holds_at(&self, now: i64) -> bool {
        self.revoked.is_none() && !self.is_expired_at(now)
    }
}

/// Who revoked an attestation, and when.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Revoked {
    /// The user the engine acted for.
    pub by: String,
    /// When, in milliseconds since the Unix epoch.
    pub millis: i64,
}

/// The attestations of a changeset: of its change, by its patch id, and of its tree; the
/// revoked ones included, each list by kind, then by user.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Attestations {
    /// The patch id of the changeset: what the attestations of its change are about.
    pub patch: PatchId,
    /// Its tree: what the attestations of its tree are about.
    pub tree: TreeId,
    /// The attestations of its change.
    pub of_change: Vec<Attestation>,
    /// The attestations of its tree.
    pub of_tree: Vec<Attestation>,
    /// When they were read, by the clock of the repository: what an expiry is measured
    /// against ([`Attestation::is_expired_at`]).
    pub now: i64,
}

/// An entry of the log of attestations: an attestation as one call left it, made or
/// revoked.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AttestationLogEntry {
    /// Its place in the log: the revision of the transaction that wrote it. The entries of
    /// the log grow with it.
    pub sequence: u64,
    /// The attestation as the call left it: revoked, for a revocation.
    pub attestation: Attestation,
}

/// A page of the log of attestations, the oldest first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct AttestationLogPage {
    /// The entries of the page.
    pub entries: Vec<AttestationLogEntry>,
    /// Whether more follow: ask again after the sequence of the last.
    pub more: bool,
}

/// Why a call on attestations is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AttestationRefusal {
    /// The implementation keeps no attestations: the default of each call.
    NotKept,
    /// The engine acts for no one: an attestation names its author, and a revocation who
    /// revoked it.
    NoUser,
    /// The user the engine acts for has a name that breaks the rules of a user (see
    /// [`is_user_name`](crate::is_user_name)).
    BadUser {
        /// The name.
        user: String,
    },
    /// A note longer than [`MAX_NOTE`] bytes.
    NoteTooLong {
        /// Its length, in bytes.
        len: usize,
        /// The most it may be.
        max: usize,
    },
    /// No attestation of this kind by this user of this subject: nothing to revoke.
    Missing {
        /// The subject.
        subject: Subject,
        /// The kind.
        kind: AttestationKind,
        /// The author named.
        by: String,
    },
    /// A revocation of another user's attestation by a caller whose token does not
    /// administer the repository: a server's refusal, which an engine in the caller's
    /// process never gives.
    NotAuthor {
        /// The author of the attestation.
        by: String,
    },
}

impl fmt::Display for AttestationRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotKept => f.write_str("the repository keeps no attestations"),
            Self::NoUser => f.write_str("an attestation names its author, and the call has none"),
            Self::BadUser { user } => write!(
                f,
                "the user {user:?} breaks the rules of a user: 1 to 255 bytes, no comma, no \
                 control character"
            ),
            Self::NoteTooLong { len, max } => {
                write!(f, "a note of {len} bytes, more than {max}")
            }
            Self::Missing { subject, kind, by } => {
                write!(
                    f,
                    "no attestation {kind} by {by} of {}",
                    subject_text(subject)
                )
            }
            Self::NotAuthor { by } => write!(
                f,
                "the attestation is {by}'s: only its author, or an admin of the repository, \
                 revokes it"
            ),
        }
    }
}

impl std::error::Error for AttestationRefusal {}

/// A subject, for a person: `the change <patch id>` or `the tree <tree id>`.
fn subject_text(subject: &Subject) -> String {
    match subject {
        Subject::Change(patch) => format!("the change {patch}"),
        Subject::Tree(tree) => format!("the tree {tree}"),
    }
}

/// The refusal `why`.
fn refused(why: AttestationRefusal) -> Error {
    Error::Refused(Refusal::Attestation(why))
}

/// The user `engine` acts for, who makes or revokes an attestation.
fn author<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
) -> Result<String, Error> {
    let user = engine
        .actor()
        .ok_or_else(|| refused(AttestationRefusal::NoUser))?;
    if !is_user_name(user) {
        return Err(refused(AttestationRefusal::BadUser {
            user: user.to_owned(),
        }));
    }
    Ok(user.to_owned())
}

/// The subject `about` of the changeset `of`, which must be known.
async fn subject<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    of: ChangesetId,
    about: About,
) -> Result<Subject, Error> {
    match about {
        About::Change => Ok(Subject::Change(patch_of(engine, of).await?)),
        About::Tree => Ok(Subject::Tree(engine.tree_at(of).await?)),
    }
}

/// The patch id of the changeset `of`, which must be known: its list of changes read whole
/// if it is sharded.
async fn patch_of<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    of: ChangesetId,
) -> Result<PatchId, Error> {
    let changeset = engine.changeset(of).await?.ok_or(Error::Unknown(of))?;
    changeset
        .patch_id_async(StoreFetch::new(&engine.objects))
        .await
        .map_err(|error| match (error, &changeset.file_changes) {
            (FetchError::Fetch(error), _) => Error::objects(error),
            // The list was checked whole when its changeset was created.
            (FetchError::Read(error), FileChanges::Sharded(top)) => {
                Error::damaged(Damage::ChangeList { top: *top, error })
            }
            (FetchError::Read(error), FileChanges::Inline(_)) => {
                unreachable!("an inline list of changes read a node: {error}")
            }
        })
}

/// What an attestation says besides its subject and its kind: its note, its expiry, and
/// the agent that makes it.
pub(crate) type Said<'a> = (Option<&'a str>, Option<i64>, Option<&'a Agent>);

/// See [`RepoApi::attest`](crate::RepoApi::attest).
pub(crate) async fn attest<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    of: ChangesetId,
    about: About,
    kind: &AttestationKind,
    said: Said<'_>,
) -> Result<Attestation, Error> {
    author(engine)?;
    checked_note(said.0)?;
    let subject = subject(engine, of, about).await?;
    attest_subject(engine, subject, kind, said).await
}

/// See [`RepoApi::attest_tree`](crate::RepoApi::attest_tree).
pub(crate) async fn attest_tree<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    tree: TreeId,
    kind: &AttestationKind,
    said: Said<'_>,
) -> Result<Attestation, Error> {
    author(engine)?;
    checked_note(said.0)?;
    stored_tree(engine, tree).await?;
    attest_subject(engine, Subject::Tree(tree), kind, said).await
}

/// Refuses a note longer than [`MAX_NOTE`].
fn checked_note(note: Option<&str>) -> Result<(), Error> {
    match note {
        Some(note) if note.len() > MAX_NOTE => Err(refused(AttestationRefusal::NoteTooLong {
            len: note.len(),
            max: MAX_NOTE,
        })),
        _ => Ok(()),
    }
}

/// Refuses a tree the repository holds no object of.
async fn stored_tree<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    tree: TreeId,
) -> Result<(), Error> {
    let held = engine
        .objects
        .has(tree.hash())
        .await
        .map_err(Error::objects)?;
    if held {
        Ok(())
    } else {
        Err(Error::Refused(Refusal::UnknownTree { tree }))
    }
}

/// Attests `subject` for the user `engine` acts for, as `kind`, with what it says beside:
/// one transaction.
async fn attest_subject<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    subject: Subject,
    kind: &AttestationKind,
    (note, expires, agent): Said<'_>,
) -> Result<Attestation, Error> {
    let by = author(engine)?;
    let note = note.filter(|note| !note.is_empty());
    let attestation = Attestation {
        subject,
        kind: kind.clone(),
        by,
        made: engine.millis(),
        expires,
        note: note.map(str::to_owned),
        revoked: None,
        writer: engine.writes(),
        agent: agent.cloned(),
    };
    let bytes = encode_attestation(&attestation);
    let key = attestation_key(
        &attestation.subject,
        &attestation.kind,
        &attestation.by,
        attestation.agent.as_ref(),
    );
    let txn = Txn::new(
        Vec::new(),
        vec![
            Write::Put(key, bytes.clone()),
            Write::Append {
                prefix: ATTESTATION_LOG_PREFIX.to_vec(),
                value: bytes,
            },
        ],
    );
    // A transaction without conditions commits.
    engine.meta.txn(txn).await.map_err(Error::meta)?;
    Ok(attestation)
}

/// See [`RepoApi::attestations`](crate::RepoApi::attestations).
pub(crate) async fn attestations<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    of: ChangesetId,
) -> Result<Attestations, Error> {
    let patch = patch_of(engine, of).await?;
    let tree = engine.tree_of(of).await?;
    // The two scans at the same time.
    let subjects = [Subject::Change(patch), Subject::Tree(tree)];
    let mut lists = join_all(subjects.iter().map(|subject| of_subject(engine, subject)))
        .await
        .into_iter();
    let of_change = lists.next().transpose()?.unwrap_or_default();
    let of_tree = lists.next().transpose()?.unwrap_or_default();
    Ok(Attestations {
        patch,
        tree,
        of_change,
        of_tree,
        now: engine.millis(),
    })
}

/// Every attestation of `subject`, by kind, then by user: one scan, page by page.
async fn of_subject<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    subject: &Subject,
) -> Result<Vec<Attestation>, Error> {
    scan(engine, attestation_prefix(subject)).await
}

/// Every attestation of `subject` of the kind `kind`, by user, revoked and expired ones
/// included: one scan of the keys of that kind, page by page. What a land reads to check
/// the rules of a ref.
pub(crate) async fn of_kind<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    subject: &Subject,
    kind: &AttestationKind,
) -> Result<Vec<Attestation>, Error> {
    // The key of the user "" is the prefix of the keys of every user.
    scan(engine, attestation_key(subject, kind, "", None)).await
}

/// Every attestation whose key starts with `prefix`: one scan, page by page.
async fn scan<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    prefix: Vec<u8>,
) -> Result<Vec<Attestation>, Error> {
    let end = KeyRange::prefix(&prefix).end;
    let mut start = Bound::Included(prefix);
    let mut found = Vec::new();
    loop {
        let range = KeyRange::new(start, end.clone());
        let read = engine
            .meta
            .scan(range, SCAN_PAGE)
            .await
            .map_err(Error::meta)?;
        let more = read.value.len() == SCAN_PAGE;
        let mut last = None;
        for (key, entry) in read.value {
            let attestation = decode_attestation(&key, &entry.value)?;
            let agent = attestation.agent.as_ref();
            if attestation_key(
                &attestation.subject,
                &attestation.kind,
                &attestation.by,
                agent,
            ) != key
            {
                return Err(StateError {
                    key,
                    problem: StateProblem::Inconsistent,
                }
                .into());
            }
            found.push(attestation);
            last = Some(key);
        }
        match (more, last) {
            (true, Some(key)) => start = Bound::Excluded(key),
            _ => return Ok(found),
        }
    }
}

/// Whose attestation a revocation names: its author, and the agent that made it for them,
/// none for the author as a person.
pub(crate) type Whose<'a> = (&'a str, Option<&'a Agent>);

/// See [`RepoApi::revoke`](crate::RepoApi::revoke).
pub(crate) async fn revoke<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    of: ChangesetId,
    about: About,
    kind: &AttestationKind,
    whose: Whose<'_>,
) -> Result<Attestation, Error> {
    author(engine)?;
    let subject = subject(engine, of, about).await?;
    revoke_subject(engine, subject, kind, whose).await
}

/// See [`RepoApi::revoke_tree`](crate::RepoApi::revoke_tree).
pub(crate) async fn revoke_tree<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    tree: TreeId,
    kind: &AttestationKind,
    whose: Whose<'_>,
) -> Result<Attestation, Error> {
    revoke_subject(engine, Subject::Tree(tree), kind, whose).await
}

/// Revokes the attestation of `subject` of the kind `kind` by `by`, made by `agent` for
/// them if given, for the user `engine` acts for.
async fn revoke_subject<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    subject: Subject,
    kind: &AttestationKind,
    (by, agent): Whose<'_>,
) -> Result<Attestation, Error> {
    let caller = author(engine)?;
    let key = attestation_key(&subject, kind, by, agent);
    for _ in 0..REVOKE_ATTEMPTS {
        let read = engine.meta.get(&key).await.map_err(Error::meta)?;
        let Some(entry) = read.value else {
            return Err(refused(AttestationRefusal::Missing {
                subject,
                kind: kind.clone(),
                by: by.to_owned(),
            }));
        };
        let found = decode_attestation(&key, &entry.value)?;
        if found.revoked.is_some() {
            // Revoked already: sent again, the answer is the record as it is.
            return Ok(found);
        }
        let revoked = Attestation {
            revoked: Some(Revoked {
                by: caller.clone(),
                millis: engine.millis(),
            }),
            ..found
        };
        let bytes = encode_attestation(&revoked);
        let txn = Txn::new(
            vec![Cond::VersionEq(key.clone(), entry.version)],
            vec![
                Write::Put(key.clone(), bytes.clone()),
                Write::Append {
                    prefix: ATTESTATION_LOG_PREFIX.to_vec(),
                    value: bytes,
                },
            ],
        );
        match engine.meta.txn(txn).await.map_err(Error::meta)? {
            Outcome::Committed { .. } => return Ok(revoked),
            // Made again, or revoked, meanwhile: read it again.
            Outcome::Conflict { .. } => {}
        }
    }
    Err(Error::Refused(Refusal::ChangedDuringCall))
}

/// See [`RepoApi::attestation_log`](crate::RepoApi::attestation_log).
pub(crate) async fn log<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    after: Option<u64>,
    limit: usize,
) -> Result<AttestationLogPage, Error> {
    let limit = page_limit(limit)?;
    let start = match after {
        None => Bound::Included(ATTESTATION_LOG_PREFIX.to_vec()),
        Some(sequence) => Bound::Excluded(append_key(ATTESTATION_LOG_PREFIX, sequence)),
    };
    let range = KeyRange::new(start, KeyRange::prefix(ATTESTATION_LOG_PREFIX).end);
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
            .strip_prefix(ATTESTATION_LOG_PREFIX)
            .and_then(|rest| <[u8; 8]>::try_from(rest).ok())
            .map(u64::from_be_bytes)
            .ok_or_else(|| Error::damaged(Damage::LogEntry { key: key.clone() }))?;
        entries.push(AttestationLogEntry {
            sequence,
            attestation: decode_attestation(&key, &entry.value)?,
        });
    }
    Ok(AttestationLogPage { entries, more })
}
