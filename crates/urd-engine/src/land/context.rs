//! The context of a conflict, as a sync, a land and an amend answer it: what whoever
//! resolves it reads first. The three files (the base, our side, the side merged against);
//! when they are text, the hunks the merge by lines leaves in conflict, each with its lines
//! on the three and the text of both sides, bounded; and why the other side changed: the
//! changesets of the other side that touched the path, each with its change id, message,
//! author and the names of its change's `plan` attachments, whose contents are read on
//! demand.

use std::collections::{BTreeMap, btree_map};
use std::ops::Range;

use urd_env::Env;
use urd_meta::MetaBackend;
use urd_store::ObjectBackend;
use urd_types::changeset::Person;
use urd_types::id::{ChangeId, ChangesetId};
use urd_types::path::RepoPath;
use urd_types::tree::File;

use super::MAX_MERGE_BYTES;
use crate::{AttachSubject, AttachmentKind, AttachmentName, Engine, Error, RegionMap, RepoApi};

/// The most conflicts of one answer given their context: those after it have none.
pub const MAX_CONTEXT_FILES: usize = 64;

/// The most hunks the context of one conflict gives.
pub const MAX_CONTEXT_HUNKS: usize = 32;

/// The most bytes of a side's text one hunk gives: past it, the text is cut.
pub const MAX_HUNK_TEXT: usize = 4096;

/// The most bytes of the message of a changeset of the other side the context gives: past
/// it, the message is cut on a character's boundary.
pub const MAX_WHY_MESSAGE: usize = 4096;

/// What whoever resolves a conflict reads first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ConflictContext {
    /// The file at the base, if one is there.
    pub base: Option<File>,
    /// Our side's file: the stack's; none where it removed the file.
    pub ours: Option<File>,
    /// The other side's file: that of the head merged against; none where it removed it.
    pub theirs: Option<File>,
    /// When the three are text, the hunks the merge by lines leaves in conflict, in their
    /// order: at most [`MAX_CONTEXT_HUNKS`].
    pub hunks: Vec<ConflictHunk>,
    /// Whether more hunks follow those given.
    pub more_hunks: bool,
    /// The changesets of the other side that touched the path, newest first, as far as the
    /// answer looks for them.
    pub why: Vec<OtherChange>,
}

/// A hunk both sides changed differently: its lines on the base and on each side, counted
/// from 0, end excluded; and the text of both sides.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ConflictHunk {
    /// Its lines on the base.
    pub base: Range<u64>,
    /// Its lines on our side.
    pub ours: Range<u64>,
    /// Its lines on the other side.
    pub theirs: Range<u64>,
    /// Our side's text: at most [`MAX_HUNK_TEXT`] bytes.
    pub ours_text: Vec<u8>,
    /// The other side's text: at most [`MAX_HUNK_TEXT`] bytes.
    pub theirs_text: Vec<u8>,
    /// Whether a side's text was cut.
    pub cut: bool,
}

/// A changeset of the other side that touched a conflict's path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OtherChange {
    /// The changeset.
    pub id: ChangesetId,
    /// Its change id, if it has one.
    pub change: Option<ChangeId>,
    /// Its message: at most [`MAX_WHY_MESSAGE`] bytes.
    pub message: String,
    /// Its author.
    pub author: Person,
    /// The names of its change's `plan` attachments, in order.
    pub plans: Vec<AttachmentName>,
}

/// The changesets of the other side read for the contexts of one answer, each once.
#[derive(Default)]
pub(crate) struct Whys(BTreeMap<ChangesetId, Option<OtherChange>>);

/// The context of the conflict at `path`, whose files are `[base, ours, theirs]`, the
/// changesets `why` of the other side having touched it: the contents read by `engine`, in
/// the namespace `regions` gives the path, with its caller's rights (none read, no hunks).
pub(crate) async fn context<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    path: &RepoPath,
    [base, ours, theirs]: [Option<File>; 3],
    why: &[ChangesetId],
    whys: &mut Whys,
) -> Result<ConflictContext, Error> {
    let mut context = ConflictContext {
        base,
        ours,
        theirs,
        ..ConflictContext::default()
    };
    hunks(engine, regions, path, &mut context).await?;
    context.why = whys.read(engine, why).await?;
    Ok(context)
}

impl Whys {
    /// The changesets `ids` of the other side, each read by `engine` once for all the calls
    /// on `self`, in their order: those the repository does not hold left out.
    pub(crate) async fn read<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
        ids: &[ChangesetId],
    ) -> Result<Vec<OtherChange>, Error> {
        let mut read = Vec::with_capacity(ids.len());
        for &id in ids {
            if let btree_map::Entry::Vacant(slot) = self.0.entry(id) {
                slot.insert(other_change(engine, id).await?);
            }
            if let Some(Some(other)) = self.0.get(&id) {
                read.push(other.clone());
            }
        }
        Ok(read)
    }
}

/// Fills the hunks of `context` when both sides have a file and the three are text, not
/// too large to merge, and readable.
async fn hunks<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    path: &RepoPath,
    context: &mut ConflictContext,
) -> Result<(), Error> {
    let (Some(ours), Some(theirs)) = (context.ours, context.theirs) else {
        return Ok(());
    };
    let files = [context.base, Some(ours), Some(theirs)];
    if files
        .iter()
        .flatten()
        .any(|file| file.size > MAX_MERGE_BYTES)
    {
        return Ok(());
    }
    let ns = regions.namespace_of(path);
    let mut read = Vec::with_capacity(3);
    for file in files {
        let Some(file) = file else {
            read.push(Vec::new());
            continue;
        };
        match engine.read_content_in(&ns, file.content).await {
            Ok(Some(bytes)) => read.push(bytes),
            // Gone, or not the caller's to read: no hunks.
            Ok(None) | Err(Error::Refused(_)) => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    let [base, ours, theirs] = read.as_slice() else {
        return Ok(());
    };
    let Ok(merged) = urd_text::merge(base, ours, theirs) else {
        return Ok(());
    };
    for chunk in merged
        .chunks()
        .iter()
        .filter(|chunk| chunk.kind == urd_text::Kind::Conflict)
    {
        if context.hunks.len() == MAX_CONTEXT_HUNKS {
            context.more_hunks = true;
            break;
        }
        let (ours_text, ours_cut) = cut(ours, &chunk.left);
        let (theirs_text, theirs_cut) = cut(theirs, &chunk.right);
        context.hunks.push(ConflictHunk {
            base: lines(base, &chunk.base),
            ours: lines(ours, &chunk.left),
            theirs: lines(theirs, &chunk.right),
            ours_text,
            theirs_text,
            cut: ours_cut || theirs_cut,
        });
    }
    Ok(())
}

/// The lines of `bytes` that the bytes `range` cover, counted from 0, end excluded.
#[allow(
    clippy::naive_bytecount,
    reason = "the lines of files a merge takes, bounded, with no crate to count them"
)]
fn lines(bytes: &[u8], range: &Range<usize>) -> Range<u64> {
    let count = |slice: &[u8]| slice.iter().filter(|&&byte| byte == b'\n').count() as u64;
    let start = count(bytes.get(..range.start).unwrap_or_default());
    let inside = bytes.get(range.clone()).unwrap_or_default();
    let partial = u64::from(inside.last().is_some_and(|&byte| byte != b'\n'));
    start..start + count(inside) + partial
}

/// The bytes `range` of `bytes`, at most [`MAX_HUNK_TEXT`] of them, and whether they were
/// cut.
fn cut(bytes: &[u8], range: &Range<usize>) -> (Vec<u8>, bool) {
    let inside = bytes.get(range.clone()).unwrap_or_default();
    let kept = inside.get(..MAX_HUNK_TEXT).unwrap_or(inside);
    (kept.to_vec(), kept.len() < inside.len())
}

/// The changeset `id` of the other side, as a context names it; none if the repository
/// does not hold it.
async fn other_change<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: ChangesetId,
) -> Result<Option<OtherChange>, Error> {
    let Some(changeset) = engine.changeset(id).await? else {
        return Ok(None);
    };
    let mut message = changeset.message;
    if message.len() > MAX_WHY_MESSAGE {
        let mut end = MAX_WHY_MESSAGE;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
    }
    let mut plans = Vec::new();
    if let Some(change) = changeset.change_id
        && let Ok(kind) = AttachmentKind::new(AttachmentKind::PLAN)
    {
        // A repository that keeps no attachments has no plans to name.
        if let Ok(attached) = engine
            .attachments(&AttachSubject::Change(change), Some(&kind))
            .await
        {
            plans = attached
                .into_iter()
                .map(|attachment| attachment.name)
                .collect();
        }
    }
    Ok(Some(OtherChange {
        id,
        change: changeset.change_id,
        message,
        author: changeset.author,
        plans,
    }))
}
