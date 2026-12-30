//! The changesets above one an amend makes a new version of, rebased onto it, as a land
//! rebases a stack onto what landed: each path they change, or copy from, is checked
//! against what the new version changed, the new version in the place of the ref's head and
//! the old one in that of the stack's base ([`judged`]); a file both changed is merged as a
//! land merges it ([`Merging`]), with the rules of the new version's attributes file, and
//! lands in the last changeset above that changes it; then each changeset is made again on
//! the one below, as [`rebase`](super::rebase) makes a stack's. The names a land checks for
//! the ref's sake (a case that clashes, a name a system reserves) are not checked here:
//! the stack has not landed, and its land checks them.

use std::collections::{BTreeMap, BTreeSet};

use urd_env::Env;
use urd_meta::MetaBackend;
use urd_store::ObjectBackend;
use urd_store::{ObjectBackendExt, StoreFetch};
use urd_types::changeset::{
    Changeset, FileChange, FileChanges, Person, Timestamp, file_changes_async,
};
use urd_types::id::ChangesetId;
use urd_types::object::Object;
use urd_types::path::RepoPath;

use super::merge::Merging;
use super::{Conflict, Found, Judged, MAX_STACK, Nodes, Stacked, built, judged, list_error, walk};
use crate::create::Batch;
use crate::merge::read_attributes;
use crate::query::is_ancestor;
use crate::{AmendMergedFile, AmendRefusal, Engine, Error, Refusal, RegionMap};

/// The changeset an amend makes a new version of and those above it, as an amend finds
/// them: the workspace's first-parent chain from the changeset up to its head, oldest
/// first.
pub(crate) struct Chain(Vec<Stacked>);

impl Chain {
    /// The chain from `target` up to `top`, the head of a workspace, for a ref at `head`, if
    /// any: or the refusal of a changeset not of the stack (not below the head on its
    /// first-parent chain, or in the ref), of a merge or a snapshot on the way, or of a
    /// chain longer than [`MAX_STACK`](crate::MAX_STACK). Each changeset of it is known, as
    /// the head of a workspace and each of its ancestors are: it is read as it is stored.
    pub(crate) async fn of<E: Env, O: ObjectBackend, M: MetaBackend>(
        engine: &Engine<E, O, M>,
        top: ChangesetId,
        target: ChangesetId,
        head: Option<ChangesetId>,
    ) -> Result<Result<Self, AmendRefusal>, Error> {
        let not_in_stack = Ok(Err(AmendRefusal::NotInStack { changeset: target }));
        // What the ref holds is not amended; and every changeset above one the ref lacks
        // descends from it, so the ref lacks them too.
        if !is_ancestor(engine, target, top).await? {
            return not_in_stack;
        }
        if let Some(head) = head
            && is_ancestor(engine, target, head).await?
        {
            return not_in_stack;
        }
        let mut chain = Vec::new();
        let mut at = Some(top);
        while let Some(id) = at {
            if chain.len() == MAX_STACK {
                return Ok(Err(AmendRefusal::StackTooLong {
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
                return Ok(Err(AmendRefusal::StackHasMerge { id }));
            }
            if changeset.snapshot {
                return Ok(Err(AmendRefusal::Snapshot { id }));
            }
            at = changeset.parents.first().copied();
            let changes = match &changeset.file_changes {
                FileChanges::Inline(changes) => changes.clone(),
                FileChanges::Sharded(list) => {
                    let list = *list;
                    let mut read = BTreeMap::new();
                    let mut entries = file_changes_async(list, StoreFetch::new(&engine.objects));
                    while let Some(next) = entries.next().await {
                        let (path, change) = next.map_err(|error| list_error(list, error))?;
                        read.insert(path, change);
                    }
                    read
                }
            };
            chain.push(Stacked {
                id,
                changeset,
                changes,
            });
            if id == target {
                chain.reverse();
                return Ok(Ok(Self(chain)));
            }
        }
        // Not reached: the changeset is an ancestor of the head, which has a first parent
        // all the way down to it or a merge on the way.
        not_in_stack
    }

    /// The changeset amended, with its file changes: the first of the chain.
    pub(crate) fn target(&self) -> Option<(&Changeset, &BTreeMap<RepoPath, FileChange>)> {
        self.at(0)
    }

    /// The changeset at `place`, counted from the one amended, with its file changes.
    pub(crate) fn at(&self, place: usize) -> Option<(&Changeset, &BTreeMap<RepoPath, FileChange>)> {
        self.0
            .get(place)
            .map(|stacked| (&stacked.changeset, &stacked.changes))
    }
}

/// What the changesets above are rebased onto, and how.
pub(crate) struct Onto<'a> {
    /// The regions, as read: each changeset is checked against them.
    pub(crate) regions: &'a RegionMap,
    /// The changeset amended, as it was.
    pub(crate) old: ChangesetId,
    /// Its new version, stored with its tree.
    pub(crate) new: ChangesetId,
    /// Who commits the changesets rebased.
    pub(crate) committer: &'a Person,
    /// Their commit time, in milliseconds since the Unix epoch.
    pub(crate) millis: i64,
}

/// What the rebase of the changesets above gives.
pub(crate) enum Rebased {
    /// Each changeset above, oldest first, with what it became; and the files merged.
    Done(Vec<(ChangesetId, ChangesetId)>, Vec<AmendMergedFile>),
    /// The paths that do not settle: nothing was made of the changesets above.
    Refused(AmendRefusal),
}

/// Rebases the changesets of `chain` above the one amended onto the new version `onto`
/// names, each checked and added to `batch` (whose first changeset is the new version) by
/// the caller's engine `engine`, as a creation checks it: the pairs and the files merged, or
/// the paths that do not settle.
pub(crate) async fn rebase<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    batch: &mut Batch<'_, E, O, M>,
    chain: &Chain,
    onto: Onto<'_>,
) -> Result<Rebased, Error> {
    let above = chain.0.get(1..).unwrap_or_default();
    let (Some(first), Some(top)) = (above.first(), above.last()) else {
        return Ok(Rebased::Done(Vec::new(), Vec::new()));
    };
    let resolved = match settle(engine, above, top.id, &onto).await? {
        Ok(resolved) => resolved,
        Err(conflicts) => {
            let why = refusal(engine, &onto, (above, top.id), first.id, conflicts).await?;
            return Ok(Rebased::Refused(why));
        }
    };
    let mut parent = onto.new;
    let mut pairs = Vec::with_capacity(above.len());
    for (index, stacked) in above.iter().enumerate() {
        let mut made = stacked.changeset.clone();
        made.parents = vec![parent];
        made.committer = Some(onto.committer.clone());
        made.commit_time = Some(Timestamp {
            millis: onto.millis,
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
        let mine: Vec<_> = resolved
            .files
            .iter()
            .filter(|(_, (at, _))| *at == index)
            .collect();
        // The new version is the first of the batch.
        let at = index + 1;
        if copies || !mine.is_empty() {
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
            made.file_changes = built(engine, parent, &changes, (at, stacked.id)).await?;
        }
        match batch.add(at, made.to_bytes()).await {
            Ok(id) => {
                pairs.push((stacked.id, id));
                parent = id;
            }
            // Named as the changeset of the stack, which the caller knows.
            Err(Error::Refused(Refusal::Changeset { why, .. })) => {
                return Err(Error::Refused(Refusal::Changeset {
                    index: at,
                    id: stacked.id,
                    why,
                }));
            }
            Err(error) => return Err(error),
        }
    }
    let merged = resolved
        .merged
        .into_iter()
        .filter_map(|(at, path, step)| {
            pairs.get(at).map(|&(_, changeset)| AmendMergedFile {
                changeset,
                path,
                step,
            })
        })
        .collect();
    Ok(Rebased::Done(pairs, merged))
}

/// The files of the changesets above settled: what lands at each path merged, with the
/// place of the last changeset above that changes it; and the record of each merged, by
/// that place.
struct Settled {
    files: BTreeMap<RepoPath, (usize, FileChange)>,
    merged: Vec<(usize, RepoPath, Option<urd_text::Step>)>,
}

/// Checks each path the changesets `above`, up to `top`, change or copy from against what
/// the new version changed since the old one, and merges each file both changed: what
/// settled, or the conflicts.
async fn settle<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    above: &[Stacked],
    top: ChangesetId,
    onto: &Onto<'_>,
) -> Result<Result<Settled, BTreeMap<RepoPath, Found>>, Error> {
    let mut last = BTreeMap::new();
    let mut sources = BTreeSet::new();
    for (place, stacked) in above.iter().enumerate() {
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
    let old_tree = engine.tree_of(onto.old).await?;
    let new_tree = engine.tree_of(onto.new).await?;
    let top_tree = engine.tree_of(top).await?;
    let mut nodes = Nodes::new(&engine.objects);
    let mut conflicts = BTreeMap::new();
    let mut settled = Settled {
        files: BTreeMap::new(),
        merged: Vec::new(),
    };
    // Read once, and only for a file both changed.
    let mut tools = None;
    let deadline = engine.millis().saturating_add(
        i64::try_from(engine.landing.limits.merge_time.as_millis()).unwrap_or(i64::MAX),
    );
    for path in last
        .keys()
        .chain(sources.iter().filter(|path| !last.contains_key(*path)))
    {
        let on_old = walk(&mut nodes, Some(old_tree), path).await?;
        let on_new = walk(&mut nodes, Some(new_tree), path).await?;
        if on_old.state() == on_new.state() {
            continue;
        }
        let on_top = walk(&mut nodes, Some(top_tree), path).await?;
        let place = last.get(path).copied();
        match judged(place.is_some(), [&on_old, &on_new, &on_top]) {
            Judged::Fine => {}
            Judged::Conflict(kind) => {
                conflicts.insert(path.clone(), (kind, Vec::new()));
            }
            Judged::Both(sides) => {
                let (attributes, syntax) = if let Some(tools) = tools.take() {
                    tools
                } else {
                    let attributes = read_attributes(engine, onto.regions, Some(new_tree)).await?;
                    let syntax = match &engine.landing.merger {
                        Some(merger) => merger.syntax().await,
                        None => None,
                    };
                    (attributes, syntax)
                };
                let mut merging = Merging::new(
                    attributes.clone(),
                    syntax.as_ref(),
                    deadline,
                    None,
                    new_tree,
                );
                let file = merging.settle(engine, onto.regions, path, sides).await?;
                drop(merging);
                tools = Some((attributes, syntax));
                match file {
                    Ok((change, record)) => {
                        let place = place.unwrap_or(0);
                        settled.files.insert(path.clone(), (place, change));
                        if let Some(record) = record {
                            settled.merged.push((place, record.path, record.step));
                        }
                    }
                    Err(found) => {
                        conflicts.insert(path.clone(), found);
                    }
                }
            }
        }
    }
    if conflicts.is_empty() {
        settled.merged.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        Ok(Ok(settled))
    } else {
        Ok(Err(conflicts))
    }
}

/// The refusal of an amend for `conflicts`, each naming the changesets of `above` (whose
/// top is the second of the pair) that change its path, newest first, with its context,
/// the new version `onto` names as the other side; the first of them, in the order of the
/// stack, named as the changeset above (`first`, the first above, if none says so).
async fn refusal<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    onto: &Onto<'_>,
    (above, top): (&[Stacked], ChangesetId),
    first: ChangesetId,
    conflicts: BTreeMap<RepoPath, Found>,
) -> Result<AmendRefusal, Error> {
    let touches = |stacked: &Stacked, path: &RepoPath| {
        stacked.changes.iter().any(|(changed, change)| {
            changed == path
                || changed.is_ancestor_of(path)
                || path.is_ancestor_of(changed)
                || matches!(change, FileChange::Change { copy_from: Some((from, _)), .. } if from == path)
        })
    };
    let above_one = above
        .iter()
        .find(|stacked| conflicts.keys().any(|path| touches(stacked, path)))
        .map_or(first, |stacked| stacked.id);
    let trees = [
        engine.tree_of(onto.old).await?,
        engine.tree_of(top).await?,
        engine.tree_of(onto.new).await?,
    ];
    let mut nodes = Nodes::new(&engine.objects);
    let mut whys = super::context::Whys::default();
    let mut answered = Vec::with_capacity(conflicts.len());
    for (path, (kind, tried)) in conflicts {
        let context = if answered.len() < super::MAX_CONTEXT_FILES {
            let mut files = [None; 3];
            for (file, tree) in files.iter_mut().zip(trees) {
                *file = walk(&mut nodes, Some(tree), &path).await?.file();
            }
            let found =
                super::context::context(engine, onto.regions, &path, files, &[onto.new], &mut whys)
                    .await?;
            Some(Box::new(found))
        } else {
            None
        };
        answered.push(Conflict {
            landed: above
                .iter()
                .rev()
                .filter(|stacked| touches(stacked, &path))
                .map(|stacked| stacked.id)
                .collect(),
            path,
            kind,
            tried,
            context,
        });
    }
    Ok(AmendRefusal::Conflicts {
        above: above_one,
        conflicts: answered,
    })
}
