//! The stream: each commit parents first, its new contents inline, then the refs and the
//! tags.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::iter::Peekable;

use urd_engine::{MAX_PAGE, NoGitTree, RepoApi};
use urd_git::oid::Oid;
use urd_git::stream::{
    Change, Command, Commit, CommitIsh, Data, DataRef, DateFormat, Feature, Mark, Modify, Path,
    Reset, Tag, Writer,
};
use urd_git::tree::EntryKind;
use urd_types::changeset::{Changeset, FileChange, FileChanges};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::path::RepoPath;

use super::contents::{Contents, Met};
use super::form::{CommitForm, tag_layers};
use super::keys::{OutsideChange, order, outside_changes};
use super::order::{Scope, stream_name};
use super::predict::{Predicted, form_error};
use super::tree::{entry_kind, outside_entry, refused_path};
use super::{BATCH, Export, ExportError, TargetHas};

/// Writes the stream of `scope`, of `export` of `api`, whose report is `predicted`, to
/// `out`; gives it back, with how many contents it wrote.
pub(crate) async fn write<A: RepoApi, W: Write>(
    api: &A,
    export: &Export,
    scope: &Scope,
    predicted: &Predicted,
    out: W,
) -> Result<(W, usize), ExportError> {
    let has = export.target_has.as_ref();
    let mut writer = Writer::new(out);
    writer.command(&Command::Feature(feature(b"done", None)))?;
    if predicted.report.date_format == DateFormat::RawPermissive {
        writer.command(&Command::Feature(feature(
            b"date-format",
            Some(b"raw-permissive"),
        )))?;
    }
    // How each changeset is named, while its children are still to come.
    let mut names: BTreeMap<ChangesetId, (CommitIsh, u32)> = BTreeMap::new();
    for (&parent, &left) in &scope.order.outside {
        if let Some(&id) = predicted.outside.get(&parent) {
            names.insert(parent, (CommitIsh::Id(id), left));
        }
    }
    let mut contents = Contents::default();
    let mut marks = Marks(0);
    // The changeset written last.
    let mut last: Option<ChangesetId> = None;
    let Some(branch) = &scope.carrier else {
        // No ref and no tag: nothing reaches any changeset.
        writer.command(&Command::Done)?;
        return Ok((writer.finish()?, 0));
    };
    // Each batch is read while the one before it is written.
    let mut chunks = scope.order.items.rchunks(BATCH);
    let mut ready = match chunks.next() {
        Some(chunk) => fetch(api, chunk).await?,
        None => Vec::new(),
    };
    while !ready.is_empty() {
        let next = chunks.next();
        let batch = chained(std::mem::take(&mut ready), last);
        last = batch.last().map(|(id, _, _)| *id);
        contents.ahead(api, &batch).await?;
        let (fetched, done) = tokio::join!(
            async {
                match next {
                    Some(chunk) => fetch(api, chunk).await,
                    None => Ok(Vec::new()),
                }
            },
            async {
                for (id, children, changeset) in batch {
                    let mark = marks.next();
                    write_commit(
                        api,
                        &mut writer,
                        has,
                        &mut contents,
                        &names,
                        branch,
                        mark,
                        id,
                        &changeset,
                    )
                    .await?;
                    for parent in &changeset.parents {
                        if let Some((_, left)) = names.get_mut(parent) {
                            *left = left.saturating_sub(1);
                            if *left == 0 && !scope.pinned.contains(parent) {
                                names.remove(parent);
                            }
                        }
                    }
                    if children > 0 || scope.pinned.contains(&id) {
                        names.insert(id, (CommitIsh::Mark(mark), children));
                    }
                }
                Ok::<(), ExportError>(())
            }
        );
        done?;
        ready = fetched?;
    }
    write_references(&mut writer, scope, predicted, &names, &mut marks)?;
    writer.command(&Command::Done)?;
    Ok((writer.finish()?, contents.len()))
}

/// Writes the refs and the tags of `scope`, whose report is `predicted`: each names its
/// changeset by its mark if it was written, as `names` says, else by the id the target has
/// for it.
fn write_references<W: Write>(
    writer: &mut Writer<W>,
    scope: &Scope,
    predicted: &Predicted,
    names: &BTreeMap<ChangesetId, (CommitIsh, u32)>,
    marks: &mut Marks,
) -> Result<(), ExportError> {
    // A ref or a tag names its changeset by its mark if it was written, else by the id the
    // target has for it.
    let name_of = |changeset: ChangesetId| -> Result<CommitIsh, ExportError> {
        if let Some((name, _)) = names.get(&changeset) {
            return Ok(name.clone());
        }
        predicted
            .outside
            .get(&changeset)
            .map(|&id| CommitIsh::Id(id))
            .ok_or(ExportError::Unknown {
                changeset,
                parent: changeset,
            })
    };
    for (out, head) in &scope.refs {
        let branch = [b"refs/heads/".as_slice(), out.branch.as_bytes()].concat();
        writer.command(&Command::Reset(Reset {
            branch: reference(&branch),
            from: Some(name_of(*head)?),
        }))?;
    }
    for (name, tag) in &scope.tags {
        let target = name_of(tag.changeset)?;
        let Some(annotation) = &tag.annotation else {
            let whole = [b"refs/tags/".as_slice(), name.as_str().as_bytes()].concat();
            writer.command(&Command::Reset(Reset {
                branch: reference(&whole),
                from: Some(target),
            }))?;
            continue;
        };
        let (layers, _) =
            tag_layers(name, annotation).map_err(|error| form_error(tag.changeset, error))?;
        let count = layers.len();
        let mut from = target;
        for (n, layer) in layers.into_iter().enumerate() {
            if n > 0 {
                // The tag written under this name before is dropped, as git's own export
                // does: git refuses two updates of one reference.
                let whole = [b"refs/tags/".as_slice(), name.as_str().as_bytes()].concat();
                writer.command(&Command::Reset(Reset {
                    branch: reference(&whole),
                    from: Some(CommitIsh::Id(Oid::from_sha1([0; 20]))),
                }))?;
            }
            // Each tag a tag of a tag names in turn is marked, for the next to name it.
            let mark = (n + 1 < count).then(|| marks.next());
            writer.command(&Command::Tag(Box::new(Tag {
                name: reference(name.as_str().as_bytes()),
                mark,
                from,
                original_oid: None,
                tagger: layer.tagger,
                message: Data {
                    bytes: layer.message,
                    line_feed: true,
                },
            })))?;
            let Some(mark) = mark else { break };
            from = CommitIsh::Mark(mark);
        }
    }
    Ok(())
}

/// The marks of the stream, from 1, one per commit and per tag a tag of a tag names.
struct Marks(u64);

impl Marks {
    fn next(&mut self) -> Mark {
        self.0 += 1;
        Mark::new(self.0).unwrap_or_else(unreachable_mark)
    }
}

/// A mark counted from 1 is never 0: this is never reached.
#[allow(clippy::panic, reason = "marks are counted from 1")]
fn unreachable_mark() -> Mark {
    panic!("a mark of 0")
}

/// The feature `name`, with `argument`, both known to be one.
fn feature(name: &[u8], argument: Option<&[u8]>) -> Feature {
    Feature::new(name, argument).unwrap_or_else(|_| unreachable_feature())
}

/// The features written are known to be ones: this is never reached.
#[allow(clippy::panic, reason = "the features written are known")]
fn unreachable_feature() -> Feature {
    panic!("a feature refused")
}

/// The name of git's reference `name`, made of a name of Urd's, which git always takes.
fn reference(name: &[u8]) -> urd_git::stream::RefName {
    stream_name(name).unwrap_or_else(unreachable_name)
}

/// A name of a ref or a tag of Urd, under `refs/heads/` or `refs/tags/`, is always one git
/// takes: this is never reached.
#[allow(clippy::panic, reason = "a name of Urd's is always one of git's")]
fn unreachable_name() -> urd_git::stream::RefName {
    panic!("a name of Urd's that git refuses")
}

/// The changesets of `batch`, parents first, in an order that keeps a changeset right
/// after its first parent where it can, `last` being the one written before them: each
/// time the stream goes to another line of history, `git fast-import` loads the tree of
/// the commit it goes on from. The batch comes in the order of generations, where the lines
/// of history are mixed.
fn chained(
    batch: Vec<(ChangesetId, u32, Changeset)>,
    mut last: Option<ChangesetId>,
) -> Vec<(ChangesetId, u32, Changeset)> {
    let at: BTreeMap<ChangesetId, usize> = batch
        .iter()
        .enumerate()
        .map(|(index, (id, _, _))| (*id, index))
        .collect();
    // For each changeset, its parents in the batch not written yet, and its children in it.
    let mut waiting = vec![0_usize; batch.len()];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); batch.len()];
    // The changesets of the batch by their first parent's id.
    let mut by_first: BTreeMap<ChangesetId, Vec<usize>> = BTreeMap::new();
    for (index, (_, _, changeset)) in batch.iter().enumerate() {
        for parent in &changeset.parents {
            if let Some(&parent) = at.get(parent) {
                waiting[index] += 1;
                children[parent].push(index);
            }
        }
        if let Some(first) = changeset.parents.first() {
            by_first.entry(*first).or_default().push(index);
        }
    }
    let mut ready: BTreeSet<usize> = (0..batch.len())
        .filter(|&index| waiting[index] == 0)
        .collect();
    let mut order = Vec::with_capacity(batch.len());
    while let Some(&first_ready) = ready.first() {
        let next = last
            .and_then(|last| by_first.get(&last))
            .and_then(|indices| indices.iter().find(|index| ready.contains(index)))
            .copied()
            .unwrap_or(first_ready);
        ready.remove(&next);
        order.push(next);
        for &child in &children[next] {
            waiting[child] -= 1;
            if waiting[child] == 0 {
                ready.insert(child);
            }
        }
        last = Some(batch[next].0);
    }
    let mut slots: Vec<Option<(ChangesetId, u32, Changeset)>> =
        batch.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|index| slots.get_mut(index).and_then(Option::take))
        .collect()
}

/// The changesets of `chunk`, from its end, each with its number of children: read at the
/// same time.
async fn fetch<A: RepoApi>(
    api: &A,
    chunk: &[(ChangesetId, u32)],
) -> Result<Vec<(ChangesetId, u32, Changeset)>, ExportError> {
    let ids: Vec<ChangesetId> = chunk.iter().rev().map(|(id, _)| *id).collect();
    let mut batch = Vec::with_capacity(ids.len());
    for (&(id, children), changeset) in chunk.iter().rev().zip(api.changesets(&ids).await?) {
        let Some(changeset) = changeset else {
            return Err(ExportError::Api(urd_engine::Error::Unknown(id)));
        };
        batch.push((id, children, changeset));
    }
    Ok(batch)
}

/// Writes the commit of `changeset`, of id `id`, marked `mark`, on `branch`, its parents
/// named as `names` says.
#[allow(
    clippy::too_many_arguments,
    reason = "the writer, what it wrote, and what it writes"
)]
async fn write_commit<A: RepoApi, W: Write>(
    api: &A,
    writer: &mut Writer<W>,
    has: Option<&TargetHas>,
    contents: &mut Contents,
    names: &BTreeMap<ChangesetId, (CommitIsh, u32)>,
    branch: &urd_git::stream::RefName,
    mark: Mark,
    id: ChangesetId,
    changeset: &Changeset,
) -> Result<(), ExportError> {
    let form = CommitForm::of(changeset).map_err(|error| form_error(id, error))?;
    let mut parents = Vec::with_capacity(changeset.parents.len());
    for parent in &changeset.parents {
        let Some((name, _)) = names.get(parent) else {
            return Err(ExportError::Unknown {
                changeset: id,
                parent: *parent,
            });
        };
        parents.push(name.clone());
    }
    if parents.is_empty() {
        // A root: the branch starts empty, else git takes its last commit for the parent.
        writer.command(&Command::Reset(Reset {
            branch: branch.clone(),
            from: None,
        }))?;
    }
    let mut parents = parents.into_iter();
    writer.command(&Command::Commit(Box::new(Commit {
        branch: branch.clone(),
        mark: Some(mark),
        original_oid: None,
        author: Some(form.author),
        committer: form.committer,
        signatures: form.signatures,
        encoding: form.encoding,
        message: Data {
            bytes: form.message,
            line_feed: true,
        },
        from: parents.next(),
        merges: parents.collect(),
    })))?;
    write_changes(api, writer, has, contents, id, changeset).await
}

/// Writes the file commands of `changeset`, of id `id`: its file changes and the changes
/// of what it keeps outside Urd's tree, in the order of their paths, a removal before
/// what is written at the same path; each content new to the stream inline, the others by
/// their git ids.
async fn write_changes<A: RepoApi, W: Write>(
    api: &A,
    writer: &mut Writer<W>,
    has: Option<&TargetHas>,
    contents: &mut Contents,
    id: ChangesetId,
    changeset: &Changeset,
) -> Result<(), ExportError> {
    let mut outside = outside_changes(id, changeset)?.into_iter().peekable();
    match &changeset.file_changes {
        FileChanges::Inline(changes) => {
            let page: Vec<(&RepoPath, &FileChange)> = changes.iter().collect();
            write_page(api, writer, has, contents, &mut outside, id, &page).await?;
        }
        FileChanges::Sharded(_) => {
            let mut after: Option<RepoPath> = None;
            loop {
                let page = api.file_changes(id, after.as_ref(), MAX_PAGE).await?;
                let changes: Vec<(&RepoPath, &FileChange)> = page
                    .changes
                    .iter()
                    .map(|(path, change)| (path, change))
                    .collect();
                write_page(api, writer, has, contents, &mut outside, id, &changes).await?;
                after = page.changes.last().map(|(path, _)| path.clone());
                if !page.more {
                    break;
                }
            }
        }
    }
    for change in outside {
        write_outside(writer, has, change)?;
    }
    Ok(())
}

/// Writes the file changes `page`, and before each the changes of `outside` that come
/// before it.
#[allow(
    clippy::too_many_arguments,
    reason = "the writer, what it wrote, and what it writes"
)]
async fn write_page<A: RepoApi, W: Write>(
    api: &A,
    writer: &mut Writer<W>,
    has: Option<&TargetHas>,
    contents: &mut Contents,
    outside: &mut Peekable<impl Iterator<Item = OutsideChange>>,
    id: ChangesetId,
    page: &[(&RepoPath, &FileChange)],
) -> Result<(), ExportError> {
    // The git blob ids of the contents new to the stream, if the batch did not find them.
    let new: Vec<(ChangesetId, ContentId)> = page
        .iter()
        .filter_map(|(_, change)| match change {
            FileChange::Change { content, .. } => Some((id, *content)),
            FileChange::Delete | FileChange::Conflict { .. } => None,
        })
        .collect();
    contents.find(api, &new).await?;
    for &(path, change) in page {
        let bytes = path.as_str().as_bytes();
        while outside
            .peek()
            .is_some_and(|(next, put)| match order(next, bytes) {
                Ordering::Less => true,
                Ordering::Equal => put.is_none(),
                Ordering::Greater => false,
            })
        {
            if let Some(change) = outside.next() {
                write_outside(writer, has, change)?;
            }
        }
        let target = file_path(bytes);
        match change {
            FileChange::Delete => {
                writer.command(&Command::Change(Change::Delete(target)))?;
            }
            FileChange::Conflict { .. } => {
                return Err(ExportError::NoGitTree {
                    changeset: id,
                    why: NoGitTree::Conflict { path: path.clone() },
                });
            }
            FileChange::Change {
                content,
                size,
                kind,
                ..
            } => {
                let kind = entry_kind(*kind);
                if refused_path(bytes, kind) {
                    continue;
                }
                match contents.written(content) {
                    // Without a git id, git can't hold it: not written.
                    Some(Met::NoBlobId) => {}
                    Some(Met::Written(blob)) => modify(writer, kind, DataRef::Id(blob), target)?,
                    None => {
                        let blob = contents.found(content);
                        contents.wrote(*content, blob);
                        if blob.is_none() {
                            continue;
                        }
                        let data = contents.take(api, id, *content).await?;
                        if data.len() as u64 != *size {
                            return Err(ExportError::Damaged {
                                changeset: id,
                                what: format!("the content {content} is not of its size"),
                            });
                        }
                        modify(writer, kind, DataRef::Inline, target)?;
                        writer.data(*size, &mut data.as_slice())?;
                        writer.line_feed()?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// The path of a file of Urd's tree, which the stream always takes: a path of Urd's is
/// never empty, and has no NUL and no empty, `.` or `..` name.
fn file_path(bytes: &[u8]) -> Path {
    Path::new(bytes).unwrap_or_else(|_| unreachable_path())
}

/// A path of Urd's is always one the stream takes: this is never reached.
#[allow(
    clippy::panic,
    reason = "a path of Urd's is always one of the stream's"
)]
fn unreachable_path() -> Path {
    panic!("a path of Urd's that the stream refuses")
}

/// Writes `M` of an entry of `kind`, of `data`, at `path`: a file given inline, or any
/// entry by its id, which the stream always takes.
fn modify<W: Write>(
    writer: &mut Writer<W>,
    kind: EntryKind,
    data: DataRef,
    path: Path,
) -> Result<(), ExportError> {
    match Modify::new(kind, data, path) {
        Ok(modify) => {
            writer.command(&Command::Change(Change::Modify(modify)))?;
            Ok(())
        }
        // Only a gitlink or a directory can't be inline, and those are written by id.
        Err(_) => Ok(()),
    }
}

/// Writes a change of an entry kept outside Urd's tree: an entry the stream carries,
/// written by its id; a removal, or an entry it does not carry, as a removal of whatever
/// was there. A path the stream can't hold was never written: nothing is.
fn write_outside<W: Write>(
    writer: &mut Writer<W>,
    has: Option<&TargetHas>,
    (path, put): OutsideChange,
) -> Result<(), ExportError> {
    let Ok(target) = Path::new(path.clone()) else {
        return Ok(());
    };
    if let Some((mode, id)) = put
        && let Ok(kind) = outside_entry(&path, &mode, id, has)
    {
        return modify(writer, kind, DataRef::Id(id), target);
    }
    writer.command(&Command::Change(Change::Delete(target)))?;
    Ok(())
}
