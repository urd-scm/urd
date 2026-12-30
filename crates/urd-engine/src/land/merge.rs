//! The merge of a land, outside the round of the ref's lands: the files its stack and the
//! ref both changed, merged against the ref's head as the caller reads it, so that the
//! member lands with them settled and the round checks only what landed since.
//!
//! A file merges as a working copy that moves merges it ([`crate::merge`]): ours is the
//! stack's side, theirs what landed, the base the stack's base; the rules are those of the
//! attributes file of the head merged against, read once; the syntax-tree merge is the one
//! the engine's merger gives for this land, dropped once its files are merged. A file of
//! more than [`MAX_MERGE_BYTES`] on a side is not merged, nor one left once the land's time
//! to merge has run out. The conflicts the steps before leave are looked up among the
//! resolutions the ref keeps, at step 5 ([`known`](super::known)); a file left in conflict
//! still is named in the refusal, for its workspace to remember.

use std::collections::BTreeMap;
use std::sync::Arc;

use urd_env::Env;
use urd_meta::MetaBackend;
use urd_store::ObjectBackend;
use urd_text::{Attributes, SyntaxMerge};
use urd_types::changeset::FileChange;
use urd_types::id::{ChangesetId, TreeId};
use urd_types::path::RepoPath;
use urd_types::tree::File;

use super::{
    Checks, ConflictKind, Context, Found, LandMergedFile, LandRefusal, LandRequest,
    MAX_MERGE_BYTES, MAX_OPS, Mode, Nodes, check, stack_of,
};
use crate::merge::{Decision, FileMerge, How, Place, Unsettled, both, decide, read_attributes};
use crate::state::RefusedFile;
use crate::{Engine, Error, MergeConflictKind, RefName};

/// The files of a stack merged outside the round, against a head of the ref.
#[derive(Clone, Debug)]
pub(crate) struct Premerged {
    /// The head of the ref they were merged against.
    pub(super) against: ChangesetId,
    /// The base of the stack then.
    pub(super) base: Option<ChangesetId>,
    /// What lands at each path merged.
    pub(super) files: BTreeMap<RepoPath, FileChange>,
    /// The record of each file merged.
    pub(super) merged: Vec<LandMergedFile>,
}

/// What a merge outside the round gives.
pub(super) enum Outside {
    /// The files merged: the member lands with them.
    Merged(Premerged),
    /// A refusal, with the files that did not settle, and those of them the ladder merged
    /// by lines and left in conflict, to remember.
    Refused(LandRefusal, Vec<RefusedFile>),
    /// Nothing to merge as things are: the workspace moved, the ref is gone, the stack is
    /// refused. The member lands again as it is, and the round answers it.
    Again,
}

/// Merges the files of the stack of `request` that it and the ref both changed, against
/// the ref's head as read now, for the caller `engine` acts for; the files left after
/// `deadline`, in milliseconds since the Unix epoch, are conflicts.
pub(super) async fn outside<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    request: &LandRequest,
    deadline: i64,
) -> Result<Outside, Error> {
    let Some(head) = crate::refs::reference(engine, &request.onto).await? else {
        return Ok(Outside::Again);
    };
    let Some((record, version)) = engine.read_record(&request.workspace).await? else {
        return Ok(Outside::Again);
    };
    let Some(top) = record.head.filter(|_| version == request.expected) else {
        return Ok(Outside::Again);
    };
    let (stack, base) = match stack_of(engine, top, head.head).await? {
        Ok(found) if !found.0.is_empty() => found,
        _ => return Ok(Outside::Again),
    };
    let (regions, regions_version) = engine.read_regions().await?;
    let against = engine.tree_of(head.head).await?;
    let attributes = read_attributes(engine, &regions, Some(against)).await?;
    let syntax = match &engine.landing.merger {
        Some(merger) => merger.syntax().await,
        None => None,
    };
    let context = Context {
        engine,
        caller: engine,
        request,
        fresh: None,
        head: &head,
        tip: head.head,
        regions: &regions,
        regions_version,
        millis: engine.millis(),
        room: MAX_OPS,
    };
    let mut merging = Merging::new(
        attributes,
        syntax.as_ref(),
        deadline,
        Some(&request.onto),
        against,
    );
    let mut nodes = Nodes::new(&engine.objects);
    let checks = check(
        &context,
        &mut nodes,
        &stack,
        base,
        top,
        Mode::Merge(&mut merging),
    )
    .await?;
    Ok(match checks {
        Checks::Done(checked) => Outside::Merged(Premerged {
            against: head.head,
            base,
            files: checked
                .resolved
                .into_iter()
                .map(|(path, (_, change))| (path, change))
                .collect(),
            merged: checked.merged,
        }),
        Checks::Refused(why) => Outside::Refused(why, merging.refused),
        Checks::Merge => Outside::Again,
    })
}

/// What the merges of one land use.
pub(crate) struct Merging<'a> {
    /// The rules of the attributes file of the head merged against.
    attributes: Option<Arc<Attributes>>,
    /// The syntax-tree merge of this land.
    syntax: Option<&'a Arc<dyn SyntaxMerge>>,
    /// When the time to merge runs out, in milliseconds since the Unix epoch.
    deadline: i64,
    /// The ref landed onto, whose resolutions step 5 looks up; none for the rebase of an
    /// amend, which looks up none.
    onto: Option<&'a RefName>,
    /// The tree of the head merged against.
    against: TreeId,
    /// The files the ladder merged by lines and left in conflict.
    refused: Vec<RefusedFile>,
}

impl<'a> Merging<'a> {
    /// What the merges of one land, or of the rebase of one amend, use: the rules of the
    /// attributes file of the tree `against` merged against, the syntax-tree merge, the time
    /// they end, in milliseconds since the Unix epoch, and the ref whose resolutions step 5
    /// looks up, if any.
    pub(super) fn new(
        attributes: Option<Arc<Attributes>>,
        syntax: Option<&'a Arc<dyn SyntaxMerge>>,
        deadline: i64,
        onto: Option<&'a RefName>,
        against: TreeId,
    ) -> Self {
        Self {
            attributes,
            syntax,
            deadline,
            onto,
            against,
            refused: Vec::new(),
        }
    }

    /// The merge of the file at `path`, whose versions `[base, landed, stack]` are those of
    /// the stack's base, of the head merged against and of the stack's head: what lands at
    /// the path, and its record if a merge settled it; or the conflict.
    pub(super) async fn file<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        context: &Context<'_, E, O, M>,
        path: &RepoPath,
        sides: [Option<File>; 3],
    ) -> Result<Result<(FileChange, Option<LandMergedFile>), Found>, Error> {
        // The caller's engine reads and stores the contents, as the caller may.
        self.settle(context.caller, context.regions, path, sides)
            .await
    }

    /// [`file`](Self::file), with the engine of the caller, `engine`, which reads and stores
    /// the contents, and the regions that place them.
    pub(super) async fn settle<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
        regions: &crate::RegionMap,
        path: &RepoPath,
        [base, landed, stack]: [Option<File>; 3],
    ) -> Result<Result<(FileChange, Option<LandMergedFile>), Found>, Error> {
        let ours = stack.map_or(Place::Absent, Place::File);
        let record = |step| {
            Some(LandMergedFile {
                path: path.clone(),
                step,
            })
        };
        let (base, ours, theirs) = match decide(base, &ours, landed) {
            // The same file on both sides: nothing merged.
            Decision::Same => return Ok(Ok((written(landed), None))),
            Decision::Take(file) => return Ok(Ok((written(file), record(None)))),
            Decision::Conflict(kind) => return Ok(Err((kind_of(kind, false), Vec::new()))),
            Decision::Both { base, ours, theirs } => (base, ours, theirs),
        };
        let large = [base, Some(ours), Some(theirs)]
            .iter()
            .flatten()
            .any(|file| file.size > MAX_MERGE_BYTES);
        if large {
            return Ok(Err((ConflictKind::TooLarge, Vec::new())));
        }
        if engine.millis() >= self.deadline {
            return Ok(Err((ConflictKind::TimeLimit, Vec::new())));
        }
        let how = How {
            attributes: self.attributes.as_ref(),
            syntax: self.syntax,
            known: self.onto,
        };
        let ns = regions.namespace_of(path);
        Ok(
            match both(engine, &ns, path, how, base, ours, theirs).await? {
                FileMerge::Merged(file, settled) => {
                    let step = settled.iter().map(|settled| settled.step).max();
                    Ok((written(Some(file)), record(step)))
                }
                FileMerge::Conflict(Unsettled {
                    kind,
                    command,
                    tried,
                }) => {
                    if let Some(onto) = self.onto
                        && kind == MergeConflictKind::Content
                        && !command
                        && !tried.is_empty()
                    {
                        self.refused.push(RefusedFile {
                            path: path.clone(),
                            onto: onto.clone(),
                            against: self.against,
                            base: base.map(|file| file.content),
                            ours: ours.content,
                            theirs: theirs.content,
                        });
                    }
                    Err((kind_of(kind, command), tried))
                }
            },
        )
    }
}

/// The change that writes `file`, or deletes the path.
fn written(file: Option<File>) -> FileChange {
    match file {
        Some(file) => FileChange::Change {
            content: file.content,
            size: file.size,
            kind: file.kind,
            copy_from: None,
        },
        None => FileChange::Delete,
    }
}

/// The kind of a land's conflict for a merge's `kind`; `command` if the rule of the path is
/// `regenerate`.
fn kind_of(kind: MergeConflictKind, command: bool) -> ConflictKind {
    match kind {
        MergeConflictKind::Content | MergeConflictKind::Binary if command => {
            ConflictKind::NeedsCommand
        }
        MergeConflictKind::Binary => ConflictKind::Binary,
        MergeConflictKind::TooLarge => ConflictKind::TooLarge,
        MergeConflictKind::Removed => ConflictKind::DeleteChange,
        MergeConflictKind::Kind => ConflictKind::Kind,
        MergeConflictKind::Directory => ConflictKind::Nested,
        _ => ConflictKind::BothChanged,
    }
}
