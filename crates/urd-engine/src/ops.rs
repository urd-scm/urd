//! Changesets the repository makes itself, for a caller that sends what it wants and no
//! changeset: [`commit_files`] (the edits of a few files), [`revert`] (a changeset undone)
//! and [`graft`] (a changeset's changes applied elsewhere).
//!
//! Each builds one changeset on the head of a workspace, then creates it as
//! [`create_changesets`](crate::RepoApi::create_changesets) creates a batch of one, so that
//! every check of a creation applies, and the head moves only if the workspace is at the
//! version the call expects. The engine reads only the clock: the changeset's time is the
//! clock's, and its change id is derived from what the call made (the workspace, the
//! version expected and the changeset itself), so that it is new to each call and the same
//! when the call is built again.
//!
//! **A call sent twice**, as a client that lost the answer sends it, finds the workspace
//! moved: its head is then the changeset the first call made, if the last move of its log
//! was a creation from the version expected. The call is built again on the head before
//! that move, with the time and the change id of the changeset there; if it makes that very
//! changeset, the answer is the workspace as it is, as the first answer was.
//!
//! **A call that lands** names a ref: once its changeset is made, the workspace's stack
//! lands onto the ref through [`RepoApi::land`], so through the queue of the ref on a
//! server, with the land's checks and its group commit. The ref is read first, so that a
//! name that is not a ref makes nothing. A land refused leaves the changeset made where it
//! is, on the workspace. Sent again after its land, the call finds the land after its
//! creation in the log of the workspace, and asks the land again, which answers as it did.
//!
//! **A revert or a graft merges** each file the changeset changed with the head's version
//! of it. A file the head did not change since takes the changeset's side whole; a file
//! the head changed too is merged in three ways, as the client merges a file in a sync,
//! with the steps of the resolver that run no command and need no syntax: the lines that
//! align again, and the rules of the head's `.urdattributes`. A file that does not settle,
//! one side's file removed where the other changed it, files of different kinds, a
//! directory where the other side has a file: each is a conflict, and the call is refused
//! with all of them, having made nothing. A version of more than
//! [`MAX_MERGE_LINES`](crate::MAX_MERGE_LINES) lines is not merged.

use std::collections::BTreeMap;

use urd_env::Env;
use urd_meta::MetaBackend;
use urd_store::{Namespace, ObjectBackend, StoreFetch};
use urd_text::{ATTRIBUTES_FILE, Attributes, Ladder, TextError};
use urd_types::Hash;
use urd_types::changeset::{
    Changeset, FileChange, FileChanges, FileChangesBuilder, FileKind, Person, Timestamp,
};
use urd_types::hash::Domain;
use urd_types::id::{ChangeId, ChangesetId, ContentId, TreeId};
use urd_types::object::{Object, ObjectError};
use urd_types::path::RepoPath;
use urd_types::shard::{Change, DiffError, NewObject};
use urd_types::tree::{self, Entry, File};

use crate::engine::{Engine, tree_error};
use crate::state::{Cause, WorkspaceRecord};
use crate::workspace::entry_of;
use crate::{
    Applied, Base, ChangesetRefusal, CommitFiles, Committed, Contents, Damage, Edit, Error,
    GRAFT_FROM, Graft, LandRequest, MAX_CONFLICTS, MAX_INLINE_BYTES, MAX_ITEMS, MAX_MERGE_LINES,
    MergeConflict, MergeConflictKind, MergedFile, RefName, Refusal, RegionMap, RepoApi, Revert,
    Workspace, WorkspaceName,
};

/// Makes the changeset of `call` on its workspace. See
/// [`RepoApi::commit_files`](crate::RepoApi::commit_files).
pub(crate) async fn commit_files<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    call: CommitFiles,
) -> Result<Committed, Error> {
    if call.edits.len() > MAX_ITEMS {
        return Err(Error::Refused(Refusal::TooManyItems {
            count: call.edits.len(),
            max: MAX_ITEMS,
        }));
    }
    let inline = call
        .edits
        .values()
        .map(|edit| match edit {
            Edit::Put {
                contents: Contents::Bytes(bytes),
                ..
            } => u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            _ => 0,
        })
        .fold(0_u64, u64::saturating_add);
    if inline > MAX_INLINE_BYTES {
        return Err(Error::Refused(Refusal::TooManyBytes {
            bytes: inline,
            max: MAX_INLINE_BYTES,
        }));
    }
    let applied = apply(engine, Op::Commit(&call)).await?;
    Ok(Committed {
        head: applied.head,
        version: applied.version,
        landed: applied.landed,
    })
}

/// Makes the changeset that undoes the one `call` names. See
/// [`RepoApi::revert`](crate::RepoApi::revert).
pub(crate) async fn revert<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    call: Revert,
) -> Result<Applied, Error> {
    apply(engine, Op::Revert(&call)).await
}

/// Makes the changeset that applies the changes of the one `call` names. See
/// [`RepoApi::graft`](crate::RepoApi::graft).
pub(crate) async fn graft<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    call: Graft,
) -> Result<Applied, Error> {
    apply(engine, Op::Graft(&call)).await
}

/// A call that makes a changeset.
#[derive(Clone, Copy)]
enum Op<'a> {
    /// The edits of files.
    Commit(&'a CommitFiles),
    /// A changeset undone.
    Revert(&'a Revert),
    /// A changeset's changes applied.
    Graft(&'a Graft),
}

impl<'a> Op<'a> {
    /// The workspace the call moves, and the version it expects.
    fn target(self) -> (&'a WorkspaceName, u64) {
        match self {
            Self::Commit(call) => (&call.workspace, call.expected),
            Self::Revert(call) => (&call.workspace, call.expected),
            Self::Graft(call) => (&call.workspace, call.expected),
        }
    }

    /// The ref the call lands onto, if it lands.
    fn land(self) -> Option<&'a RefName> {
        match self {
            Self::Commit(call) => call.land.as_ref(),
            Self::Revert(call) => call.land.as_ref(),
            Self::Graft(call) => call.land.as_ref(),
        }
    }
}

/// What a call's changeset is stamped with, when it is built again: the time and the
/// change id of the changeset the first call made.
#[derive(Clone, Copy)]
struct Stamp {
    /// The time it was made, in milliseconds since the Unix epoch.
    millis: i64,
    /// Its change id.
    change_id: Option<ChangeId>,
}

/// A changeset built, not created yet.
struct Built {
    /// Its bytes.
    bytes: Vec<u8>,
    /// Its id.
    id: ChangesetId,
    /// The nodes of its sharded list of file changes, if it has one: put before it.
    nodes: Vec<NewObject>,
    /// The files a merge settled.
    merged: Vec<MergedFile>,
}

/// Runs `op`: builds its changeset on the workspace's head and creates it, or, for a call
/// sent again, answers as the first did; then lands the workspace, if the call asks.
async fn apply<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    op: Op<'_>,
) -> Result<Applied, Error> {
    let Some(onto) = op.land() else {
        return make(engine, op).await;
    };
    if engine.reference(onto).await?.is_none() {
        return Err(Error::RefMoved { now: None });
    }
    let mut applied = make(engine, op).await?;
    let (workspace, _) = op.target();
    let request = LandRequest {
        workspace: workspace.clone(),
        expected: applied.version,
        onto: onto.clone(),
        squash: false,
        message: None,
    };
    applied.landed = Some(Box::pin(engine.land(request)).await?);
    Ok(applied)
}

/// Builds the changeset of `op` on the workspace's head and creates it, or, for a call sent
/// again, answers as the first did.
async fn make<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    op: Op<'_>,
) -> Result<Applied, Error> {
    let (workspace, expected) = op.target();
    match engine.read_record(workspace).await? {
        Some((record, version)) if expected != 0 && version == expected => {
            fresh(engine, op, record.head).await
        }
        None if expected == 0 => {
            let parent = match op {
                Op::Commit(call) => base_of(engine, call.base.as_ref()).await?,
                Op::Revert(_) | Op::Graft(_) => None,
            };
            fresh(engine, op, parent).await
        }
        found => again(engine, op, found).await,
    }
}

/// The changeset a call that makes its workspace starts from: the one `base` names.
async fn base_of<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    base: Option<&Base>,
) -> Result<Option<ChangesetId>, Error> {
    match base {
        None => Ok(None),
        Some(Base::Changeset(id)) => {
            if engine.changeset(*id).await?.is_none() {
                return Err(Error::Refused(Refusal::UnknownChangeset(*id)));
            }
            Ok(Some(*id))
        }
        Some(Base::Ref(name)) => match engine.reference(name).await? {
            Some(found) => Ok(Some(found.head)),
            None => Err(Error::RefMoved { now: None }),
        },
    }
}

/// Builds the changeset of `op` on `parent`, the workspace's head, and creates it.
async fn fresh<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    op: Op<'_>,
    parent: Option<ChangesetId>,
) -> Result<Applied, Error> {
    let (workspace, expected) = op.target();
    let built = build(engine, op, parent, None).await?;
    for node in built.nodes {
        engine
            .objects
            .put(node.ty, node.hash, node.bytes)
            .await
            .map_err(Error::objects)?;
    }
    let created = crate::create::create(engine, workspace, vec![built.bytes], expected).await?;
    Ok(Applied {
        head: created.head,
        version: created.version,
        merged: built.merged,
        landed: None,
    })
}

/// The answer to `op`, whose workspace is not at the version it expects but `found`: the
/// workspace as it is, if its head is the changeset this call made from that version, or,
/// for a call that lands, as it was after that changeset if the move since was a land;
/// else the lost race.
async fn again<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    op: Op<'_>,
    found: Option<(WorkspaceRecord, u64)>,
) -> Result<Applied, Error> {
    let (workspace, expected) = op.target();
    let now = found.as_ref().map(|(record, version)| Workspace {
        head: record.head,
        version: *version,
    });
    let lost = || Err(Error::Moved { now });
    let Some((
        WorkspaceRecord {
            head: Some(head), ..
        },
        version,
    )) = found
    else {
        return lost();
    };
    let Some(mut moved) = entry_of(engine, workspace, version).await? else {
        return lost();
    };
    if moved.after != Some(head) {
        return lost();
    }
    let mut version = version;
    if moved.cause == Cause::Landed && op.land().is_some() {
        // The land the call asked for, after its changeset: the move before it.
        let Some(before) = moved.previous else {
            return lost();
        };
        let Some(made) = entry_of(engine, workspace, before).await? else {
            return lost();
        };
        (moved, version) = (made, before);
    }
    let Some(head) = moved.after else {
        return lost();
    };
    let previous = (expected != 0).then_some(expected);
    if moved.cause != Cause::Created || moved.previous != previous {
        return lost();
    }
    let Some(made) = engine.changeset(head).await? else {
        return lost();
    };
    let parent = made.parents.first().copied();
    let same_start = if expected == 0 {
        match op {
            Op::Commit(CommitFiles {
                base: Some(Base::Changeset(base)),
                ..
            }) => parent == Some(*base),
            // The ref may have moved since: the changeset built again says whether it
            // started there.
            Op::Commit(CommitFiles {
                base: Some(Base::Ref(_)),
                ..
            }) => true,
            Op::Commit(_) | Op::Revert(_) | Op::Graft(_) => parent.is_none(),
        }
    } else {
        moved.before == parent
    };
    if !same_start {
        return lost();
    }
    let stamp = Stamp {
        millis: match op {
            Op::Graft(_) => made
                .commit_time
                .map_or(made.author_time.millis, |at| at.millis),
            Op::Commit(_) | Op::Revert(_) => made.author_time.millis,
        },
        change_id: made.change_id,
    };
    let built = match build(engine, op, parent, Some(stamp)).await {
        Ok(built) => built,
        Err(Error::Refused(_) | Error::Unknown(_) | Error::RefMoved { .. }) => return lost(),
        Err(error) => return Err(error),
    };
    if built.id != head {
        return lost();
    }
    Ok(Applied {
        head,
        version,
        merged: built.merged,
        landed: None,
    })
}

/// Builds the changeset of `op` on `parent`, stamped with `stamp` if it is built again.
async fn build<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    op: Op<'_>,
    parent: Option<ChangesetId>,
    stamp: Option<Stamp>,
) -> Result<Built, Error> {
    let millis = stamp.map_or_else(|| engine.millis(), |stamp| stamp.millis);
    let time = Timestamp {
        millis,
        offset_minutes: 0,
    };
    let (changes, merged, mut changeset) = made(engine, op, parent, time).await?;
    changeset.parents = parent.into_iter().collect();
    let mut nodes = Vec::new();
    let mut builder = FileChangesBuilder::new(&changeset.parents, |node| nodes.push(node));
    let mut pushed = Ok(());
    for (path, change) in &changes {
        pushed = builder.push(path.clone(), change.clone());
        if pushed.is_err() {
            break;
        }
    }
    let built = pushed.and_then(|()| builder.finish());
    let built = match built {
        Ok(built) => built,
        Err(error) => {
            // A pair of edits the rules of changesets refuse, as a path changed inside
            // another: refused as the same changeset, sent whole, would be.
            changeset.file_changes = FileChanges::Inline(changes);
            let id = changeset.id();
            let why = match error {
                urd_types::shard::BuildError::Changeset(error) => ObjectError::Changeset(error),
                _ => ObjectError::Malformed("file changes"),
            };
            return Err(Error::Refused(Refusal::Changeset {
                index: 0,
                id,
                why: Box::new(ChangesetRefusal::Undecodable(why)),
            }));
        }
    };
    changeset.file_changes = built.file_changes;
    let (workspace, expected) = op.target();
    changeset.change_id = match stamp {
        Some(stamp) => stamp.change_id,
        None => Some(change_id(workspace, expected, &changeset)),
    };
    let bytes = changeset.to_bytes();
    let id = changeset.id();
    Ok(Built {
        bytes,
        id,
        nodes,
        merged,
    })
}

/// The changes, the merged files and the changeset (but its parents, file changes and
/// change id) of `op` on `parent`, made at `time`.
async fn made<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    op: Op<'_>,
    parent: Option<ChangesetId>,
    time: Timestamp,
) -> Result<(BTreeMap<RepoPath, FileChange>, Vec<MergedFile>, Changeset), Error> {
    let ours = match parent {
        Some(parent) => Some(engine.tree_of(parent).await?),
        None => None,
    };
    let (regions, _) = engine.read_regions().await?;
    Ok(match op {
        Op::Commit(call) => {
            let changes = edits(engine, &regions, call, parent, ours).await?;
            let author = call.author.clone().unwrap_or_else(|| caller(engine));
            let mut changeset = Changeset::new(author, time);
            changeset.message.clone_from(&call.message);
            (changes, Vec::new(), changeset)
        }
        Op::Revert(call) => {
            let (reverted, from) = picked(engine, call.changeset, call.parent, false).await?;
            let sides = Sides {
                base: Some(engine.tree_of(call.changeset).await?),
                theirs: match from {
                    Some(from) => Some(engine.tree_of(from).await?),
                    None => None,
                },
                ours,
            };
            let (changes, merged) = merge(engine, &regions, sides, call.changeset).await?;
            let author = call.author.clone().unwrap_or_else(|| caller(engine));
            let mut changeset = Changeset::new(author, time);
            changeset.message = revert_message(&reverted, call.changeset);
            (changes, merged, changeset)
        }
        Op::Graft(call) => {
            let (grafted, from) = picked(engine, call.changeset, call.parent, true).await?;
            let sides = Sides {
                base: match from {
                    Some(from) => Some(engine.tree_of(from).await?),
                    None => None,
                },
                theirs: Some(engine.tree_of(call.changeset).await?),
                ours,
            };
            let (changes, merged) = merge(engine, &regions, sides, call.changeset).await?;
            let mut changeset = Changeset::new(grafted.author.clone(), grafted.author_time);
            changeset.committer = Some(engine.committer().clone());
            changeset.commit_time = Some(time);
            changeset.message.clone_from(&grafted.message);
            changeset.provenance.clone_from(&grafted.provenance);
            changeset.extra.insert(
                GRAFT_FROM.to_owned(),
                call.changeset.hash().as_bytes().to_vec(),
            );
            (changes, merged, changeset)
        }
    })
}

/// The caller, as an author: the user the engine acts for, with no email.
fn caller<E: Env, O: ObjectBackend, M: MetaBackend>(engine: &Engine<E, O, M>) -> Person {
    Person {
        name: engine.actor().unwrap_or_default().to_owned(),
        email: String::new(),
    }
}

/// A new change id for `changeset`, made by a call on `workspace` that expected version
/// `expected`: the first bytes of a hash of the three, so that no two calls that make
/// different changesets give the same, and one built again gives it again.
fn change_id(workspace: &WorkspaceName, expected: u64, changeset: &Changeset) -> ChangeId {
    let mut input = b"urd change id\0".to_vec();
    input.extend_from_slice(workspace.as_str().as_bytes());
    input.push(0);
    input.extend_from_slice(&expected.to_be_bytes());
    input.extend_from_slice(&changeset.to_bytes());
    let hash = Hash::of(Domain::Content, &input);
    let mut bytes = [0; ChangeId::LEN];
    bytes.copy_from_slice(&hash.as_bytes()[..ChangeId::LEN]);
    ChangeId::from_bytes(bytes)
}

/// The message of the revert of `reverted`, whose id is `id`.
fn revert_message(reverted: &Changeset, id: ChangesetId) -> String {
    let subject = reverted.message.lines().next().unwrap_or_default();
    format!("Revert \"{subject}\"\n\nThis reverts changeset {id}.")
}

/// The changeset `id`, with the parent `parent` names (counted from 1), or its first; a
/// graft (`graft`) of a merge must name one.
async fn picked<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: ChangesetId,
    parent: Option<u32>,
    graft: bool,
) -> Result<(Changeset, Option<ChangesetId>), Error> {
    let Some(changeset) = engine.changeset(id).await? else {
        return Err(Error::Unknown(id));
    };
    let count = u32::try_from(changeset.parents.len()).unwrap_or(u32::MAX);
    let from = match parent {
        None if graft && count > 1 => {
            return Err(Error::Refused(Refusal::MergeNeedsParent {
                changeset: id,
                parents: count,
            }));
        }
        None => changeset.parents.first().copied(),
        Some(parent) => {
            let at = usize::try_from(parent).ok().and_then(|n| n.checked_sub(1));
            match at.and_then(|at| changeset.parents.get(at)) {
                Some(&from) => Some(from),
                None => {
                    return Err(Error::Refused(Refusal::NoSuchParent {
                        changeset: id,
                        parent,
                        parents: count,
                    }));
                }
            }
        }
    };
    Ok((changeset, from))
}

/// The changes of the edits of `call`, on `parent`, whose tree is `tree`.
///
/// Contents given inline are put in the namespace of their path, and contents named are
/// looked for there, only where the caller writes the path: elsewhere the creation refuses
/// the path, before it looks at any content.
async fn edits<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    call: &CommitFiles,
    parent: Option<ChangesetId>,
    tree: Option<TreeId>,
) -> Result<BTreeMap<RepoPath, FileChange>, Error> {
    let writes = |path: &RepoPath| {
        engine
            .checked_user()
            .is_none_or(|user| regions.may_change(user, path).is_ok())
    };
    // The contents to put, by namespace, put together.
    let mut to_put: BTreeMap<Namespace, Vec<&[u8]>> = BTreeMap::new();
    for (path, edit) in &call.edits {
        if let Edit::Put {
            contents: Contents::Bytes(bytes),
            ..
        } = edit
            && writes(path)
        {
            to_put
                .entry(regions.namespace_of(path))
                .or_default()
                .push(bytes);
        }
    }
    for (ns, contents) in to_put {
        engine
            .put_all(
                &ns,
                contents
                    .into_iter()
                    .map(|bytes| (bytes.to_vec(), None))
                    .collect(),
            )
            .await?;
    }
    let mut changes = BTreeMap::new();
    for (path, edit) in &call.edits {
        let change = match edit {
            Edit::Delete => FileChange::Delete,
            Edit::Put {
                contents: Contents::Bytes(bytes),
                kind,
            } => FileChange::Change {
                content: ContentId::of(bytes),
                size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                kind: *kind,
                copy_from: None,
            },
            Edit::Put {
                contents: Contents::Id(content),
                kind,
            } => {
                let size = if writes(path) {
                    let ns = regions.namespace_of(path);
                    let infos = engine.content_infos_in(&ns, &[*content]).await?;
                    // Contents not there are refused by the creation, at their path.
                    infos.first().copied().flatten().map_or(0, |info| info.size)
                } else {
                    0
                };
                FileChange::Change {
                    content: *content,
                    size,
                    kind: *kind,
                    copy_from: None,
                }
            }
            Edit::Copy { from } => {
                let source = match (parent, tree) {
                    (Some(parent), Some(tree)) => match engine.lookup(tree, from).await? {
                        Some(Entry::File {
                            content,
                            size,
                            kind,
                        }) => Some((parent, content, size, kind)),
                        _ => None,
                    },
                    _ => None,
                };
                let Some((parent, content, size, kind)) = source else {
                    return Err(Error::Refused(Refusal::CopyFromMissing {
                        path: path.clone(),
                        from: from.clone(),
                    }));
                };
                FileChange::Change {
                    content,
                    size,
                    kind,
                    copy_from: Some((from.clone(), parent)),
                }
            }
        };
        changes.insert(path.clone(), change);
    }
    Ok(changes)
}

/// The three trees of a merge of files: the side the changes are taken from (`base`), the
/// side they lead to (`theirs`), and the head they are applied on (`ours`).
#[derive(Clone, Copy)]
struct Sides {
    /// The tree the changes start from.
    base: Option<TreeId>,
    /// The tree they lead to.
    theirs: Option<TreeId>,
    /// The tree of the head.
    ours: Option<TreeId>,
}

/// What a path is in a tree, for a merge.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Place {
    /// Nothing.
    Absent,
    /// A file.
    File(File),
    /// A directory of this many files.
    Dir(u64),
    /// Nothing, below this file.
    UnderFile(RepoPath),
}

/// What a merge does at one path.
enum Decision {
    /// Nothing: the head has what the changes lead to.
    Same,
    /// The head takes the changes' side: a file, or none.
    Take(Option<File>),
    /// Both sides changed the file: merged.
    Both {
        /// The file the changes start from, if any.
        base: Option<File>,
        /// The head's.
        ours: File,
        /// The one the changes lead to.
        theirs: File,
    },
    /// The sides disagree.
    Conflict(MergeConflictKind),
}

/// What a merge of a file gives.
enum Outcome {
    /// This file.
    Merged(File, Vec<urd_text::Settled>),
    /// A conflict.
    Conflict(MergeConflictKind),
}

/// The changes that apply the difference from `sides.base` to `sides.theirs` on
/// `sides.ours`, file by file, with the files a merge settled; refused with the conflicts,
/// if any. `source` is the changeset reverted or grafted, named by a refusal of a path the
/// caller does not write.
async fn merge<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    sides: Sides,
    source: ChangesetId,
) -> Result<(BTreeMap<RepoPath, FileChange>, Vec<MergedFile>), Error> {
    let mut changes = BTreeMap::new();
    let mut merged = Vec::new();
    let mut conflicts = BTreeMap::new();
    // The places of the head that a file written must replace or go below.
    let mut notes = Vec::new();
    let mut attributes = None;
    let mut diff =
        tree::diff_files_async(sides.base, sides.theirs, StoreFetch::new(&engine.objects));
    while let Some(next) = diff.next().await {
        let (path, change) = next.map_err(|error| diff_error(sides, error))?;
        let (base, theirs) = match change {
            Change::Added(file) => (None, Some(file)),
            Change::Removed(file) => (Some(file), None),
            Change::Changed { before, after } => (Some(before), Some(after)),
        };
        let ours = place(engine, sides.ours, &path).await?;
        let decision = decide(base, &ours, theirs);
        if !matches!(decision, Decision::Same | Decision::Conflict(_))
            && let Some(user) = engine.checked_user()
            && let Err(denied) = regions.may_change(user, &path)
        {
            return Err(Error::Refused(Refusal::Changeset {
                index: 0,
                id: source,
                why: Box::new(ChangesetRefusal::NotWriter {
                    path,
                    region: denied.id.clone(),
                }),
            }));
        }
        match decision {
            Decision::Same => {}
            Decision::Conflict(kind) => {
                conflicts.insert(path, kind);
            }
            Decision::Take(None) => {
                changes.insert(path, FileChange::Delete);
            }
            Decision::Take(Some(file)) => {
                if matches!(ours, Place::Dir(_) | Place::UnderFile(_)) {
                    notes.push((path.clone(), ours));
                }
                changes.insert(path, written(file));
            }
            Decision::Both { base, ours, theirs } => {
                let attributes = match &attributes {
                    Some(read) => read,
                    None => attributes.insert(read_attributes(engine, regions, sides.ours).await?),
                };
                let ns = regions.namespace_of(&path);
                match both(engine, &ns, &path, attributes.as_ref(), base, ours, theirs).await? {
                    Outcome::Conflict(kind) => {
                        conflicts.insert(path, kind);
                    }
                    Outcome::Merged(file, _) if file == ours => {}
                    Outcome::Merged(file, settled) => {
                        merged.push(MergedFile {
                            path: path.clone(),
                            settled,
                        });
                        changes.insert(path, written(file));
                    }
                }
            }
        }
        if conflicts.len() > MAX_CONFLICTS {
            break;
        }
    }
    placed(&mut changes, notes, &mut conflicts);
    if !conflicts.is_empty() {
        let more = conflicts.len() > MAX_CONFLICTS;
        let conflicts = conflicts
            .into_iter()
            .take(MAX_CONFLICTS)
            .map(|(path, kind)| MergeConflict { path, kind })
            .collect();
        return Err(Error::Refused(Refusal::Conflicts { conflicts, more }));
    }
    merged.retain(|file| changes.contains_key(&file.path));
    Ok((changes, merged))
}

/// Checks the files of `changes` written where the head has a directory, or below one of
/// its files, as `notes` names them: a file written where the head has a directory
/// replaces it, only if the changes delete each of its files too, which the file written
/// then deletes; one written below a file of the head needs that file deleted. Each that
/// does not fit is a conflict, added to `conflicts`.
fn placed(
    changes: &mut BTreeMap<RepoPath, FileChange>,
    notes: Vec<(RepoPath, Place)>,
    conflicts: &mut BTreeMap<RepoPath, MergeConflictKind>,
) {
    for (path, ours) in notes {
        let fits = match &ours {
            Place::Dir(files) => {
                let below: Vec<RepoPath> = changes
                    .range(&path..)
                    .skip(1)
                    .take_while(|(other, _)| path.is_ancestor_of(other))
                    .filter(|(_, change)| **change == FileChange::Delete)
                    .map(|(other, _)| other.clone())
                    .collect();
                let all = u64::try_from(below.len()).unwrap_or(u64::MAX) == *files;
                if all {
                    for other in below {
                        changes.remove(&other);
                    }
                }
                all
            }
            Place::UnderFile(file) => changes.get(file) == Some(&FileChange::Delete),
            Place::Absent | Place::File(_) => true,
        };
        if !fits {
            changes.remove(&path);
            conflicts.insert(path, MergeConflictKind::Directory);
        }
    }
}

/// The change that writes `file`.
fn written(file: File) -> FileChange {
    FileChange::Change {
        content: file.content,
        size: file.size,
        kind: file.kind,
        copy_from: None,
    }
}

/// The damage a comparison of the trees of `sides` found.
fn diff_error(sides: Sides, error: DiffError<urd_store::StoreError>) -> Error {
    let error = match error {
        DiffError::Fetch(error) => return Error::objects(error),
        DiffError::Read { side, error } => DiffError::Read { side, error },
        DiffError::Path(error) => DiffError::Path(error),
    };
    Error::damaged(Damage::Diff {
        before: sides.base,
        after: sides.theirs,
        error,
    })
}

/// What a merge does at a path whose file is `base` where the changes start, `theirs`
/// where they lead, and `ours` in the head.
fn decide(base: Option<File>, ours: &Place, theirs: Option<File>) -> Decision {
    let ours_file = match ours {
        Place::File(file) => Some(*file),
        Place::Absent | Place::Dir(_) | Place::UnderFile(_) => None,
    };
    if ours_file == theirs {
        return Decision::Same;
    }
    if ours_file == base {
        return Decision::Take(theirs);
    }
    // The head changed the file too: the changes start from a file (else the head, with
    // none, would be where they start).
    let Some(ours_file) = ours_file else {
        return Decision::Conflict(if matches!(ours, Place::Dir(_)) {
            MergeConflictKind::Directory
        } else {
            MergeConflictKind::Removed
        });
    };
    let Some(theirs) = theirs else {
        return Decision::Conflict(MergeConflictKind::Removed);
    };
    Decision::Both {
        base,
        ours: ours_file,
        theirs,
    }
}

/// The merge of a file that both sides changed: its kind, then its contents, in the
/// namespace `ns`, by the rules `attributes`.
async fn both<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    ns: &Namespace,
    path: &RepoPath,
    attributes: Option<&Attributes>,
    base: Option<File>,
    ours: File,
    theirs: File,
) -> Result<Outcome, Error> {
    let Some(kind) = merged_kind(base.map(|file| file.kind), ours.kind, theirs.kind) else {
        return Ok(Outcome::Conflict(MergeConflictKind::Kind));
    };
    let base_content = base.map(|file| file.content);
    let whole = |file: File| {
        Ok(Outcome::Merged(
            File {
                content: file.content,
                size: file.size,
                kind,
            },
            Vec::new(),
        ))
    };
    if ours.content == theirs.content || base_content == Some(theirs.content) {
        return whole(ours);
    }
    if base_content == Some(ours.content) {
        return whole(theirs);
    }
    let links = [
        base.map(|file| file.kind),
        Some(ours.kind),
        Some(theirs.kind),
    ]
    .contains(&Some(FileKind::Symlink));
    if links {
        return Ok(Outcome::Conflict(MergeConflictKind::Content));
    }
    let base_bytes = match base {
        Some(file) => content(engine, ns, file.content).await?,
        None => Vec::new(),
    };
    let ours_bytes = content(engine, ns, ours.content).await?;
    let theirs_bytes = content(engine, ns, theirs.content).await?;
    if [&base_bytes, &ours_bytes, &theirs_bytes]
        .iter()
        .any(|bytes| lines(bytes) > MAX_MERGE_LINES)
    {
        return Ok(Outcome::Conflict(MergeConflictKind::TooLarge));
    }
    let ladder = Ladder {
        attributes,
        commands: None,
        syntax: None,
        known: None,
    };
    let resolution = match ladder.resolve(path.as_str(), &base_bytes, &ours_bytes, &theirs_bytes) {
        Ok(resolution) => resolution,
        Err(TextError::TooManyLines) => return Ok(Outcome::Conflict(MergeConflictKind::TooLarge)),
        Err(TextError::NotText) => return Ok(Outcome::Conflict(MergeConflictKind::Binary)),
        Err(_) => return Ok(Outcome::Conflict(MergeConflictKind::Content)),
    };
    let Some(bytes) = resolution.content() else {
        return Ok(Outcome::Conflict(MergeConflictKind::Content));
    };
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let ids = engine.put_all(ns, vec![(bytes, None)]).await?;
    let Some(&content) = ids.first() else {
        return Err(Error::damaged(Damage::Derived(
            urd_derive::DeriveError::Missing {
                what: urd_derive::What::Content,
                id: Hash::of(Domain::Content, b""),
            },
        )));
    };
    Ok(Outcome::Merged(
        File {
            content,
            size,
            kind,
        },
        resolution.settled().to_vec(),
    ))
}

/// The kind of a file merged from `base` (if the file was there), `ours` and `theirs`;
/// none if both sides changed it, differently.
fn merged_kind(base: Option<FileKind>, ours: FileKind, theirs: FileKind) -> Option<FileKind> {
    if ours == theirs {
        Some(ours)
    } else if base == Some(ours) {
        Some(theirs)
    } else if base == Some(theirs) {
        Some(ours)
    } else {
        None
    }
}

/// How many lines `bytes` hold: one per line break, and one more for a last line without
/// one.
#[allow(
    clippy::naive_bytecount,
    reason = "one count for each file merged, which no dependency is worth"
)]
fn lines(bytes: &[u8]) -> usize {
    let breaks = bytes.iter().filter(|&&byte| byte == b'\n').count();
    breaks + usize::from(bytes.last().is_some_and(|&byte| byte != b'\n'))
}

/// The contents `id`, in the namespace `ns`, which a known changeset names.
async fn content<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    ns: &Namespace,
    id: ContentId,
) -> Result<Vec<u8>, Error> {
    match engine.read_content_in(ns, id).await? {
        Some(bytes) => Ok(bytes),
        None => Err(Error::damaged(Damage::Derived(
            urd_derive::DeriveError::Missing {
                what: urd_derive::What::Content,
                id: id.hash(),
            },
        ))),
    }
}

/// The rules of the attributes file of the tree `ours`, if it has one the caller reads.
async fn read_attributes<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    ours: Option<TreeId>,
) -> Result<Option<Attributes>, Error> {
    let Some(ours) = ours else {
        return Ok(None);
    };
    let Ok(path) = RepoPath::new(ATTRIBUTES_FILE) else {
        return Ok(None);
    };
    let Some(Entry::File { content: id, .. }) = engine.lookup(ours, &path).await? else {
        return Ok(None);
    };
    match engine
        .read_content_in(&regions.namespace_of(&path), id)
        .await
    {
        Ok(Some(bytes)) => Ok(Some(Attributes::parse(&bytes).0)),
        // Rules the caller may not read are no rules.
        Ok(None) | Err(Error::Refused(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// What `path` is in the tree `root`.
async fn place<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    root: Option<TreeId>,
    path: &RepoPath,
) -> Result<Place, Error> {
    let Some(mut dir) = root else {
        return Ok(Place::Absent);
    };
    let mut components = path.components().peekable();
    let mut depth = 0_usize;
    while let Some(name) = components.next() {
        depth += 1;
        let entry = tree::lookup_async(dir, name, StoreFetch::new(&engine.objects))
            .await
            .map_err(|error| tree_error(dir, error))?;
        match (entry, components.peek()) {
            (None, _) => return Ok(Place::Absent),
            (
                Some(Entry::File {
                    content,
                    size,
                    kind,
                }),
                None,
            ) => {
                return Ok(Place::File(File {
                    content,
                    size,
                    kind,
                }));
            }
            (Some(Entry::Dir { rollup, .. }), None) => return Ok(Place::Dir(rollup.files)),
            (Some(Entry::Dir { tree, .. }), Some(_)) => dir = tree,
            (Some(Entry::File { .. }), Some(_)) => {
                return Ok(match ancestor(path, depth) {
                    Some(file) => Place::UnderFile(file),
                    None => Place::Absent,
                });
            }
        }
    }
    Ok(Place::Absent)
}

/// The ancestor of `path` of `depth` components.
fn ancestor(path: &RepoPath, depth: usize) -> Option<RepoPath> {
    let mut at = path.parent();
    while let Some(parent) = at {
        if parent.components().count() == depth {
            return Some(parent);
        }
        at = parent.parent();
    }
    None
}
