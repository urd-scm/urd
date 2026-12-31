//! A new version of a changeset of a workspace's stack, the changesets above rebased onto
//! it, and the versions of a change. See [`RepoApi::amend`](crate::RepoApi::amend) and
//! [`RepoApi::change_versions`](crate::RepoApi::change_versions).

use std::collections::BTreeMap;

use urd_env::Env;
use urd_meta::{Cond, KeyRange, MetaBackend, Outcome, Txn, Write, append_key};
use urd_store::ObjectBackend;
use urd_types::changeset::{Changeset, FileChange, FileChanges, Timestamp};
use urd_types::id::{ChangeId, ChangesetId, TreeId};
use urd_types::object::{Object, ObjectError};
use urd_types::path::RepoPath;
use urd_types::shard::BuildError;
use urd_types::tree::Entry;

use crate::create::Batch;
use crate::engine::Engine;
use crate::land::above::{self, Chain, Onto, Rebased};
use crate::state::{
    Cause, KNOWN_KEY, Move, REGIONS_KEY, RecordedVersion, StateError, StateProblem, VersionsEntry,
    WorkspaceRecord, encode_workspace, log_prefix, versions_prefix, workspace_key,
};
use crate::{
    Amend, AmendRefusal, Amended, ChangeVersion, ChangesetRefusal, Damage, Error, Refusal, RepoApi,
    VersionCause, VersionsPage, Workspace,
};

/// How many times an amend reads the regions again, when they changed while it ran.
const AMEND_TRIES: usize = 3;

/// The refusal of an amend for `why`.
fn refused(why: AmendRefusal) -> Error {
    Error::Refused(Refusal::Amend(Box::new(why)))
}

/// Makes the new version of the changeset `call` names, and rebases those above it. See
/// [`RepoApi::amend`](crate::RepoApi::amend).
pub(crate) async fn amend<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    call: Amend,
) -> Result<Amended, Error> {
    crate::ops::bounded(&call.edits)?;
    for _ in 0..AMEND_TRIES {
        if let Some(amended) = attempt(engine, &call).await? {
            return Ok(amended);
        }
    }
    Err(Error::Refused(Refusal::ChangedDuringCall))
}

/// One attempt at `call`: what it did, or none if the regions changed while it ran.
async fn attempt<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    call: &Amend,
) -> Result<Option<Amended>, Error> {
    let (record, head, chain) = stack_of(engine, call).await?;
    let Some((old, old_changes)) = chain.target() else {
        return Err(refused(AmendRefusal::NotInStack {
            changeset: call.target,
        }));
    };
    let (regions, regions_version) = engine.read_regions().await?;
    may_write(engine, &regions, call)?;
    let parent = old.parents.first().copied();
    let changes = changes_of(engine, &regions, call, old_changes, parent).await?;
    let message = call.message.as_ref().unwrap_or(&old.message);
    if changes == *old_changes && *message == old.message {
        return Ok(Some(Amended {
            old: call.target,
            new: call.target,
            rebased: Vec::new(),
            merged: Vec::new(),
            workspace: Workspace {
                head: Some(head),
                version: call.expected,
            },
        }));
    }

    let millis = engine.millis();
    let committer = call
        .committer
        .clone()
        .unwrap_or_else(|| crate::ops::caller(engine));
    let mut made = old.clone();
    made.parents = parent.into_iter().collect();
    made.message.clone_from(message);
    made.committer = Some(committer.clone());
    if let Some(agent) = &call.agent {
        made.provenance = Some(agent.provenance());
    }
    made.commit_time = Some(Timestamp {
        millis,
        offset_minutes: 0,
    });
    made.signature = None;
    made.file_changes = built(engine, &made.parents, &changes, call.target).await?;
    let mut batch = Batch::with_regions(engine, regions.clone(), regions_version).await?;
    batch.made_now();
    // The changesets of a workspace may hold conflicts, each with the why the head kept.
    batch.allow_conflicts();
    batch.give_why(crate::conflicted::whys(engine, head).await?);
    let new = batch.add(0, made.to_bytes()).await?;
    // Its tree, which the rebase reads.
    batch.make_derived().await?;
    let rebased = above::rebase(
        engine,
        &mut batch,
        &chain,
        Onto {
            regions: &regions,
            old: call.target,
            new,
            committer: &committer,
            millis,
        },
    )
    .await?;
    let (pairs, merged) = match rebased {
        Rebased::Done(pairs, merged) => (pairs, merged),
        Rebased::Refused(why) => return Err(refused(why)),
    };
    batch.make_derived().await?;
    let by = engine.actor().map(str::to_owned);
    let versions = versions_made(&chain, call.target, new, &pairs, by.as_ref());
    let made = Made {
        new,
        pairs,
        merged,
        versions,
        by,
        millis,
    };
    commit(engine, call, (record, head), made, regions_version).await
}

/// What an attempt made, to record: the new version, each changeset rebased above it with
/// the one it came from, the files merged, and the versions of the changes, by the user
/// the engine acts for, at the time it read.
struct Made {
    new: ChangesetId,
    pairs: Vec<(ChangesetId, ChangesetId)>,
    merged: Vec<crate::AmendMergedFile>,
    versions: Vec<(Option<ChangeId>, RecordedVersion)>,
    by: Option<String>,
    millis: i64,
}

/// Records what an attempt at `call` made, the workspace being `at` (its record and its
/// head), in one transaction: on the conditions of the workspace at the version the call
/// expects, and of the regions at `regions_version`. None if the regions changed.
async fn commit<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    call: &Amend,
    at: (WorkspaceRecord, ChangesetId),
    made: Made,
    regions_version: Option<u64>,
) -> Result<Option<Amended>, Error> {
    let (record, head) = at;
    let Made {
        new,
        pairs,
        merged,
        versions,
        by,
        millis,
    } = made;
    let top = pairs.last().map_or(new, |&(_, made)| made);
    let moved = Move {
        before: Some(head),
        after: Some(top),
        millis,
        cause: Cause::Amended,
        by,
        previous: Some(call.expected),
    };
    let amended = WorkspaceRecord {
        head: Some(top),
        moved: Some(millis),
        ..record
    };
    let key = workspace_key(&call.workspace);
    let regions_cond = match regions_version {
        None => Cond::Absent(REGIONS_KEY.to_vec()),
        Some(version) => Cond::VersionEq(REGIONS_KEY.to_vec(), version),
    };
    let mut writes = vec![
        Write::Put(key.clone(), encode_workspace(&amended)),
        Write::Append {
            prefix: log_prefix(&call.workspace),
            value: moved.encode(),
        },
    ];
    // Made in the workspace's bubble, if it has one: the entries name it, where they are
    // not written already.
    let made: Vec<ChangesetId> = std::iter::once(new)
        .chain(pairs.iter().map(|&(_, made)| made))
        .collect();
    let (index_conds, index_writes) = engine.index_writes(&made).await?;
    writes.extend(index_writes);
    // As every write of index entries does: a new region is made on its condition.
    writes.push(Write::Put(KNOWN_KEY.to_vec(), Vec::new()));
    writes.extend(version_writes(versions, millis));
    let mut conds = vec![Cond::VersionEq(key, call.expected), regions_cond];
    conds.extend(index_conds);
    let txn = Txn::new(conds, writes);
    match engine.meta.txn(txn).await.map_err(Error::meta)? {
        Outcome::Committed { revision } => {
            engine.tell_move(&call.workspace, revision, &moved);
            Ok(Some(Amended {
                old: call.target,
                new,
                rebased: pairs,
                merged,
                workspace: Workspace {
                    head: Some(top),
                    version: revision,
                },
            }))
        }
        Outcome::Conflict { failed } if failed.contains(&0) => Err(Error::Moved {
            now: engine.read_workspace(&call.workspace).await?,
        }),
        // The regions changed, or an entry was written: the changesets are checked
        // against the regions again, and the entries read again.
        Outcome::Conflict { .. } => Ok(None),
    }
}

/// The workspace `call` names, at the version it expects, with its head and the chain of
/// its stack from the head down to the changeset it amends.
async fn stack_of<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    call: &Amend,
) -> Result<(WorkspaceRecord, ChangesetId, Chain), Error> {
    let onto = match &call.onto {
        Some(name) => match engine.reference(name).await? {
            Some(onto) => Some(onto.head),
            None => return Err(Error::RefMoved { now: None }),
        },
        None => None,
    };
    let (record, head) = match engine.read_record(&call.workspace).await? {
        Some((record, version)) if version == call.expected => match record.head {
            Some(head) => (record, head),
            None => {
                return Err(refused(AmendRefusal::NotInStack {
                    changeset: call.target,
                }));
            }
        },
        Some((record, version)) => {
            return Err(Error::Moved {
                now: Some(Workspace {
                    head: record.head,
                    version,
                }),
            });
        }
        None => return Err(Error::Moved { now: None }),
    };
    match Chain::of(engine, head, call.target, onto).await? {
        Ok(chain) => Ok((record, head, chain)),
        Err(why) => Err(refused(why)),
    }
}

/// Refuses the edits of `call` where the user the engine checks may not write one of their
/// paths, before anything is built.
fn may_write<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &crate::RegionMap,
    call: &Amend,
) -> Result<(), Error> {
    let Some(user) = engine.checked_user() else {
        return Ok(());
    };
    for path in call.edits.keys() {
        if let Err(denied) = regions.may_change(user, path) {
            return Err(Error::Refused(Refusal::Changeset {
                index: 0,
                id: call.target,
                why: Box::new(ChangesetRefusal::NotWriter {
                    path: path.clone(),
                    region: denied.id.clone(),
                }),
            }));
        }
    }
    Ok(())
}

/// The versions an amend made: `new` of the change of `old`, the changeset amended, then
/// each changeset rebased above it, under the change of the changeset it came from.
fn versions_made(
    chain: &Chain,
    old: ChangesetId,
    new: ChangesetId,
    pairs: &[(ChangesetId, ChangesetId)],
    by: Option<&String>,
) -> Vec<(Option<ChangeId>, RecordedVersion)> {
    let change = |place: usize| {
        chain
            .at(place)
            .and_then(|(changeset, _)| changeset.change_id)
    };
    let mut versions = vec![(
        change(0),
        RecordedVersion {
            changeset: new,
            cause: VersionCause::Amend,
            from: old,
            by: by.cloned(),
        },
    )];
    for (index, &(original, made)) in pairs.iter().enumerate() {
        versions.push((
            change(1 + index),
            RecordedVersion {
                changeset: made,
                cause: VersionCause::Rebase,
                from: original,
                by: by.cloned(),
            },
        ));
    }
    versions
}

/// The file changes of the new version of the changeset `call` amends, whose changes are
/// `old`, against its parent `parent`: each path the call edits holds what its edit says,
/// the change of the old version kept where the edit leaves its file as it was, and none
/// where the file is as the parent has it.
async fn changes_of<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &crate::RegionMap,
    call: &Amend,
    old: &BTreeMap<RepoPath, FileChange>,
    parent: Option<ChangesetId>,
) -> Result<BTreeMap<RepoPath, FileChange>, Error> {
    let mut changes = old.clone();
    if call.edits.is_empty() {
        return Ok(changes);
    }
    let tree = engine.tree_of(call.target).await?;
    let parent_tree = match parent {
        Some(parent) => Some(engine.tree_of(parent).await?),
        None => None,
    };
    let edited =
        crate::ops::edits(engine, regions, &call.edits, Some(call.target), Some(tree)).await?;
    for (path, change) in edited {
        let now = file_at(engine, Some(tree), &path).await?;
        let before = file_at(engine, parent_tree, &path).await?;
        match change {
            FileChange::Delete => {
                let held = matches!(old.get(&path), Some(FileChange::Conflict { .. }));
                if before.is_none() && (now.is_some() || held) {
                    // A file the changeset added, or a conflict it holds where the parent
                    // has no file, taken out.
                    changes.remove(&path);
                } else {
                    // A file of the parent; or of neither, refused as the same deletion on a
                    // head is.
                    changes.insert(path, FileChange::Delete);
                }
            }
            FileChange::Change {
                content,
                size,
                kind,
                copy_from,
            } => {
                let file = (content, kind);
                if now == Some(file) && copy_from.is_none() {
                    // As the changeset has it: its change, if any, is kept.
                    continue;
                }
                if before == Some(file) && copy_from.is_none() {
                    changes.remove(&path);
                    continue;
                }
                // A copy is of a file of the changeset; the new version names its parent,
                // where the source may not be.
                let copy_from = match (copy_from, parent) {
                    (Some((from, _)), Some(parent))
                        if file_at(engine, parent_tree, &from).await?.is_some() =>
                    {
                        Some((from, parent))
                    }
                    _ => None,
                };
                changes.insert(
                    path,
                    FileChange::Change {
                        content,
                        size,
                        kind,
                        copy_from,
                    },
                );
            }
            // Edits write and delete files: never met.
            conflict @ FileChange::Conflict { .. } => {
                changes.insert(path, conflict);
            }
        }
    }
    Ok(changes)
}

/// The contents and kind of the file at `path` in the tree `root`, if a file is there.
async fn file_at<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    root: Option<TreeId>,
    path: &RepoPath,
) -> Result<Option<(urd_types::id::ContentId, urd_types::changeset::FileKind)>, Error> {
    let Some(root) = root else {
        return Ok(None);
    };
    Ok(match engine.lookup(root, path).await? {
        Some(Entry::File { content, kind, .. }) => Some((content, kind)),
        _ => None,
    })
}

/// The file changes `changes` of a changeset whose parents are `parents`, built, their
/// nodes stored; or the refusal of the changeset amended, `id`, which the new version is.
async fn built<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    parents: &[ChangesetId],
    changes: &BTreeMap<RepoPath, FileChange>,
    id: ChangesetId,
) -> Result<FileChanges, Error> {
    let mut nodes = Vec::new();
    let built = match FileChanges::build(parents, changes, |node| nodes.push(node)) {
        Ok(built) => built,
        Err(BuildError::Changeset(error)) => {
            return Err(Error::Refused(Refusal::Changeset {
                index: 0,
                id,
                why: Box::new(ChangesetRefusal::Undecodable(ObjectError::Changeset(error))),
            }));
        }
        Err(error) => {
            return Err(Error::damaged(Damage::Objects(
                urd_store::StoreError::failed(error.to_string()),
            )));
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

/// The writes that record `versions`, each under its change, made at `millis`: one entry
/// per change, its versions in their order. A changeset with no change id has no versions.
pub(crate) fn version_writes(
    versions: Vec<(Option<ChangeId>, RecordedVersion)>,
    millis: i64,
) -> Vec<Write> {
    let mut by_change: BTreeMap<ChangeId, Vec<RecordedVersion>> = BTreeMap::new();
    for (change, version) in versions {
        if let Some(change) = change {
            by_change.entry(change).or_default().push(version);
        }
    }
    by_change
        .into_iter()
        .map(|(change, versions)| Write::Append {
            prefix: versions_prefix(change),
            value: VersionsEntry { versions, millis }.encode(),
        })
        .collect()
}

/// A page of the versions of the change `change`. See
/// [`RepoApi::change_versions`](crate::RepoApi::change_versions).
pub(crate) async fn change_versions<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    change: ChangeId,
    after: Option<u64>,
    limit: usize,
) -> Result<VersionsPage, Error> {
    let limit = crate::query::page_limit(limit)?;
    let prefix = versions_prefix(change);
    let range = KeyRange::prefix(&prefix);
    let range = match after {
        Some(after) => range.after(&append_key(&prefix, after)),
        None => range,
    };
    let read = engine
        .meta
        .scan(range, limit + 1)
        .await
        .map_err(Error::meta)?;
    let mut page = VersionsPage::default();
    let mut entries = read.value.into_iter().peekable();
    if after.is_none() {
        // The changeset the first version recorded was made from.
        let Some((key, entry)) = entries.peek() else {
            return Ok(page);
        };
        let recorded = VersionsEntry::decode(key, &entry.value)?;
        if let Some(first) = recorded.versions.first() {
            page.versions.push(first_version(engine, first.from).await?);
        }
    }
    while let Some((key, entry)) = entries.peek() {
        let revision = key
            .strip_prefix(prefix.as_slice())
            .and_then(|suffix| <[u8; 8]>::try_from(suffix).ok())
            .map(u64::from_be_bytes)
            .ok_or_else(|| {
                Error::from(StateError {
                    key: key.clone(),
                    problem: StateProblem::NotCanonical,
                })
            })?;
        let recorded = VersionsEntry::decode(key, &entry.value)?;
        // A page holds whole entries: past its limit only by one entry of more versions
        // than it, the rare land of several versions of one change in one round.
        if !page.versions.is_empty() && page.versions.len() + recorded.versions.len() > limit {
            break;
        }
        page.versions
            .extend(recorded.versions.into_iter().map(|version| ChangeVersion {
                changeset: version.changeset,
                cause: version.cause,
                from: Some(version.from),
                millis: recorded.millis,
                by: version.by,
                revision,
            }));
        entries.next();
    }
    page.more = entries.peek().is_some();
    Ok(page)
}

/// The first version of a change, the changeset `id` its author made, as its changeset
/// says it was made.
async fn first_version<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: ChangesetId,
) -> Result<ChangeVersion, Error> {
    let millis = match engine.changeset(id).await? {
        Some(changeset) => changeset_millis(&changeset),
        // A version is of a known changeset.
        None => return Err(Error::Unknown(id)),
    };
    Ok(ChangeVersion {
        changeset: id,
        cause: VersionCause::Commit,
        from: None,
        millis,
        by: None,
        revision: 0,
    })
}

/// When `changeset` says it was committed, or else written.
fn changeset_millis(changeset: &Changeset) -> i64 {
    changeset
        .commit_time
        .map_or(changeset.author_time.millis, |at| at.millis)
}
