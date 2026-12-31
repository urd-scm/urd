//! The rebase of a workspace's stack onto a newer base ([`RepoApi::sync`]): each path the
//! stack changes, or copies from, is checked against what the new base changed since the
//! stack's base, as a land checks it ([`judged`]); a file both changed is merged as a land
//! merges it ([`Merging`]), with the rules of the new base's attributes file and, onto a
//! ref, the ref's known resolutions; what does not settle becomes a conflict object, which
//! a file change of the last changeset of the stack that changes the path names in place
//! of its own. Then each changeset is made again on the one below, as an amend's rebase
//! makes those above it, and one transaction moves the workspace.
//!
//! Each conflict is answered with why the other side changed its path: the changesets of
//! the new base that touched it, at most [`MAX_CONTEXT_FILES`] conflicts so. The records of
//! the changesets made keep it too ([`conflicted`]), with the why the stack's head kept for
//! the conflicts it held already, so that [`RepoApi::conflicts`] answers it later, to any
//! client.
//!
//! [`RepoApi::conflicts`]: crate::RepoApi::conflicts
//!
//! [`RepoApi::sync`]: crate::RepoApi::sync

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use urd_env::Env;
use urd_meta::{Cond, MetaBackend, Outcome, Txn, Write};
use urd_store::{ObjectBackend, ObjectBackendExt};
use urd_text::{Attributes, SyntaxMerge};
use urd_types::changeset::{FileChange, Timestamp};
use urd_types::conflict::{Conflict as Held, Kind};
use urd_types::id::{ChangeId, ChangesetId, TreeId};
use urd_types::object::Object;
use urd_types::path::RepoPath;
use urd_types::tree::{Entry, File};

use super::merge::Merging;
use super::{
    Conflict, ConflictKind, Found, Judged, LadderStep, MAX_CONTEXT_FILES, Nodes, Stacked, Walked,
    built, context, judged, stack_of, touched, walk,
};
use crate::conflicted::{self, Why};
use crate::create::Batch;
use crate::merge::read_attributes;
use crate::state::{
    Cause, KNOWN_KEY, Move, REGIONS_KEY, RecordedVersion, WorkspaceRecord, encode_workspace,
    log_prefix, workspace_key,
};
use crate::{
    AmendMergedFile, Engine, Error, LandRefusal, RefName, Refusal, RegionMap, SyncConflict,
    SyncOnto, SyncRefusal, SyncRequest, Synced, VersionCause, Workspace,
};

/// How many times a sync reads the regions again, when they changed while it ran.
const SYNC_TRIES: usize = 3;

/// The refusal of a sync for `why`.
fn refused(why: SyncRefusal) -> Error {
    Error::Refused(Refusal::Sync(Box::new(why)))
}

/// Rebases the stack of the workspace `call` names onto its new base. See
/// [`RepoApi::sync`](crate::RepoApi::sync).
pub(crate) async fn sync<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    call: SyncRequest,
) -> Result<Synced, Error> {
    for _ in 0..SYNC_TRIES {
        if let Some(synced) = attempt(engine, &call).await? {
            return Ok(synced);
        }
    }
    Err(Error::Refused(Refusal::ChangedDuringCall))
}

/// One attempt at `call`: what it did, or none if the regions changed while it ran.
async fn attempt<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    call: &SyncRequest,
) -> Result<Option<Synced>, Error> {
    let (target, onto_ref, record) = start(engine, call).await?;
    let before = record.head;
    let mut answer = Synced {
        before,
        base: None,
        onto: target,
        rebased: Vec::new(),
        merged: Vec::new(),
        conflicts: Vec::new(),
        workspace: Workspace {
            head: before,
            version: call.expected,
        },
    };
    let Some(top) = before else {
        // A workspace of no changeset moves to the new base.
        return commit(engine, call, record, answer, None).await;
    };
    let (stack, base) = match stack_of(engine, top, target).await? {
        Ok(found) => found,
        Err(LandRefusal::StackHasMerge { id }) => {
            return Err(refused(SyncRefusal::StackHasMerge { id }));
        }
        Err(LandRefusal::Snapshot { id }) => return Err(refused(SyncRefusal::Snapshot { id })),
        Err(LandRefusal::StackTooLong { len, max }) => {
            return Err(refused(SyncRefusal::StackTooLong { len, max }));
        }
        Err(other) => return Err(Error::Refused(Refusal::Land(Box::new(other)))),
    };
    answer.base = base;
    if base == Some(target) {
        // On the new base already: nothing moves.
        return Ok(Some(answer));
    }
    if stack.is_empty() {
        // The head is in the new base: the workspace moves to it.
        return commit(engine, call, record, answer, None).await;
    }

    let (regions, regions_version) = engine.read_regions().await?;
    let trees = Trees {
        base: match base {
            Some(base) => Some(engine.tree_of(base).await?),
            None => None,
        },
        new: engine.tree_of(target).await?,
        top: engine.tree_of(top).await?,
    };
    let mut settled = match settle(engine, &regions, &stack, &trees, onto_ref).await? {
        Ok(settled) => settled,
        Err(clashes) => return Err(clashed(engine, target, base, clashes).await),
    };
    why_of(engine, (top, target), base, &mut settled).await?;
    for kept in &settled.kept {
        engine
            .objects
            .put_object_in(&regions.namespace_of(&kept.path), &kept.held)
            .await
            .map_err(Error::objects)?;
    }

    answer.rebased = rebase(
        engine,
        call,
        (&regions, regions_version),
        &stack,
        &settled,
        target,
    )
    .await?;

    let made = |at: usize| answer.rebased.get(at).map(|&(_, made)| made);
    answer.merged = settled
        .merged
        .iter()
        .filter_map(|(at, path, step)| {
            made(*at).map(|changeset| AmendMergedFile {
                changeset,
                path: path.clone(),
                step: *step,
            })
        })
        .collect();
    answer.conflicts = answered(engine, &regions, &answer, settled).await?;
    let versions = versions(&stack, &answer.rebased, engine.actor());
    let made = Made {
        regions_version,
        versions,
    };
    commit(engine, call, record, answer, Some(made)).await
}

/// The refusal of a sync onto `target` of a stack on `base` for `clashes`, each naming the
/// changesets of the new base that touched its path; or the error that kept them from
/// being read.
async fn clashed<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    target: ChangesetId,
    base: Option<ChangesetId>,
    clashes: BTreeMap<RepoPath, Found>,
) -> Error {
    let mut nodes = Nodes::new(&engine.objects);
    let named = match touched(engine, &mut nodes, target, base, &clashes).await {
        Ok(named) => named,
        Err(error) => return error,
    };
    let conflicts = clashes
        .into_iter()
        .map(|(path, (kind, tried))| Conflict {
            landed: named.get(&path).cloned().unwrap_or_default(),
            path,
            kind,
            tried,
            context: None,
        })
        .collect();
    refused(SyncRefusal::Clashes { conflicts })
}

/// The new base `call` names, the ref it names if it names one, and the record of the
/// workspace, at the version the call expects: or the refusal of a new base the repository
/// does not know or whose tree holds conflicts, or of a workspace not at that version.
async fn start<'a, E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    call: &'a SyncRequest,
) -> Result<(ChangesetId, Option<&'a RefName>, WorkspaceRecord), Error> {
    let (target, onto_ref) = match &call.onto {
        SyncOnto::Ref(name) => match crate::refs::reference(engine, name).await? {
            Some(head) => (head.head, Some(name)),
            None => return Err(Error::RefMoved { now: None }),
        },
        SyncOnto::Changeset(id) => {
            if !engine.known_named(*id).await? {
                return Err(Error::Refused(Refusal::UnknownChangeset(*id)));
            }
            (*id, None)
        }
    };
    if let Some((changeset, paths)) = conflicted::conflicted(engine, target).await? {
        return Err(Error::Refused(Refusal::Conflicted { changeset, paths }));
    }
    let record = match engine.read_record(&call.workspace).await? {
        Some((record, version)) if version == call.expected => record,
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
    Ok((target, onto_ref, record))
}

/// Makes each changeset of `stack` again on the one below, the first on `target`, the
/// changes `settled` says replaced or left out, checked against the regions as read, and
/// derived: each with the changeset it became.
async fn rebase<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    call: &SyncRequest,
    (regions, regions_version): (&RegionMap, Option<u64>),
    stack: &[Stacked],
    settled: &Settled,
    target: ChangesetId,
) -> Result<Vec<(ChangesetId, ChangesetId)>, Error> {
    let millis = engine.millis();
    let committer = call
        .committer
        .clone()
        .unwrap_or_else(|| crate::ops::caller(engine));
    let mut batch = Batch::with_regions(engine, regions.clone(), regions_version).await?;
    batch.made_now();
    // The changesets of a workspace may hold conflicts, each with why, kept in its record.
    batch.allow_conflicts();
    batch.give_why(settled.why.clone());
    let mut parent = target;
    let mut pairs = Vec::with_capacity(stack.len());
    for (index, stacked) in stack.iter().enumerate() {
        let mut made = stacked.changeset.clone();
        made.parents = vec![parent];
        made.committer = Some(committer.clone());
        made.commit_time = Some(Timestamp {
            millis,
            offset_minutes: 0,
        });
        made.signature = None;
        let copies = stacked.changes.values().any(|change| {
            matches!(
                change,
                FileChange::Change {
                    copy_from: Some(_),
                    ..
                }
            )
        });
        let mine: Vec<_> = settled
            .files
            .iter()
            .filter(|(_, (at, _))| *at == index)
            .collect();
        let dropped: Vec<_> = settled
            .drops
            .iter()
            .filter(|(at, _)| *at == index)
            .collect();
        if copies || !mine.is_empty() || !dropped.is_empty() {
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
            for (path, (_, change)) in mine {
                changes.insert(path.clone(), change.clone());
            }
            for (_, path) in dropped {
                changes.remove(path);
            }
            made.file_changes = built(engine, parent, &changes, (index, stacked.id)).await?;
        }
        match batch.add(index, made.to_bytes()).await {
            Ok(id) => {
                pairs.push((stacked.id, id));
                parent = id;
            }
            // Named as the changeset of the stack, which the caller knows.
            Err(Error::Refused(Refusal::Changeset { why, .. })) => {
                return Err(Error::Refused(Refusal::Changeset {
                    index,
                    id: stacked.id,
                    why,
                }));
            }
            Err(error) => return Err(error),
        }
    }
    batch.make_derived().await?;
    Ok(pairs)
}

/// The trees a sync reads: of the stack's base (none if it has none), of the new base, and
/// of the stack's head.
struct Trees {
    base: Option<TreeId>,
    new: TreeId,
    top: TreeId,
}

/// A conflict a sync keeps: the place of the changeset of the stack whose file change
/// names it, its path, the object, how the sides clash, the steps tried, and the files
/// `[base, ours, theirs]`.
struct Kept {
    place: usize,
    path: RepoPath,
    held: Held,
    kind: ConflictKind,
    tried: Vec<LadderStep>,
    files: [Option<File>; 3],
}

/// What the paths both sides changed come to: what replaces the change of each at the
/// place of the last changeset of the stack that changes it; the removals to leave out,
/// by place, of files the new base removed too; the record of each file merged, by place;
/// the conflicts kept, in the order of the stack, then of paths; and, once [`why_of`] has
/// looked, the changesets of the new base that touched each of their paths, and why the
/// other side changed each path whose conflict the stack made again holds.
#[derive(Default)]
struct Settled {
    files: BTreeMap<RepoPath, (usize, FileChange)>,
    drops: BTreeSet<(usize, RepoPath)>,
    merged: Vec<(usize, RepoPath, Option<urd_text::Step>)>,
    kept: Vec<Kept>,
    named: BTreeMap<RepoPath, Vec<ChangesetId>>,
    why: BTreeMap<RepoPath, Why>,
}

/// Looks, for `settled`, which changesets of the new base `target` since `base` touched the
/// path of each conflict kept; and why the other side changed each path whose conflict the
/// stack made again holds, for the records of its changesets: as the record of `top`, the
/// stack's head, keeps it for those it held already, and the changesets named for the
/// first [`MAX_CONTEXT_FILES`] conflicts kept, as the answer bounds its context. A conflict
/// past them keeps no why.
async fn why_of<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    (top, target): (ChangesetId, ChangesetId),
    base: Option<ChangesetId>,
    settled: &mut Settled,
) -> Result<(), Error> {
    settled.why = conflicted::whys(engine, top).await?;
    if settled.kept.is_empty() {
        return Ok(());
    }
    let looked: BTreeMap<RepoPath, Found> = settled
        .kept
        .iter()
        .map(|kept| (kept.path.clone(), (kept.kind.clone(), Vec::new())))
        .collect();
    let mut nodes = Nodes::new(&engine.objects);
    settled.named = touched(engine, &mut nodes, target, base, &looked).await?;
    for kept in settled.kept.iter().take(MAX_CONTEXT_FILES) {
        let named = settled.named.get(&kept.path).cloned().unwrap_or_default();
        settled.why.insert(kept.path.clone(), named);
    }
    Ok(())
}

impl Settled {
    /// Keeps the conflict that the merge of `sides` (`[base, theirs, ours]`) left at
    /// `path`, as `found` says, in the changeset at `place`: the file change that names it;
    /// or, for a clash no conflict holds, `found` back.
    fn keep(
        &mut self,
        place: usize,
        path: &RepoPath,
        (kind, tried): Found,
        [base, theirs, ours]: [Option<File>; 3],
    ) -> Result<FileChange, Found> {
        let Some(held) = held_of(&kind, base, ours, theirs) else {
            return Err((kind, tried));
        };
        let change = FileChange::Conflict {
            conflict: held.id(),
        };
        self.kept.push(Kept {
            place,
            path: path.clone(),
            held,
            kind,
            tried,
            files: [base, ours, theirs],
        });
        Ok(change)
    }
}

/// The paths the changesets of `stack` change, each with the place of the last that
/// changes it; and the paths they copy from.
fn paths_of(stack: &[Stacked]) -> (BTreeMap<RepoPath, usize>, BTreeSet<RepoPath>) {
    let mut last = BTreeMap::new();
    let mut sources = BTreeSet::new();
    for (place, stacked) in stack.iter().enumerate() {
        for (path, change) in &stacked.changes {
            if let FileChange::Change {
                copy_from: Some((from, _)),
                ..
            } = change
            {
                sources.insert(from.clone());
            }
            last.insert(path.clone(), place);
        }
    }
    (last, sources)
}

/// What the merges of a sync use, read for the first file both sides changed: the rules of
/// the attributes file of the new base's tree `new`, and the syntax-tree merge.
async fn merge_tools<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    new: TreeId,
) -> Result<(Option<Arc<Attributes>>, Option<Arc<dyn SyntaxMerge>>), Error> {
    let attributes = read_attributes(engine, regions, Some(new)).await?;
    let syntax = match &engine.landing.merger {
        Some(merger) => merger.syntax().await,
        None => None,
    };
    Ok((attributes, syntax))
}

/// Checks each path the changesets of `stack` change or copy from against what the new
/// base changed since the stack's base, and merges each file both changed: what settled,
/// or the clashes no conflict holds.
async fn settle<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    stack: &[Stacked],
    trees: &Trees,
    onto_ref: Option<&RefName>,
) -> Result<Result<Settled, BTreeMap<RepoPath, Found>>, Error> {
    let (last, sources) = paths_of(stack);
    let mut nodes = Nodes::new(&engine.objects);
    let mut clashes = BTreeMap::new();
    let mut settled = Settled::default();
    // Read once, and only for a file both changed.
    let mut tools = None;
    let deadline = engine.millis().saturating_add(
        i64::try_from(engine.landing.limits.merge_time.as_millis()).unwrap_or(i64::MAX),
    );
    for path in last
        .keys()
        .chain(sources.iter().filter(|path| !last.contains_key(*path)))
    {
        let on_old = walk(&mut nodes, trees.base, path).await?;
        let on_new = walk(&mut nodes, Some(trees.new), path).await?;
        if on_old.state() == on_new.state() {
            continue;
        }
        let on_top = walk(&mut nodes, Some(trees.top), path).await?;
        let Some(place) = last.get(path).copied() else {
            // A copy's source alone: copied from as the new base has it, if it has it.
            if let Judged::Conflict(kind) = judged(false, [&on_old, &on_new, &on_top]) {
                clashes.insert(path.clone(), (kind, Vec::new()));
            }
            continue;
        };
        let walked = [&on_old, &on_new, &on_top];
        let sides = match sides_of(engine, regions, stack, path, walked).await? {
            Ok(sides) => sides,
            Err(kind) => {
                clashes.insert(path.clone(), (kind, Vec::new()));
                continue;
            }
        };
        let replaced = match sides {
            None => None,
            Some(sides) => {
                let (attributes, syntax) = match tools.take() {
                    Some(tools) => tools,
                    None => merge_tools(engine, regions, trees.new).await?,
                };
                let mut merging = Merging::new(
                    attributes.clone(),
                    syntax.as_ref(),
                    deadline,
                    onto_ref,
                    trees.new,
                );
                let file = merging.settle(engine, regions, path, sides).await?;
                drop(merging);
                tools = Some((attributes, syntax));
                match file {
                    Ok((change, record)) => {
                        if let Some(record) = record {
                            settled.merged.push((place, record.path, record.step));
                        }
                        Some(change)
                    }
                    Err(found) => match settled.keep(place, path, found, sides) {
                        Ok(change) => Some(change),
                        Err(found) => {
                            clashes.insert(path.clone(), found);
                            continue;
                        }
                    },
                }
            }
        };
        let present = on_new.entry.is_some();
        removals(
            stack,
            path,
            present,
            replaced.as_ref().map(|c| (place, c)),
            &mut settled.drops,
        );
        if let Some(change) = replaced {
            settled.files.insert(path.clone(), (place, change));
        }
    }
    if clashes.is_empty() {
        settled.merged.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        settled
            .kept
            .sort_by(|a, b| (a.place, &a.path).cmp(&(b.place, &b.path)));
        Ok(Ok(settled))
    } else {
        Ok(Err(clashes))
    }
}

/// The files to merge at `path`, which the stack changes and the new base changed since
/// the stack's base, `[on_old, on_new, on_top]` as walked in the trees: `[base, theirs,
/// ours]`, or none when the stack's change stands as it is (both sides made the same), or
/// the kind of a clash no conflict holds. A conflict the stack holds already is merged
/// again, from its base and our side.
async fn sides_of<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    stack: &[Stacked],
    path: &RepoPath,
    [on_old, on_new, on_top]: [&Walked; 3],
) -> Result<Result<Option<[Option<File>; 3]>, ConflictKind>, Error> {
    if let Some(Entry::Conflict { conflict }) = on_top.entry {
        if on_new.is_dir() || on_new.blocked.is_some() {
            return Ok(Err(ConflictKind::Nested));
        }
        let ns = regions.namespace_of(path);
        let Some(held) = engine
            .objects
            .get_object_in::<Held>(&ns, conflict)
            .await
            .map_err(Error::objects)?
        else {
            let top = stack.last().map(|stacked| stacked.id);
            return Err(
                top.map_or(Error::Refused(Refusal::ChangedDuringCall), |top| {
                    conflicted::damaged(top)
                }),
            );
        };
        return Ok(Ok(Some([held.base, on_new.file(), held.ours()])));
    }
    if on_top.state() == on_new.state() {
        return Ok(Ok(None));
    }
    Ok(match judged(true, [on_old, on_new, on_top]) {
        Judged::Fine => Ok(None),
        Judged::Both(sides) => Ok(Some(sides)),
        Judged::Conflict(ConflictKind::DeleteChange) => {
            Ok(Some([on_old.file(), on_new.file(), on_top.file()]))
        }
        Judged::Conflict(kind) => Err(kind),
    })
}

/// The removals of `path` by changesets of `stack` to leave out, on a new base that has a
/// file there if `present`, the change at a place replaced as `replaced` says: each that
/// would remove a file no longer there.
fn removals(
    stack: &[Stacked],
    path: &RepoPath,
    mut present: bool,
    replaced: Option<(usize, &FileChange)>,
    drops: &mut BTreeSet<(usize, RepoPath)>,
) {
    for (place, stacked) in stack.iter().enumerate() {
        let change = match replaced {
            Some((at, change)) if at == place => Some(change),
            _ => stacked.changes.get(path),
        };
        match change {
            None => {}
            Some(FileChange::Delete) if present => present = false,
            Some(FileChange::Delete) => {
                drops.insert((place, path.clone()));
            }
            Some(_) => present = true,
        }
    }
}

/// The conflict object of a merge that left `kind`, from `base` to `ours` and `theirs`;
/// none for a clash no conflict holds.
fn held_of(
    kind: &ConflictKind,
    base: Option<File>,
    ours: Option<File>,
    theirs: Option<File>,
) -> Option<Held> {
    let kind = if ours.is_none() || theirs.is_none() {
        Kind::ChangedAndRemoved
    } else {
        match kind {
            ConflictKind::BothChanged | ConflictKind::DeleteChange if base.is_none() => {
                Kind::AddedTwice
            }
            ConflictKind::BothChanged | ConflictKind::DeleteChange => Kind::BothChanged,
            ConflictKind::Binary => Kind::Binary,
            ConflictKind::Kind => Kind::KindChanged,
            ConflictKind::TooLarge => Kind::TooLarge,
            ConflictKind::TimeLimit => Kind::TimeLimit,
            ConflictKind::NeedsCommand => Kind::NeedsCommand,
            _ => return None,
        }
    };
    let held = Held::new(kind, base, ours, theirs);
    held.validate().is_ok().then_some(held)
}

/// The conflicts `settled` kept, each answered with the changeset of `answer` that holds it
/// and its context: the changesets of the new base that touched its path, as [`why_of`]
/// named them.
async fn answered<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    answer: &Synced,
    settled: Settled,
) -> Result<Vec<SyncConflict>, Error> {
    let (kept, named) = (settled.kept, settled.named);
    let mut whys = context::Whys::default();
    let mut conflicts = Vec::with_capacity(kept.len());
    for kept in kept {
        let Some(&(_, changeset)) = answer.rebased.get(kept.place) else {
            continue;
        };
        let landed = named.get(&kept.path).cloned().unwrap_or_default();
        let context = if conflicts.len() < MAX_CONTEXT_FILES {
            let found =
                context::context(engine, regions, &kept.path, kept.files, &landed, &mut whys)
                    .await?;
            Some(Box::new(found))
        } else {
            None
        };
        conflicts.push(SyncConflict {
            changeset,
            conflict: kept.held.id(),
            about: Conflict {
                path: kept.path,
                kind: kept.kind,
                landed,
                tried: kept.tried,
                context,
            },
        });
    }
    Ok(conflicts)
}

/// The versions a sync made: each changeset rebased, under the change of the changeset of
/// `stack` it came from, by the user `by`.
fn versions(
    stack: &[Stacked],
    pairs: &[(ChangesetId, ChangesetId)],
    by: Option<&str>,
) -> Vec<(Option<ChangeId>, RecordedVersion)> {
    stack
        .iter()
        .zip(pairs)
        .map(|(stacked, &(from, changeset))| {
            (
                stacked.changeset.change_id,
                RecordedVersion {
                    changeset,
                    cause: VersionCause::Rebase,
                    from,
                    by: by.map(str::to_owned),
                },
            )
        })
        .collect()
}

/// The changesets a sync made, to record: the version of the regions they were checked
/// against, and the versions of their changes.
struct Made {
    regions_version: Option<u64>,
    versions: Vec<(Option<ChangeId>, RecordedVersion)>,
}

/// Records what `answer` says a sync of `call` made, the workspace's record being
/// `record`: in one transaction, on the condition of the workspace at the version the call
/// expects, and, for changesets made, of the regions at the version they were checked
/// against (`regions`). The workspace moves to the last changeset rebased, or to the new
/// base if none was. None if the regions changed.
async fn commit<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    call: &SyncRequest,
    record: WorkspaceRecord,
    mut answer: Synced,
    made: Option<Made>,
) -> Result<Option<Synced>, Error> {
    let millis = engine.millis();
    let after = answer.rebased.last().map_or(answer.onto, |&(_, made)| made);
    let moved = Move {
        before: answer.before,
        after: Some(after),
        millis,
        cause: Cause::Synced,
        by: engine.actor().map(str::to_owned),
        previous: Some(call.expected),
    };
    let synced = WorkspaceRecord {
        head: Some(after),
        moved: Some(millis),
        ..record
    };
    let key = workspace_key(&call.workspace);
    let mut conds = vec![Cond::VersionEq(key.clone(), call.expected)];
    let mut writes = vec![
        Write::Put(key, encode_workspace(&synced)),
        Write::Append {
            prefix: log_prefix(&call.workspace),
            value: moved.encode(),
        },
    ];
    if let Some(Made {
        regions_version,
        versions,
    }) = made
    {
        conds.push(match regions_version {
            None => Cond::Absent(REGIONS_KEY.to_vec()),
            Some(version) => Cond::VersionEq(REGIONS_KEY.to_vec(), version),
        });
        // Made in the workspace's bubble, if it has one: the entries name it, where they
        // are not written already.
        let made: Vec<ChangesetId> = answer.rebased.iter().map(|&(_, made)| made).collect();
        let (index_conds, index_writes) = engine.index_writes(&made).await?;
        conds.extend(index_conds);
        writes.extend(index_writes);
        // As every write of index entries does: a new region is made on its condition.
        writes.push(Write::Put(KNOWN_KEY.to_vec(), Vec::new()));
        writes.extend(crate::amend::version_writes(versions, millis));
    }
    match engine
        .meta
        .txn(Txn::new(conds, writes))
        .await
        .map_err(Error::meta)?
    {
        Outcome::Committed { revision } => {
            engine.tell_move(&call.workspace, revision, &moved);
            answer.workspace = Workspace {
                head: Some(after),
                version: revision,
            };
            Ok(Some(answer))
        }
        Outcome::Conflict { failed } if failed.contains(&0) => Err(Error::Moved {
            now: engine.read_workspace(&call.workspace).await?,
        }),
        // The regions changed, or an entry was written: the changesets are checked
        // against the regions again, and the entries read again.
        Outcome::Conflict { .. } => Ok(None),
    }
}
