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
//! The changesets a land makes are stored, with their trees and their graph records, before
//! its transaction; their index entries, which make them known, are written in it, with the
//! move of the ref that names them: a land that loses its race leaves them unknown, as
//! harmless as contents no changeset names.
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

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use urd_env::Env;
use urd_meta::{Cond, KeyRange, MetaBackend, Outcome, Txn, Write, append_key};
use urd_store::{ObjectBackend, StoreError, StoreFetch};
use urd_types::Hash;
use urd_types::changeset::{Changeset, FileChange, FileChanges, Timestamp, file_changes_async};
use urd_types::id::{FileChangeListId, TreeId};
use urd_types::object::{Object, ObjectError};
use urd_types::shard::{
    BuildError, Change, Checked as CheckedNode, CheckedNodes, Fetch, FetchError,
};
use urd_types::tree::{self, Entry};

use crate::create::Batch;
use crate::engine::tree_error;
use crate::query::is_ancestor;
use crate::state::{
    Cause, INDEX_VALUE, KNOWN_KEY, LandEntry, Move, REGIONS_KEY, RefLand, RefLogEntry,
    WorkspaceRecord, decode_landed, encode_landed, encode_ref, encode_workspace, index_key,
    landed_key, log_prefix, ref_key, ref_log_prefix, workspace_key,
};
use crate::{
    ChangesetRefusal, Damage, Engine, Error, MAX_PAGE, Ref, RefName, Refusal, RegionMap, Workspace,
    WorkspaceName,
};

/// The most changesets a stack may hold: each costs a condition and a write of its land
/// record, and the index entry of the changeset it became, in the one transaction of a
/// land, which holds at most 1,024 operations.
pub const MAX_STACK: usize = 300;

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

// ---------------------------------------------------------------------------------------
// The algorithm.

/// The most operations one transaction of the metadata store holds.
const MAX_OPS: usize = 1024;

/// The operations of a transaction of lands that its members do not add: the conditions on
/// the ref and on the regions, the put of the ref and the entry of its log, and the put of
/// [`KNOWN_KEY`] with the index entries.
const BATCH_OPS: usize = 5;

/// The operations a land of a stack of `len` changesets that makes `made` adds to its
/// transaction: the condition on the workspace, its put and the entry of its log, the
/// condition and the put of each land record, and the index entry of each changeset made.
const fn member_ops(len: usize, made: usize) -> usize {
    3 + 2 * len + made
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

/// Lands `members` onto `onto`, one transaction per round. See [`Engine::land_batch`].
pub(crate) async fn land_batch<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    onto: &RefName,
    members: Vec<LandMember<E, O, M>>,
) -> Vec<Result<Landed, Error>> {
    let mut answers: Vec<Option<Result<Landed, Error>>> = members.iter().map(|_| None).collect();
    let mut pending = Vec::new();
    for (index, member) in members.iter().enumerate() {
        if member.request.onto == *onto {
            pending.push(index);
        } else if let Some(answer) = answers.get_mut(index) {
            *answer = Some(Err(Error::RefMoved { now: None }));
        }
    }
    // Each round answers a member, or lost its race to another writer of the ref.
    let mut lost = 0;
    while !pending.is_empty() {
        if lost == LAND_ATTEMPTS {
            for index in pending.drain(..) {
                if let Some(answer) = answers.get_mut(index) {
                    *answer = Some(Err(Error::Refused(Refusal::ChangedDuringCall)));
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
                        *answer = Some(Err(error.clone()));
                    }
                }
            }
        }
    }
    answers
        .into_iter()
        .map(|answer| answer.unwrap_or(Err(Error::Refused(Refusal::ChangedDuringCall))))
        .collect()
}

/// What a round of a batch did.
struct Round {
    /// The members answered, by their places.
    answered: Vec<(usize, Result<Landed, Error>)>,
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
    /// The changesets it made, which its transaction makes known: none when the stack
    /// lands as it is.
    made: Vec<ChangesetId>,
    /// Whether it landed squashed.
    squashed: bool,
}

impl Prepared {
    /// The last changeset it made.
    fn tip(&self) -> Option<ChangesetId> {
        self.pairs.last().map(|(_, landed)| *landed)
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
}

/// One round: reads the ref and the regions, prepares each member against the tip the ones
/// before it left, and moves the ref in one transaction.
async fn round<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    onto: &RefName,
    members: &[LandMember<E, O, M>],
    pending: &[usize],
) -> Result<Round, Error> {
    let mut done = Round {
        answered: Vec::new(),
        later: Vec::new(),
        lost: false,
    };
    let Some(head) = crate::refs::reference(engine, onto).await? else {
        done.answered = pending
            .iter()
            .map(|&index| (index, Err(Error::RefMoved { now: None })))
            .collect();
        return Ok(done);
    };
    let (regions, regions_version) = engine.read_regions().await?;
    let millis = engine.millis();
    let mut tip = head.head;
    let mut ops = BATCH_OPS;
    let mut landing: Vec<(usize, Prepared)> = Vec::new();
    let mut taken = BTreeSet::new();
    let mut nodes = Nodes::new(&engine.objects);
    for (place, &index) in pending.iter().enumerate() {
        let Some(member) = members.get(index) else {
            continue;
        };
        // A second land of one workspace waits for the first: it finds the workspace moved.
        if taken.contains(&member.request.workspace) {
            done.later.push(index);
            continue;
        }
        let context = Context {
            engine,
            member,
            head: &head,
            tip,
            regions: &regions,
            regions_version,
            millis,
            room: MAX_OPS.saturating_sub(ops),
        };
        match Box::pin(prepare(context, &mut nodes)).await {
            Ok(Step::Answer(answer)) => done.answered.push((index, answer)),
            Ok(Step::Land(prepared)) => {
                ops += member_ops(prepared.pairs.len(), prepared.made.len());
                if let Some(next) = prepared.tip() {
                    tip = next;
                }
                taken.insert(member.request.workspace.clone());
                landing.push((index, prepared));
            }
            Ok(Step::Later) => done.later.push(index),
            // The regions changed while a changeset was made known: all again.
            Err(Error::Refused(Refusal::ChangedDuringCall)) => {
                done.lost = true;
                done.later.extend(landing.iter().map(|(index, _)| *index));
                done.later.extend(pending.iter().skip(place));
                done.later.sort_unstable();
                return Ok(done);
            }
            Err(error) => done.answered.push((index, Err(error))),
        }
    }
    if landing.is_empty() {
        return Ok(done);
    }
    let txn = transaction(onto, &head, regions_version, members, &landing, millis);
    match engine.meta.txn(txn).await.map_err(Error::meta)? {
        Outcome::Committed { revision } => {
            let after = Ref {
                head: tip,
                rules: head.rules,
                version: revision,
            };
            for (index, prepared) in landing {
                let workspace = Workspace {
                    head: prepared.tip(),
                    version: revision,
                };
                done.answered.push((
                    index,
                    Ok(Landed {
                        before: head,
                        after,
                        landed: prepared.pairs,
                        squashed: prepared.squashed,
                        workspace,
                    }),
                ));
            }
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

/// The transaction that lands `landing` onto `onto` from `head`.
fn transaction<E: Env, O: ObjectBackend, M: MetaBackend>(
    onto: &RefName,
    head: &Ref,
    regions_version: Option<u64>,
    members: &[LandMember<E, O, M>],
    landing: &[(usize, Prepared)],
    millis: i64,
) -> Txn {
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
    let mut writes = vec![Write::Put(key, encode_ref(tip, head.rules))];
    let mut moves = Vec::new();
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
        for &(original, made) in &prepared.pairs {
            conditions.push(Cond::Absent(landed_key(original)));
            moves.push(Write::Put(landed_key(original), encode_landed(made)));
        }
        for &made in &prepared.made {
            moves.push(Write::Put(index_key(made), INDEX_VALUE.to_vec()));
        }
        lands.push(LandEntry {
            by,
            workspace: name.clone(),
            version: prepared.version,
            pairs: prepared.pairs.clone(),
            squashed: prepared.squashed,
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
    if landing
        .iter()
        .any(|(_, prepared)| !prepared.made.is_empty())
    {
        writes.push(Write::Put(KNOWN_KEY.to_vec(), Vec::new()));
    }
    writes.extend(moves);
    Txn::new(conditions, writes)
}

/// What a member is prepared against.
struct Context<'a, E, O, M> {
    /// The engine that lands: its committer and its bounds.
    engine: &'a Engine<E, O, M>,
    /// The member, whose engine checks its caller's rights.
    member: &'a LandMember<E, O, M>,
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

/// The refusal of a land for `why`.
fn refused(why: LandRefusal) -> Step {
    Step::Answer(Err(Error::Refused(Refusal::Land(Box::new(why)))))
}

/// Prepares a member: reads its workspace and its stack, checks the stack against the tip,
/// and rebases it there.
async fn prepare<E: Env, O: ObjectBackend, M: MetaBackend>(
    context: Context<'_, E, O, M>,
    nodes: &mut Nodes<'_, O>,
) -> Result<Step, Error> {
    let Context {
        engine,
        member,
        head,
        tip,
        ..
    } = context;
    let request = &member.request;
    let Some((record, version)) = engine.read_record(&request.workspace).await? else {
        return Ok(Step::Answer(Err(Error::Moved { now: None })));
    };
    if version != request.expected {
        return Ok(Step::Answer(
            replay(engine, request, record.head, version).await,
        ));
    }
    let up_to_date = Step::Answer(Ok(Landed {
        before: *head,
        after: *head,
        landed: Vec::new(),
        squashed: request.squash,
        workspace: Workspace {
            head: record.head,
            version,
        },
    }));
    let Some(top) = record.head else {
        return Ok(up_to_date);
    };
    let (stack, base) = match stack_of(engine, top, head.head).await? {
        Ok(found) => found,
        Err(why) => return Ok(refused(why)),
    };
    if stack.is_empty() {
        return Ok(up_to_date);
    }
    if member_ops(stack.len(), stack.len()) > context.room {
        return Ok(Step::Later);
    }
    // No changeset lands twice.
    let records = crate::join::join_all(stack.iter().map(|stacked| {
        let key = landed_key(stacked.id);
        async move {
            let read = engine.meta.get(&key).await.map_err(Error::meta)?;
            read.value
                .map(|entry| decode_landed(&key, &entry.value).map_err(Error::from))
                .transpose()
        }
    }))
    .await;
    for (stacked, record) in stack.iter().zip(records) {
        if let Some(landed) = record? {
            return Ok(refused(LandRefusal::AlreadyLanded {
                id: stacked.id,
                landed,
            }));
        }
    }
    let checked = match check(&context, nodes, &stack, base, top).await? {
        Ok(checked) => checked,
        Err(why) => return Ok(refused(why)),
    };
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
            let mut made: Vec<ChangesetId> = if fast {
                Vec::new()
            } else {
                pairs.iter().map(|(_, landed)| *landed).collect()
            };
            // A squash makes one changeset of them all.
            made.dedup();
            Ok(Step::Land(Prepared {
                record,
                version,
                pairs,
                made,
                squashed: request.squash,
            }))
        }
        Err(error) => Ok(Step::Answer(Err(error))),
    }
}

/// The stack of a workspace at `top` for a ref at `head`: its first-parent chain down to,
/// not including, the first changeset in the ref, oldest first, with its base, that
/// changeset; or the refusal of a merge, a snapshot, or a stack too long.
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
        let changeset = engine.changeset(id).await?.ok_or(Error::Unknown(id))?;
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

/// What the checks of a stack found: the files a merger merged, and, for each, the place
/// of the last changeset of the stack that changes it.
struct Checked {
    resolved: BTreeMap<RepoPath, (usize, FileChange)>,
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

    /// The file at the path, as a merger is told it.
    fn side(&self) -> Side {
        match self.entry {
            Some(Entry::File { content, kind, .. }) => Some((content, kind)),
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

impl<O: ObjectBackend> Fetch for Nodes<'_, O> {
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
    nodes: &mut Nodes<'_, O>,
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
            Entry::File { .. } => {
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

/// Judges `path`, which the ref changed since the base (from `on_base` to `on_tip`), and the
/// stack changes (`changed`, to `on_stack`) or copies from: nothing to say, a conflict, or
/// the file a merger merged.
async fn judged<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    path: &RepoPath,
    changed: bool,
    [on_base, on_tip, on_stack]: [&Walked; 3],
) -> Option<Result<FileChange, ConflictKind>> {
    if !changed {
        // A copy's source that the ref changed is copied from as it is now; one the ref
        // removed is a conflict.
        return (!matches!(on_tip.entry, Some(Entry::File { .. })))
            .then_some(Err(ConflictKind::DeleteChange));
    }
    if on_base.blocked != on_tip.blocked
        || on_base.is_dir()
        || on_tip.is_dir()
        || on_stack.is_dir()
        || on_stack.blocked.is_some()
    {
        return Some(Err(ConflictKind::Nested));
    }
    if on_base.entry.is_some() && (on_tip.entry.is_none() || on_stack.entry.is_none()) {
        return Some(Err(ConflictKind::DeleteChange));
    }
    let question = MergeQuestion {
        path: path.clone(),
        base: on_base.side(),
        landed: on_tip.side(),
        stack: on_stack.side(),
    };
    Some(match engine.landing.merger.merge(&question).await {
        Merged::File {
            content,
            size,
            kind,
        } => Ok(FileChange::Change {
            content,
            size,
            kind,
            copy_from: None,
        }),
        Merged::Conflict => Err(ConflictKind::BothChanged),
    })
}

/// Checks the stack: its sizes, then each path it changes, or copies from, against what
/// landed since `base` (the tip's tree against the base's, path by path), then the
/// portability of the paths it adds. Gives what a merger merged, or the refusal.
async fn check<E: Env, O: ObjectBackend, M: MetaBackend>(
    context: &Context<'_, E, O, M>,
    nodes: &mut Nodes<'_, O>,
    stack: &[Stacked],
    base: Option<ChangesetId>,
    top: ChangesetId,
) -> Result<Result<Checked, LandRefusal>, Error> {
    let engine = context.engine;
    let (last, sources) = match bounded(stack, engine.landing.limits) {
        Ok(bounded) => bounded,
        Err(why) => return Ok(Err(why)),
    };
    let base_tree = match base {
        Some(base) => Some(engine.tree_of(base).await?),
        None => None,
    };
    let tip_tree = engine.tree_of(context.tip).await?;
    let stack_tree = engine.tree_of(top).await?;
    let mut conflicts: BTreeMap<RepoPath, ConflictKind> = BTreeMap::new();
    let mut resolved = BTreeMap::new();
    let mut walked_tip = BTreeMap::new();
    let mut walked_stack = BTreeMap::new();
    for path in last
        .keys()
        .chain(sources.iter().filter(|p| !last.contains_key(*p)))
    {
        let on_tip = walk(nodes, Some(tip_tree), path).await?;
        let on_stack = walk(nodes, Some(stack_tree), path).await?;
        if base != Some(context.tip) {
            let on_base = walk(nodes, base_tree, path).await?;
            if on_base.state() != on_tip.state() {
                let place = last.get(path).copied();
                match judged(
                    engine,
                    path,
                    place.is_some(),
                    [&on_base, &on_tip, &on_stack],
                )
                .await
                {
                    None => {}
                    Some(Ok(change)) => {
                        resolved.insert(path.clone(), (place.unwrap_or(0), change));
                    }
                    Some(Err(kind)) => {
                        conflicts.insert(path.clone(), kind);
                    }
                }
            }
        }
        walked_tip.insert(path.clone(), on_tip);
        walked_stack.insert(path.clone(), on_stack);
    }
    portability(nodes, tip_tree, &walked_tip, &walked_stack, &mut conflicts).await?;
    if conflicts.is_empty() {
        return Ok(Ok(Checked { resolved }));
    }
    let named = if base == Some(context.tip) {
        BTreeMap::new()
    } else {
        touched(engine, nodes, context.tip, base, &conflicts).await?
    };
    let conflicts = conflicts
        .into_iter()
        .map(|(path, kind)| {
            let landed = named.get(&path).cloned().unwrap_or_default();
            Conflict { path, kind, landed }
        })
        .collect();
    Ok(Err(LandRefusal::Conflicts(conflicts)))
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
    nodes: &mut Nodes<'_, O>,
    tip_tree: TreeId,
    walked_tip: &BTreeMap<RepoPath, Walked>,
    walked_stack: &BTreeMap<RepoPath, Walked>,
    conflicts: &mut BTreeMap<RepoPath, ConflictKind>,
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
            conflicts.insert(path.clone(), kind);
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
    nodes: &mut Nodes<'_, O>,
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
    nodes: &mut Nodes<'_, O>,
    tip: ChangesetId,
    base: Option<ChangesetId>,
    conflicts: &BTreeMap<RepoPath, ConflictKind>,
) -> Result<BTreeMap<RepoPath, Vec<ChangesetId>>, Error> {
    let looked: Vec<(RepoPath, RepoPath)> = conflicts
        .iter()
        .filter_map(|(path, kind)| match kind {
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
    let Some(user) = context.member.engine.checked_user() else {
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
        &context.member.engine,
        context.regions.clone(),
        context.regions_version,
    )
    .await?;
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
        match batch.add(index, made.to_bytes()).await {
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
    made.message = context.member.request.message.clone().unwrap_or_else(|| {
        stack
            .iter()
            .map(|stacked| stacked.changeset.message.trim_end_matches('\n'))
            .collect::<Vec<_>>()
            .join("\n\n")
    });
    made.extra = BTreeMap::new();
    made.file_changes = built(engine, context.tip, &changes, (0, first.id)).await?;
    let mut batch = Batch::with_regions(
        &context.member.engine,
        context.regions.clone(),
        context.regions_version,
    )
    .await?;
    let id = match batch.add(0, made.to_bytes()).await {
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
            rules: now.rules,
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
    })
}
