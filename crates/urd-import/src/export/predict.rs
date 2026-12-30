//! The report: the id git will give each commit, ref and tag of an export, computed
//! without git, before anything is written.

use std::collections::BTreeMap;
use std::sync::Arc;

use urd_derive::Kept;
use urd_engine::{MAX_PAGE, NoGitTree, RepoApi};
use urd_git::oid::{Kind, Oid, oid};
use urd_git::stream::DateFormat;
use urd_types::changeset::{Changeset, FileChange, FileChanges};
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;

use super::form::{CommitForm, FormError, is_permissive, tag_layers};
use super::join::join_all;
use super::order::{Scope, sha1};
use super::report::{CommitReport, Reason, RefReport, Report, TagReason, TagReport, Uncarried};
use super::tree::{
    Refused, Trees, Why, entry_kind, kept_differs, refused_in, refused_path, stream_tree,
};
use super::{BATCH, Export, ExportError, TREES, keys};
use crate::convert::{MODES, OUTSIDE};

/// What the report found, and what the stream needs of it.
pub(crate) struct Predicted {
    /// The report.
    pub(crate) report: Report,
    /// The ids, in the target, of the changesets not exported that the export names: as
    /// parents, or as the changesets of refs and tags.
    pub(crate) outside: BTreeMap<ChangesetId, Oid>,
}

/// What is known of a changeset while its children are still to come.
struct Known {
    /// The id git gives its commit; `None` for a changeset the target has whose id was not
    /// given, nor follows from one given.
    id: Option<Oid>,
    /// The id of the commit it was imported from, if it was.
    original: Option<Oid>,
    /// What its tree keeps, for its children; for a changeset not exported, found when a
    /// child first needs it.
    tree: Option<TreeState>,
    /// Its children still to come.
    left: u32,
}

/// What the tree of a changeset keeps that its children's trees start from.
#[derive(Clone, Default)]
struct TreeState {
    /// What it keeps outside Urd's tree.
    kept: Arc<Kept>,
    /// The paths of Urd's tree whose names git refuses.
    refused: Arc<Refused>,
}

/// Makes the report of `scope`, of `export` of `api`: each commit's to `each`, parents first.
pub(crate) async fn predict<A: RepoApi>(
    api: &A,
    export: &Export,
    scope: &Scope,
    each: &mut impl FnMut(&CommitReport),
) -> Result<Predicted, ExportError> {
    let has = export.target_has.as_ref();
    let mut known: BTreeMap<ChangesetId, Known> = BTreeMap::new();
    let mut outside = BTreeMap::new();
    for (&parent, &left) in &scope.order.outside {
        let (id, original) = outside_id(api, scope, parent).await?;
        if let Some(id) = id {
            outside.insert(parent, id);
        }
        known.insert(
            parent,
            Known {
                id,
                original,
                tree: None,
                left,
            },
        );
    }
    let mut report = Report {
        date_format: DateFormat::Raw,
        ..Report::default()
    };
    report.held.order = scope.order.items.len();
    let mut trees = Trees::new(TREES);
    let mut permissive = false;
    // Each batch is read while the one before it is gone through.
    let mut chunks = scope.order.items.rchunks(BATCH);
    let mut ready = match chunks.next() {
        Some(chunk) => fetch(api, chunk).await?,
        None => Vec::new(),
    };
    while !ready.is_empty() {
        let next = chunks.next();
        let batch = std::mem::take(&mut ready);
        let (fetched, done) = tokio::join!(
            async {
                match next {
                    Some(chunk) => fetch(api, chunk).await,
                    None => Ok(Vec::new()),
                }
            },
            async {
                for (id, children, changeset, git_tree) in batch {
                    let (commit, state, form_permissive) =
                        predict_one(api, &mut known, &mut trees, has, id, &changeset, git_tree)
                            .await?;
                    permissive |= form_permissive;
                    report.commits.exported += 1;
                    match (&commit.original, &commit.reason) {
                        (None, _) => report.commits.made += 1,
                        (Some(_), None) => report.commits.exact += 1,
                        (Some(_), Some(reason)) => {
                            report.commits.differ += 1;
                            report.reasons.count(reason);
                        }
                    }
                    each(&commit);
                    for parent in &changeset.parents {
                        if let Some(known_parent) = known.get_mut(parent) {
                            known_parent.left = known_parent.left.saturating_sub(1);
                            if known_parent.left == 0 && !scope.pinned.contains(parent) {
                                known.remove(parent);
                            }
                        }
                    }
                    if children > 0 || scope.pinned.contains(&id) {
                        known.insert(
                            id,
                            Known {
                                id: Some(commit.id),
                                original: commit.original,
                                tree: Some(state),
                                left: children,
                            },
                        );
                    }
                    report.held.waiting = report.held.waiting.max(known.len());
                }
                Ok::<(), ExportError>(())
            }
        );
        done?;
        ready = fetched?;
        report.held.trees = report.held.trees.max(trees.len());
    }
    permissive |= references(api, scope, &known, &mut outside, &mut report).await?;
    if permissive {
        report.date_format = DateFormat::RawPermissive;
    }
    Ok(Predicted { report, outside })
}

/// The refs and the tags of `scope`, into `report`, the changesets they name known as
/// `known` says, or not exported: their ids go to `outside`. Gives whether a tagger's date
/// needs `raw-permissive`.
async fn references<A: RepoApi>(
    api: &A,
    scope: &Scope,
    known: &BTreeMap<ChangesetId, Known>,
    outside: &mut BTreeMap<ChangesetId, Oid>,
    report: &mut Report,
) -> Result<bool, ExportError> {
    let mut permissive = false;
    for (out, head) in &scope.refs {
        let (id, original) = id_of(api, scope, known, outside, *head).await?;
        report.refs.push(RefReport {
            name: out.name.clone(),
            branch: [b"refs/heads/".as_slice(), out.branch.as_bytes()].concat(),
            changeset: *head,
            original,
            id,
        });
    }
    for (name, tag) in &scope.tags {
        let (target, target_original) = id_of(api, scope, known, outside, tag.changeset).await?;
        let commit_differs = target_original.is_some_and(|original| original != target);
        let Some(annotation) = &tag.annotation else {
            report.tags.push(TagReport {
                name: name.clone(),
                changeset: tag.changeset,
                annotated: false,
                original: target_original,
                id: target,
                reason: commit_differs.then_some(TagReason::Commit),
            });
            continue;
        };
        let damaged = |error| form_error(tag.changeset, error);
        let (layers, original) = tag_layers(name, annotation).map_err(damaged)?;
        let mut object = target;
        let mut kind = Kind::Commit;
        for layer in &layers {
            permissive |= layer.tagger.as_ref().is_some_and(is_permissive);
            object = layer.id(name, object, kind).map_err(damaged)?;
            kind = Kind::Tag;
        }
        let reason = match original {
            Some(original) if original != object => Some(
                layers
                    .last()
                    .and_then(|outer| outer.lost.clone())
                    .or_else(|| (layers.len() > 1).then_some(TagReason::TagOfTag))
                    .or_else(|| commit_differs.then_some(TagReason::Commit))
                    .unwrap_or(TagReason::Irregular),
            ),
            _ => None,
        };
        report.tags.push(TagReport {
            name: name.clone(),
            changeset: tag.changeset,
            annotated: true,
            original,
            id: object,
            reason,
        });
    }
    Ok(permissive)
}

/// The changesets of `chunk`, from its end, each with its number of children and the git
/// tree the repository gives it: all read at the same time.
async fn fetch<A: RepoApi>(
    api: &A,
    chunk: &[(ChangesetId, u32)],
) -> Result<Vec<(ChangesetId, u32, Changeset, Result<Oid, NoGitTree>)>, ExportError> {
    let ids: Vec<ChangesetId> = chunk.iter().rev().map(|(id, _)| *id).collect();
    let (changesets, git_trees) = tokio::join!(
        api.changesets(&ids),
        join_all(ids.iter().map(|&id| api.git_tree(id)))
    );
    let mut batch = Vec::with_capacity(ids.len());
    for ((&(id, children), changeset), git_tree) in
        chunk.iter().rev().zip(changesets?).zip(git_trees)
    {
        let Some(changeset) = changeset else {
            return Err(ExportError::Api(urd_engine::Error::Unknown(id)));
        };
        batch.push((id, children, changeset, git_tree?));
    }
    Ok(batch)
}

/// The report of the commit of `changeset`, of id `id`, whose git tree the repository
/// gives as `git_tree`; what its tree keeps for its children; whether a date of it needs
/// `raw-permissive`.
#[allow(
    clippy::too_many_arguments,
    reason = "each is a part of what the commit becomes"
)]
async fn predict_one<A: RepoApi>(
    api: &A,
    known: &mut BTreeMap<ChangesetId, Known>,
    trees: &mut Trees,
    has: Option<&super::TargetHas>,
    id: ChangesetId,
    changeset: &Changeset,
    git_tree: Result<Oid, NoGitTree>,
) -> Result<(CommitReport, TreeState, bool), ExportError> {
    let form = CommitForm::of(changeset).map_err(|error| form_error(id, error))?;
    let original = sha1(id, changeset)?;
    let mut parents = Vec::with_capacity(changeset.parents.len());
    let mut parent_differs = None;
    for parent in &changeset.parents {
        let Some(known_parent) = known.get(parent) else {
            return Err(ExportError::Damaged {
                changeset: id,
                what: format!("its parent {parent} comes after it"),
            });
        };
        let Some(parent_id) = known_parent.id else {
            return Err(ExportError::Unknown {
                changeset: id,
                parent: *parent,
            });
        };
        if parent_differs.is_none() && known_parent.original != Some(parent_id) {
            parent_differs = Some(*parent);
        }
        parents.push(parent_id);
    }
    let base = match changeset.parents.first() {
        None => TreeState::default(),
        Some(first) => base_of(api, known, *first).await?,
    };
    let kept = if changeset.extra.contains_key(OUTSIDE) || changeset.extra.contains_key(MODES) {
        Arc::new(
            base.kept
                .after(changeset)
                .map_err(|damage| ExportError::Damaged {
                    changeset: id,
                    what: damage.to_string(),
                })?,
        )
    } else {
        Arc::clone(&base.kept)
    };
    let refused = refused_after(api, id, changeset, &base.refused).await?;
    let state = TreeState { kept, refused };
    let (tree, tree_reason) = tree_of(api, trees, has, id, &state, git_tree).await?;
    let predicted =
        oid(Kind::Commit, &form.bytes(tree, &parents)).map_err(|_| ExportError::Damaged {
            changeset: id,
            what: "a commit refused by SHA-1's detection of collisions".to_owned(),
        })?;
    let reason = match original {
        Some(original) if original != predicted => Some(
            form.lost
                .clone()
                .or(tree_reason)
                .or(parent_differs.map(Reason::Parent))
                .unwrap_or(Reason::Tree),
        ),
        _ => None,
    };
    let commit = CommitReport {
        changeset: id,
        original,
        id: predicted,
        reason,
    };
    Ok((commit, state, form.permissive))
}

/// What the tree of the first parent `first` keeps: known, or found from its first parents
/// and its tree if it is not exported, and kept for its other children.
async fn base_of<A: RepoApi>(
    api: &A,
    known: &mut BTreeMap<ChangesetId, Known>,
    first: ChangesetId,
) -> Result<TreeState, ExportError> {
    if let Some(state) = known.get(&first).and_then(|known| known.tree.clone()) {
        return Ok(state);
    }
    let state = TreeState {
        kept: Arc::new(keys::kept_at(api, first).await?),
        refused: Arc::new(refused_in(api, first).await?),
    };
    if let Some(known_first) = known.get_mut(&first) {
        known_first.tree = Some(state.clone());
    }
    Ok(state)
}

/// The id of the tree the stream writes of the changeset `id`, whose tree keeps `state` and
/// whose git tree the repository gives as `git_tree`; and why it is not the tree the commit
/// had, if it is not.
async fn tree_of<A: RepoApi>(
    api: &A,
    trees: &mut Trees,
    has: Option<&super::TargetHas>,
    id: ChangesetId,
    state: &TreeState,
    git_tree: Result<Oid, NoGitTree>,
) -> Result<(Oid, Option<Reason>), ExportError> {
    // Git can't hold a conflict, whatever else the tree keeps.
    if let Err(why @ NoGitTree::Conflict { .. }) = &git_tree {
        return Err(ExportError::NoGitTree {
            changeset: id,
            why: why.clone(),
        });
    }
    let differs = kept_differs(&state.kept, has);
    if differs.is_none() && state.refused.is_empty() {
        return match git_tree {
            Ok(tree) => Ok((tree, None)),
            Err(NoGitTree::NoBlobId { path, .. }) => Ok((
                stream_tree(api, id, &state.kept, has, trees).await?,
                Some(Reason::Entry {
                    path: path.as_str().as_bytes().to_vec(),
                    why: Uncarried::NoBlobId,
                }),
            )),
            Err(why) => Err(ExportError::NoGitTree { changeset: id, why }),
        };
    }
    let tree = stream_tree(api, id, &state.kept, has, trees).await?;
    let reason = match differs {
        Some((path, Why::Mode(mode))) => Reason::Mode { path, mode },
        Some((path, Why::Entry(why))) => Reason::Entry { path, why },
        None => Reason::Entry {
            path: state
                .refused
                .first()
                .map_or_else(Vec::new, |path| path.as_str().as_bytes().to_vec()),
            why: Uncarried::Name,
        },
    };
    Ok((tree, Some(reason)))
}

/// What `refused`, at the first parent of `changeset`, becomes at it, after its file
/// changes.
async fn refused_after<A: RepoApi>(
    api: &A,
    id: ChangesetId,
    changeset: &Changeset,
    refused: &Arc<Refused>,
) -> Result<Arc<Refused>, ExportError> {
    let mut next: Option<Refused> = None;
    let mut apply = |path: &RepoPath, change: &FileChange| match change {
        FileChange::Change { kind, .. } => {
            if !refused.is_empty() || refused_path(path.as_str().as_bytes(), entry_kind(*kind)) {
                next.get_or_insert_with(|| (**refused).clone())
                    .on_change(path, *kind);
            }
        }
        // A conflict is no file of git's: refused with the changeset's git tree.
        FileChange::Delete | FileChange::Conflict { .. } => {
            if !refused.is_empty() {
                next.get_or_insert_with(|| (**refused).clone())
                    .on_delete(path);
            }
        }
    };
    match &changeset.file_changes {
        FileChanges::Inline(changes) => {
            for (path, change) in changes {
                apply(path, change);
            }
        }
        FileChanges::Sharded(_) => {
            let mut after: Option<RepoPath> = None;
            loop {
                let page = api.file_changes(id, after.as_ref(), MAX_PAGE).await?;
                for (path, change) in &page.changes {
                    apply(path, change);
                }
                after = page.changes.last().map(|(path, _)| path.clone());
                if !page.more {
                    break;
                }
            }
        }
    }
    Ok(next.map_or_else(|| Arc::clone(refused), Arc::new))
}

/// The id, in the target, of `changeset`, which the export does not write, and the id it
/// had in git: the one given, or the one it had, below a changeset given at the id it had.
pub(crate) async fn outside_id<A: RepoApi>(
    api: &A,
    scope: &Scope,
    changeset: ChangesetId,
) -> Result<(Option<Oid>, Option<Oid>), ExportError> {
    let Some(read) = api.changesets(&[changeset]).await?.pop().flatten() else {
        return Err(ExportError::Api(urd_engine::Error::Unknown(changeset)));
    };
    let original = sha1(changeset, &read)?;
    if let Some(&id) = scope.has.get(&changeset) {
        return Ok((Some(id), original));
    }
    if original.is_some() {
        for &given in &scope.exact_has {
            if api.is_ancestor(changeset, given).await? {
                return Ok((original, original));
            }
        }
    }
    Ok((None, original))
}

/// The id git gives the commit of `changeset`, a ref's or a tag's, and the id it had.
async fn id_of<A: RepoApi>(
    api: &A,
    scope: &Scope,
    known: &BTreeMap<ChangesetId, Known>,
    outside: &mut BTreeMap<ChangesetId, Oid>,
    changeset: ChangesetId,
) -> Result<(Oid, Option<Oid>), ExportError> {
    if let Some(Known {
        id: Some(id),
        original,
        ..
    }) = known.get(&changeset)
    {
        return Ok((*id, *original));
    }
    let (id, original) = outside_id(api, scope, changeset).await?;
    let Some(id) = id else {
        return Err(ExportError::Unknown {
            changeset,
            parent: changeset,
        });
    };
    outside.insert(changeset, id);
    Ok((id, original))
}

/// The error of the form of the commit or the tag of `changeset`.
pub(crate) fn form_error(changeset: ChangesetId, error: FormError) -> ExportError {
    match error {
        FormError::Damaged(what) => ExportError::Damaged { changeset, what },
        FormError::TooLarge => ExportError::TooLarge { changeset },
    }
}
