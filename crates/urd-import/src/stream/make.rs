//! The conversion: each command of the stream, in order, made what it means for the
//! repository; each commit a changeset, gathered in batches for the finish.
//!
//! A commit's file commands are applied to its branch's tree (see [`tree`](super::tree)),
//! held from the commit before; its changes are what then differs from its first parent's.
//! The trees of the last commit of each branch are held, and of the commits used last, up
//! to a limit: a commit whose first parent's tree is no longer held reads it again from the
//! repository, once every changeset made before it is put there.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::mpsc::{Receiver, Sender};
use tokio::time::Instant;
use urd_engine::{
    Annotation, MAX_CALL_BYTES, MAX_ITEMS, MAX_LISTING, RepoApi, SourceId, SourceName, Tagger,
};
use urd_git::oid::{Kind, Oid};
use urd_git::stream::{
    Alias, Change, Commit, CommitIsh, DataRef, HashAlgorithm, Ident, Mark, Modify, Reset, Tag,
};
use urd_git::tree::EntryKind;
use urd_types::Hash;
use urd_types::cbor::Value;
use urd_types::changeset::{Changeset, FileChange, FileChangesBuilder, FileKind};
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::object::Object as _;
use urd_types::path::RepoPath;
use urd_types::shard::NewObject;
use urd_types::tree::Entry as TreeEntry;

use super::marks::{Kept, Marked, Marks};
use super::parse::{Contents, Parsed};
use super::shared::{Gauge, Shared};
use super::tree::{Dir, File, Node, Outside, Tree};
use super::{Problem, Refusal, Stop, StreamError, StreamImport, repository, source_id};
use crate::config::Config;
use crate::convert::{self, AUTHOR, COMMITTER, HEADERS, MESSAGE, OUTSIDE, Role};
use crate::pipeline::lru::Lru;

/// A commit made, waiting to be put with its batch.
#[derive(Debug)]
pub(super) struct Entry {
    pub(super) changeset: ChangesetId,
    /// The encoded changeset.
    pub(super) bytes: Vec<u8>,
    /// Its original id, if the stream gave one.
    pub(super) original: Option<SourceId>,
    /// The line of its `commit`.
    pub(super) line: u64,
}

/// The commits made together, made durable together.
#[derive(Debug)]
pub(super) struct Batch {
    /// Its number, from 0.
    pub(super) index: u64,
    pub(super) entries: Vec<Entry>,
}

/// What the conversion gives the finish.
#[derive(Debug)]
pub(super) enum Batched {
    Batch(Batch),
    End,
}

/// What a reference of the stream comes to, at its end.
#[derive(Clone, Debug)]
pub(super) enum Final {
    /// A commit.
    Commit(ChangesetId),
    /// An annotated tag, at the commit it peels to.
    Tag(ChangesetId, Annotation),
    /// An object of another kind: a blob.
    Object(Kind),
}

/// What the conversion ends with: the stream's references, by whole name, and its marks.
#[derive(Debug)]
pub(super) struct Ended {
    pub(super) refs: Vec<(Vec<u8>, Final)>,
    pub(super) marks: Vec<(Mark, Hash)>,
}

/// The tree of a commit, and what it keeps outside Urd's tree.
#[derive(Clone, Debug)]
struct State {
    tree: Tree,
    kept: Arc<Kept>,
}

impl State {
    fn empty() -> Self {
        Self {
            tree: Tree::default(),
            kept: Arc::default(),
        }
    }
}

/// What a reference of the stream is at, as the stream goes.
#[derive(Clone, Debug)]
enum Target {
    /// A commit; with its state, if it is held, and what it keeps outside, if known.
    Commit {
        changeset: ChangesetId,
        state: Option<State>,
        kept: Option<Arc<Kept>>,
    },
    /// An annotated tag, at the commit it peels to.
    Tag {
        changeset: ChangesetId,
        annotation: Annotation,
    },
    /// An object of another kind: a blob.
    Object(Kind),
    /// Reset without `from`: the next commit on it is a root.
    Empty,
    /// Reset to the null id: removed.
    Deleted,
}

/// What a name of a commit, or of an object, comes to.
enum Resolved {
    /// A commit, and what it keeps outside, if known.
    Commit(ChangesetId, Option<Arc<Kept>>),
    /// A content.
    Content(ContentId, u64),
}

/// A commit being made: its header, read; its file commands, gathered.
struct Building {
    line: u64,
    commit: Box<Commit>,
    branch: Vec<u8>,
    original: Option<SourceId>,
    parents: Vec<ChangesetId>,
    /// The state its changes are said against: its first parent's.
    base: State,
    /// The state its file commands apply to: its branch's, or its `from`'s.
    start: State,
    changes: Vec<(u64, Change, Option<Contents>)>,
}

/// The conversion stage.
pub(super) struct Make<A> {
    api: A,
    source: SourceName,
    shared: Arc<Shared>,
    marks: Marks,
    marks_limit: usize,
    refs: BTreeMap<Vec<u8>, Target>,
    trees: Lru<ChangesetId, State>,
    blobs: Lru<Oid, (ContentId, u64)>,
    /// The original ids of the batches whose map is not written, with their changesets.
    pending: BTreeMap<SourceId, ChangesetId>,
    pending_batches: VecDeque<(u64, Vec<SourceId>)>,
    /// The changesets made and not put yet, with their batches.
    unput: BTreeMap<ChangesetId, u64>,
    unput_batches: VecDeque<(u64, Vec<ChangesetId>)>,
    batch: Batch,
    size: usize,
    /// The batches given to the finish.
    sent: u64,
    building: Option<Building>,
}

/// A future of a tree read from the repository.
type Loading<'a> = Pin<Box<dyn Future<Output = Result<Arc<Dir>, Stop>> + Send + 'a>>;

impl<A: RepoApi + Clone + 'static> Make<A> {
    pub(super) fn new(api: A, import: &StreamImport, size: usize, shared: Arc<Shared>) -> Self {
        Self {
            api,
            source: import.source.clone(),
            shared,
            marks: Marks::new(import.limits.marks, &import.marks),
            marks_limit: import.limits.marks,
            refs: BTreeMap::new(),
            trees: Lru::new(import.limits.trees),
            blobs: Lru::new(import.limits.blobs),
            pending: BTreeMap::new(),
            pending_batches: VecDeque::new(),
            unput: BTreeMap::new(),
            unput_batches: VecDeque::new(),
            batch: Batch {
                index: 0,
                entries: Vec::new(),
            },
            size,
            sent: 0,
            building: None,
        }
    }

    /// Runs the stage over `input`, giving batches to `out`.
    pub(super) async fn run(
        mut self,
        mut input: Receiver<Vec<Parsed>>,
        out: Sender<Batched>,
    ) -> Result<Ended, Stop> {
        loop {
            let chunk = input.recv().await.ok_or(Stop::Aborted)?;
            for item in chunk {
                if self.item(item, &out).await? {
                    self.flush(&out).await?;
                    out.send(Batched::End).await.map_err(|_| Stop::Aborted)?;
                    let refs = self.finals();
                    let (marks, trees) = (self.marks.len() as u64, self.trees.len() as u64);
                    // Both only grow, to their limits.
                    self.shared.report_with(|report| {
                        report.held.marks = marks;
                        report.held.trees = trees;
                    });
                    return Ok(Ended {
                        refs,
                        marks: self.marks.export(),
                    });
                }
            }
        }
    }

    /// Takes one item of the stream; `true` at its end.
    async fn item(&mut self, item: Parsed, out: &Sender<Batched>) -> Result<bool, Stop> {
        match item {
            Parsed::Blob {
                line,
                mark,
                contents,
            } => {
                if let (Some(mark), Contents::Stored { id, size }) = (mark, contents) {
                    self.set_mark(mark, Marked::Content { id, size }, line, "blob")?;
                }
            }
            Parsed::Commit { line, commit } => self.begin(line, commit, out).await?,
            Parsed::Change {
                line,
                change,
                contents,
            } => {
                if let Some(building) = &mut self.building {
                    building.changes.push((line, change, contents));
                }
            }
            Parsed::CommitEnd => {
                if let Some(building) = self.building.take() {
                    let start = Instant::now();
                    let bytes = self.finish_commit(building, out).await?;
                    self.shared
                        .stages(|stages| stages.convert.add(start.elapsed(), 1, bytes));
                }
            }
            Parsed::Tag { line, tag } => self.tag(line, *tag).await?,
            Parsed::Reset { line, reset } => self.reset(line, reset).await?,
            Parsed::Alias { line, alias } => self.alias(line, alias).await?,
            Parsed::End => return Ok(true),
        }
        Ok(false)
    }

    /// Sets `mark`, refusing it at `line` in `command` past the limit.
    fn set_mark(
        &mut self,
        mark: Mark,
        marked: Marked,
        line: u64,
        command: &'static str,
    ) -> Result<(), Stop> {
        self.marks.set(mark, marked).map_err(|_| {
            Stop::from(Refusal {
                line,
                command: Some(command),
                problem: Problem::TooManyMarks {
                    limit: self.marks_limit,
                },
            })
        })
    }

    // Names.

    /// What `name`, in `part` of the command `command` at `line`, comes to.
    async fn resolve(
        &mut self,
        name: &CommitIsh,
        part: &'static str,
        line: u64,
        command: &'static str,
    ) -> Result<Resolved, Stop> {
        let refused = |problem| {
            Stop::from(Refusal {
                line,
                command: Some(command),
                problem,
            })
        };
        let unknown = |name: Vec<u8>| refused(Problem::UnknownCommit { part, name });
        match name {
            CommitIsh::Mark(mark) => {
                let marked = self
                    .marks
                    .get(*mark)
                    .cloned()
                    .ok_or_else(|| refused(Problem::UnknownMark(*mark)))?;
                match marked {
                    Marked::Commit { changeset, kept } => {
                        Ok(Resolved::Commit(changeset, Some(kept)))
                    }
                    Marked::Tag { changeset } => Ok(Resolved::Commit(changeset, None)),
                    Marked::Content { id, size } => Ok(Resolved::Content(id, size)),
                    Marked::Given(hash) => {
                        let changeset = ChangesetId::from_hash(hash);
                        let known = self
                            .api
                            .changesets(&[changeset])
                            .await
                            .map_err(repository("looking a mark up"))?;
                        if known.first().is_some_and(Option::is_some) {
                            return Ok(Resolved::Commit(changeset, None));
                        }
                        match self.content_info(ContentId::from_hash(hash)).await? {
                            Some(size) => Ok(Resolved::Content(ContentId::from_hash(hash), size)),
                            None => Err(refused(Problem::NotHeld {
                                mark: *mark,
                                id: hash,
                                expected: "anything",
                            })),
                        }
                    }
                }
            }
            CommitIsh::Id(id) => {
                let source = SourceId::new(id.as_bytes().to_vec())
                    .map_err(|_| unknown(id.to_string().into_bytes()))?;
                match self.mapped(&source).await? {
                    Some(changeset) => Ok(Resolved::Commit(changeset, None)),
                    None => Err(unknown(id.to_string().into_bytes())),
                }
            }
            CommitIsh::Revision(revision) => {
                let text = revision.as_bytes();
                let name = text.strip_suffix(b"^0").unwrap_or(text);
                let found = self.refs.get(name).cloned().or_else(|| {
                    let branch = [b"refs/heads/".as_slice(), name].concat();
                    self.refs.get(&branch).cloned()
                });
                match found {
                    Some(Target::Commit {
                        changeset, kept, ..
                    }) => Ok(Resolved::Commit(changeset, kept)),
                    Some(Target::Tag { changeset, .. }) => Ok(Resolved::Commit(changeset, None)),
                    _ => Err(unknown(text.to_vec())),
                }
            }
        }
    }

    /// What `name` names, as a commit.
    async fn commit_of(
        &mut self,
        name: &CommitIsh,
        part: &'static str,
        line: u64,
        command: &'static str,
    ) -> Result<(ChangesetId, Option<Arc<Kept>>), Stop> {
        match self.resolve(name, part, line, command).await? {
            Resolved::Commit(changeset, kept) => Ok((changeset, kept)),
            Resolved::Content(..) => {
                let problem = match name {
                    CommitIsh::Mark(mark) => Problem::MarkKind {
                        mark: *mark,
                        expected: "a commit",
                    },
                    _ => Problem::UnknownCommit {
                        part,
                        name: Vec::new(),
                    },
                };
                Err(Stop::from(Refusal {
                    line,
                    command: Some(command),
                    problem,
                }))
            }
        }
    }

    /// The changeset the original id `id` is mapped to: in the batches not mapped yet, or
    /// in the map.
    async fn mapped(&mut self, id: &SourceId) -> Result<Option<ChangesetId>, Stop> {
        self.release();
        if let Some(&changeset) = self.pending.get(id) {
            return Ok(Some(changeset));
        }
        let found = self
            .api
            .mapped_ids(&self.source, std::slice::from_ref(id))
            .await
            .map_err(repository("looking a commit up in the map"))?;
        Ok(found.into_iter().next().flatten())
    }

    /// Lets go of the original ids of the batches whose map is written.
    fn release(&mut self) {
        let mapped = self.shared.mapped();
        while let Some((batch, _)) = self.pending_batches.front()
            && *batch < mapped
        {
            if let Some((_, ids)) = self.pending_batches.pop_front() {
                for id in ids {
                    self.pending.remove(&id);
                }
            }
        }
    }

    /// Notes the changeset `id` of the current batch as not put yet, and as the one its
    /// original id `original` names until the batch is mapped.
    fn note_pending(&mut self, id: ChangesetId, original: Option<&SourceId>) {
        let index = self.batch.index;
        if let Some(original) = original {
            self.pending.insert(original.clone(), id);
            match self.pending_batches.back_mut() {
                Some((at, ids)) if *at == index => ids.push(original.clone()),
                _ => self
                    .pending_batches
                    .push_back((index, vec![original.clone()])),
            }
        }
        self.unput.insert(id, index);
        match self.unput_batches.back_mut() {
            Some((at, ids)) if *at == index => ids.push(id),
            _ => self.unput_batches.push_back((index, vec![id])),
        }
    }

    /// Lets go of the changesets of the batches put.
    fn release_put(&mut self) {
        let put = self.shared.put();
        while let Some((batch, _)) = self.unput_batches.front()
            && *batch < put
        {
            if let Some((_, ids)) = self.unput_batches.pop_front() {
                for id in ids {
                    self.unput.remove(&id);
                }
            }
        }
    }

    /// The size of the content `id`, if the repository holds it.
    async fn content_info(&self, id: ContentId) -> Result<Option<u64>, Stop> {
        let infos = self
            .api
            .content_infos(&[id])
            .await
            .map_err(repository("reading the info of a content"))?;
        Ok(infos.into_iter().next().flatten().map(|info| info.size))
    }

    // Trees.

    /// The state of the changeset `changeset`: held, or read from the repository, what it
    /// keeps outside being `kept` if known.
    async fn state_of(
        &mut self,
        changeset: ChangesetId,
        kept: Option<Arc<Kept>>,
        out: &Sender<Batched>,
    ) -> Result<State, Stop> {
        if let Some(state) = self.trees.get(&changeset) {
            return Ok(state);
        }
        let start = Instant::now();
        // A changeset made and not put yet is put first, with its batch.
        self.release_put();
        if let Some(&batch) = self.unput.get(&changeset) {
            if batch == self.batch.index {
                self.flush(out).await?;
            }
            self.shared.wait_put(batch + 1).await;
        }
        let root = self
            .api
            .root_tree(changeset)
            .await
            .map_err(repository("reading the tree of a changeset"))?;
        let mut tree = Tree::of(load_dir(&self.api, root).await?);
        let kept = match kept {
            Some(kept) => kept,
            None => Arc::new(kept_at(&self.api, changeset).await?),
        };
        for (path, entry) in kept.iter() {
            tree.set(path, Node::Outside(Arc::new(entry.clone())));
        }
        let state = State { tree, kept };
        self.trees.insert(changeset, state.clone());
        self.shared
            .stages(|stages| stages.reload.add(start.elapsed(), 1, 0));
        Ok(state)
    }

    /// The state of what a branch is at, for a commit on it without `from`: none for a
    /// branch new to the stream, reset, or removed.
    async fn branch_state(
        &mut self,
        branch: &[u8],
        line: u64,
        out: &Sender<Batched>,
    ) -> Result<Option<(ChangesetId, State)>, Stop> {
        match self.refs.get(branch).cloned() {
            Some(Target::Commit {
                changeset,
                state: Some(state),
                ..
            }) => Ok(Some((changeset, state))),
            Some(Target::Commit {
                changeset, kept, ..
            }) => Ok(Some((
                changeset,
                self.state_of(changeset, kept, out).await?,
            ))),
            Some(Target::Tag { changeset, .. }) => Ok(Some((
                changeset,
                self.state_of(changeset, None, out).await?,
            ))),
            Some(Target::Object(_)) => Err(Stop::from(Refusal {
                line,
                command: Some("commit"),
                problem: Problem::UnknownCommit {
                    part: "from",
                    name: branch.to_vec(),
                },
            })),
            Some(Target::Empty | Target::Deleted) | None => Ok(None),
        }
    }

    // Commits.

    /// Reads the header of a commit: its parents, and the trees it starts from.
    async fn begin(
        &mut self,
        line: u64,
        commit: Box<Commit>,
        out: &Sender<Batched>,
    ) -> Result<(), Stop> {
        let refused = |problem| {
            Stop::from(Refusal {
                line,
                command: Some("commit"),
                problem,
            })
        };
        let original = commit
            .original_oid
            .as_ref()
            .map(|text| source_id(text.as_bytes()))
            .transpose()
            .map_err(refused)?;
        let branch = commit.branch.as_bytes().to_vec();
        let first = match &commit.from {
            Some(CommitIsh::Id(id)) if id.is_null() => None,
            Some(from) => {
                let (changeset, kept) = self.commit_of(from, "from", line, "commit").await?;
                Some((changeset, self.state_of(changeset, kept, out).await?))
            }
            None => self.branch_state(&branch, line, out).await?,
        };
        let mut parents: Vec<ChangesetId> = first.iter().map(|(id, _)| *id).collect();
        let mut first_merge: Option<(ChangesetId, Option<Arc<Kept>>)> = None;
        for merge in &commit.merges {
            let (changeset, kept) = self.commit_of(merge, "merge", line, "commit").await?;
            if first_merge.is_none() {
                first_merge = Some((changeset, kept));
            }
            if !parents.contains(&changeset) {
                parents.push(changeset);
            }
        }
        // Without a `from` or a branch to start from, git's first parent is the first
        // merge, and the file commands apply to an empty tree.
        let base = match (&first, first_merge) {
            (Some((_, state)), _) => state.clone(),
            (None, Some((merge, kept))) => self.state_of(merge, kept, out).await?,
            (None, None) => State::empty(),
        };
        let start = first.map_or_else(State::empty, |(_, state)| state);
        self.building = Some(Building {
            line,
            commit,
            branch,
            original,
            parents,
            base,
            start,
            changes: Vec::new(),
        });
        Ok(())
    }

    /// Makes the changeset of the commit `building`, and gives it to its batch; gives its
    /// size in bytes.
    async fn finish_commit(
        &mut self,
        building: Building,
        out: &Sender<Batched>,
    ) -> Result<u64, Stop> {
        let Building {
            line,
            commit,
            branch,
            original,
            parents,
            base,
            start,
            changes,
        } = building;
        self.shared.report_with(|report| report.commits.read += 1);
        // What the finish is done with goes, so that neither table outgrows the batches in
        // flight.
        self.release();
        self.release_put();
        self.blobs_of(&changes).await?;
        let mut tree = start.tree;
        let mut turned = BTreeSet::new();
        for (at, change, contents) in changes {
            self.apply(&mut tree, &mut turned, at, change, contents)
                .await?;
        }

        // What differs from the first parent.
        let mut files: Vec<(RepoPath, Option<File>)> = Vec::new();
        let mut outside: Vec<(RepoPath, Option<Outside>)> = Vec::new();
        Tree::diff(
            &base.tree,
            &tree,
            &mut |change| files.push(change),
            &mut |change| outside.push(change),
        );
        let mut kept = base.kept;
        if !outside.is_empty() {
            let changed = Arc::make_mut(&mut kept);
            for (path, entry) in &outside {
                match entry {
                    Some(entry) => changed.insert(path.clone(), entry.clone()),
                    None => changed.remove(path),
                };
            }
        }

        let (changeset, nodes) = changeset_of(&commit, line, &parents, files, &outside)?;
        put_nodes(&self.api, nodes).await?;
        let bytes = changeset.to_bytes();
        let id = ChangesetId::of(&bytes);
        let size = bytes.len() as u64;

        // An original id given twice in one stream names one commit, so one changeset.
        if let Some(original) = &original {
            self.release();
            if let Some(&there) = self.pending.get(original)
                && there != id
            {
                return Err(Stop::from(Refusal {
                    line,
                    command: Some("commit"),
                    problem: Problem::MapConflict {
                        id: original.clone(),
                        mapped: there,
                        made: id,
                    },
                }));
            }
        }
        let state = State { tree, kept };
        if let Some(mark) = commit.mark {
            let marked = Marked::Commit {
                changeset: id,
                kept: Arc::clone(&state.kept),
            };
            self.set_mark(mark, marked, line, "commit")?;
        }
        self.trees.insert(id, state.clone());
        self.refs.insert(
            branch,
            Target::Commit {
                changeset: id,
                kept: Some(Arc::clone(&state.kept)),
                state: Some(state),
            },
        );
        self.note_pending(id, original.as_ref());
        self.shared.hold(Gauge::BatchBytes, size);
        self.batch.entries.push(Entry {
            changeset: id,
            bytes,
            original,
            line,
        });
        if self.batch.entries.len() >= self.size {
            self.flush(out).await?;
        }
        Ok(size)
    }

    /// Looks up the contents named by their git blob ids in `changes` that are not held,
    /// many at a time.
    async fn blobs_of(&mut self, changes: &[(u64, Change, Option<Contents>)]) -> Result<(), Stop> {
        let mut wanted: Vec<Oid> = Vec::new();
        for (_, change, _) in changes {
            if let Change::Modify(modify) = change
                && let DataRef::Id(id) = modify.data()
                && matches!(
                    modify.mode(),
                    EntryKind::File | EntryKind::Executable | EntryKind::Symlink
                )
                && self.blobs.get(&id).is_none()
                && !wanted.contains(&id)
            {
                wanted.push(id);
            }
        }
        for chunk in wanted.chunks(MAX_ITEMS) {
            let found = self
                .api
                .contents_of_git_blobs(chunk)
                .await
                .map_err(repository("looking contents up by their git blob ids"))?;
            let known: Vec<(Oid, ContentId)> = chunk
                .iter()
                .zip(found)
                .filter_map(|(&blob, content)| Some((blob, content?)))
                .collect();
            let ids: Vec<ContentId> = known.iter().map(|(_, id)| *id).collect();
            let infos = self
                .api
                .content_infos(&ids)
                .await
                .map_err(repository("reading the info of contents"))?;
            for ((blob, id), info) in known.into_iter().zip(infos) {
                if let Some(info) = info {
                    self.blobs.insert(blob, (id, info.size));
                }
            }
        }
        Ok(())
    }

    /// Applies the file command `change`, of the line `line`, to `tree`, `turned` holding
    /// the paths a command of the commit made directories of where a file or an entry kept
    /// outside was.
    ///
    /// `git fast-export` writes the files below a path before the removal of what the path
    /// was (it sorts `d/e` before `d`), so a file that becomes a directory comes as `M d/e`
    /// then `D d`. Git's own import then removes the directory `d/e` made: its tree is not
    /// the commit's. Here a `D` of a path turned into a directory by the commit, the first
    /// after, removes nothing: what it removes, the file, is gone.
    async fn apply(
        &mut self,
        tree: &mut Tree,
        turned: &mut BTreeSet<RepoPath>,
        line: u64,
        change: Change,
        contents: Option<Contents>,
    ) -> Result<(), Stop> {
        let name = match &change {
            Change::Modify(_) => "M",
            Change::Delete(_) => "D",
            Change::Copy { .. } => "C",
            Change::Rename { .. } => "R",
            Change::DeleteAll => "deleteall",
            Change::Note { .. } => "N",
        };
        let refused = |problem| {
            Stop::from(Refusal {
                line,
                command: Some(name),
                problem,
            })
        };
        let path_of = |path: &urd_git::stream::Path| {
            repo_path(path).map_err(|why| {
                refused(Problem::Path {
                    path: path.as_bytes().to_vec(),
                    why,
                })
            })
        };
        match change {
            Change::Modify(modify) => {
                let path = path_of(modify.path())?;
                let Some(node) = self.node_of(&modify, contents, line).await? else {
                    tree.remove(&path);
                    return Ok(());
                };
                turning(tree, &path, turned);
                tree.set(&path, node);
            }
            Change::Delete(path) => {
                let path = path_of(&path)?;
                if !turned.remove(&path) {
                    tree.remove(&path);
                }
            }
            Change::Copy {
                source,
                destination,
            } => {
                let (from, to) = (path_of(&source)?, path_of(&destination)?);
                let node = tree
                    .get(&from)
                    .cloned()
                    .ok_or_else(|| refused(Problem::NoSource(source.as_bytes().to_vec())))?;
                turning(tree, &to, turned);
                tree.set(&to, node);
            }
            Change::Rename {
                source,
                destination,
            } => {
                let (from, to) = (path_of(&source)?, path_of(&destination)?);
                let node = tree
                    .remove(&from)
                    .ok_or_else(|| refused(Problem::NoSource(source.as_bytes().to_vec())))?;
                turning(tree, &to, turned);
                tree.set(&to, node);
            }
            Change::DeleteAll => tree.clear(),
            Change::Note { .. } => return Err(refused(Problem::Notes)),
        }
        Ok(())
    }

    /// What the `M` `modify`, of the line `line`, puts: a file, its contents given inline
    /// as `contents` if they are; or a gitlink, kept outside; `None` for the empty
    /// directory, which removes its path, as in git.
    async fn node_of(
        &mut self,
        modify: &Modify,
        contents: Option<Contents>,
        line: u64,
    ) -> Result<Option<Node>, Stop> {
        let refused = |what| {
            Stop::from(Refusal {
                line,
                command: Some("M"),
                problem: Problem::Mode { what },
            })
        };
        let kind = match (modify.mode(), modify.data()) {
            (EntryKind::Gitlink, DataRef::Id(id)) => {
                return Ok(Some(Node::Outside(Arc::new(Outside {
                    mode: Arc::from("160000"),
                    id,
                }))));
            }
            (EntryKind::Gitlink, _) => {
                return Err(refused(
                    "a gitlink to a commit of the stream, whose id in git is not known",
                ));
            }
            (EntryKind::Directory, DataRef::Id(id)) if Some(id) == empty_tree() => {
                return Ok(None);
            }
            (EntryKind::Directory, _) => return Err(refused("a directory by its id in git")),
            (EntryKind::Executable, _) => FileKind::Executable,
            (EntryKind::Symlink, _) => FileKind::Symlink,
            (EntryKind::File, _) => FileKind::Regular,
        };
        let (content, size) = self.contents_of(modify.data(), contents, line).await?;
        Ok(Some(Node::File(Arc::new(File {
            content,
            size,
            kind,
        }))))
    }

    /// The content and size of a file's `data`, given inline as `contents` if it is.
    async fn contents_of(
        &mut self,
        data: DataRef,
        contents: Option<Contents>,
        line: u64,
    ) -> Result<(ContentId, u64), Stop> {
        let refused = |problem| {
            Stop::from(Refusal {
                line,
                command: Some("M"),
                problem,
            })
        };
        match data {
            DataRef::Inline => match contents {
                Some(Contents::Stored { id, size }) => Ok((id, size)),
                _ => Err(stopped("a content given inline was not stored".to_owned())),
            },
            DataRef::Id(blob) => self
                .blobs
                .get(&blob)
                .ok_or_else(|| refused(Problem::UnknownBlob(blob))),
            DataRef::Mark(mark) => match self.marks.get(mark).cloned() {
                None => Err(refused(Problem::UnknownMark(mark))),
                Some(Marked::Content { id, size }) => Ok((id, size)),
                Some(Marked::Commit { .. } | Marked::Tag { .. }) => {
                    Err(refused(Problem::MarkKind {
                        mark,
                        expected: "a content",
                    }))
                }
                Some(Marked::Given(hash)) => {
                    let id = ContentId::from_hash(hash);
                    match self.content_info(id).await? {
                        Some(size) => {
                            // Checked once.
                            let _ = self.marks.set(mark, Marked::Content { id, size });
                            Ok((id, size))
                        }
                        None => Err(refused(Problem::NotHeld {
                            mark,
                            id: hash,
                            expected: "a content",
                        })),
                    }
                }
            },
        }
    }

    // References.

    /// Makes the tag `tag`, of the line `line`.
    async fn tag(&mut self, line: u64, tag: Tag) -> Result<(), Stop> {
        let name = [b"refs/tags/".as_slice(), tag.name.as_bytes()].concat();
        let annotation = Annotation {
            tagger: tag
                .tagger
                .as_ref()
                .map(|tagger| {
                    let line_text = ident_line(tagger);
                    convert::person(&line_text, Role::Tagger, Config::default())
                        .map(|(person, time)| Tagger { person, time })
                        .map_err(|_| {
                            Stop::from(Refusal {
                                line,
                                command: Some("tag"),
                                problem: Problem::Time { line: line_text },
                            })
                        })
                })
                .transpose()?,
            message: String::from_utf8_lossy(&tag.message.bytes).into_owned(),
            extra: BTreeMap::new(),
        };
        let target = match self.resolve(&tag.from, "from", line, "tag").await? {
            Resolved::Commit(changeset, _) => {
                if let Some(mark) = tag.mark {
                    self.set_mark(mark, Marked::Tag { changeset }, line, "tag")?;
                }
                Target::Tag {
                    changeset,
                    annotation,
                }
            }
            Resolved::Content(id, size) => {
                if let Some(mark) = tag.mark {
                    self.set_mark(mark, Marked::Content { id, size }, line, "tag")?;
                }
                Target::Object(Kind::Blob)
            }
        };
        self.refs.insert(name, target);
        Ok(())
    }

    /// Moves the branch of `reset`, of the line `line`.
    async fn reset(&mut self, line: u64, reset: Reset) -> Result<(), Stop> {
        let branch = reset.branch.as_bytes().to_vec();
        let target = match &reset.from {
            None => Target::Empty,
            Some(CommitIsh::Id(id)) if id.is_null() => Target::Deleted,
            Some(from) => match self.resolve(from, "from", line, "reset").await? {
                // Its tree is looked for only if a commit goes on from it: a ref or a tag
                // pins none.
                Resolved::Commit(changeset, kept) => Target::Commit {
                    changeset,
                    state: None,
                    kept,
                },
                Resolved::Content(..) => Target::Object(Kind::Blob),
            },
        };
        self.refs.insert(branch, target);
        Ok(())
    }

    /// Gives the mark of `alias`, of the line `line`, what its target names.
    async fn alias(&mut self, line: u64, alias: Alias) -> Result<(), Stop> {
        let marked = match self.resolve(&alias.to, "to", line, "alias").await? {
            Resolved::Commit(changeset, kept) => Marked::Commit {
                changeset,
                kept: match kept {
                    Some(kept) => kept,
                    None => match self.trees.get(&changeset) {
                        Some(state) => state.kept,
                        None => Arc::new(kept_at(&self.api, changeset).await?),
                    },
                },
            },
            Resolved::Content(id, size) => Marked::Content { id, size },
        };
        self.set_mark(alias.mark, marked, line, "alias")
    }

    /// Gives the batch made so far to the finish, if it holds anything.
    async fn flush(&mut self, out: &Sender<Batched>) -> Result<(), Stop> {
        if self.batch.entries.is_empty() {
            return Ok(());
        }
        let next = Batch {
            index: self.batch.index + 1,
            entries: Vec::with_capacity(self.size.min(64)),
        };
        let full = std::mem::replace(&mut self.batch, next);
        out.send(Batched::Batch(full))
            .await
            .map_err(|_| Stop::Aborted)?;
        self.sent += 1;
        Ok(())
    }

    /// The references of the stream at its end, but those reset to nothing.
    fn finals(&self) -> Vec<(Vec<u8>, Final)> {
        self.refs
            .iter()
            .filter_map(|(name, target)| {
                let end = match target {
                    Target::Commit { changeset, .. } => Final::Commit(*changeset),
                    Target::Tag {
                        changeset,
                        annotation,
                    } => Final::Tag(*changeset, annotation.clone()),
                    Target::Object(kind) => Final::Object(*kind),
                    Target::Empty | Target::Deleted => return None,
                };
                Some((name.clone(), end))
            })
            .collect()
    }
}

/// The id of git's empty tree.
fn empty_tree() -> Option<Oid> {
    urd_git::oid::oid(Kind::Tree, b"").ok()
}

/// The path of Urd's that the stream's `path` is, or why it is none.
fn repo_path(path: &urd_git::stream::Path) -> Result<RepoPath, String> {
    std::str::from_utf8(path.as_bytes())
        .map_err(|_| "it is not UTF-8".to_owned())
        .and_then(|text| RepoPath::new(text).map_err(|error| error.to_string()))
}

/// Notes in `turned` each path above `path` that is a file or an entry kept outside in
/// `tree`, which putting something at `path` turns into a directory.
fn turning(tree: &Tree, path: &RepoPath, turned: &mut BTreeSet<RepoPath>) {
    let mut above = path.parent();
    while let Some(dir) = above {
        if matches!(tree.get(&dir), Some(Node::File(_) | Node::Outside(_))) {
            turned.insert(dir.clone());
        }
        above = dir.parent();
    }
}

/// A failure of the import itself, not of the stream or the repository.
fn stopped(why: String) -> Stop {
    Stop::Failed(StreamError::Stopped(why))
}

/// The line git makes of a person of the stream: the name (none is empty), ` <`, the email,
/// `> `, the date as written.
fn ident_line(ident: &Ident) -> Vec<u8> {
    let mut line = ident.name().unwrap_or_default().to_vec();
    line.extend_from_slice(b" <");
    line.extend_from_slice(ident.email());
    line.extend_from_slice(b"> ");
    line.extend_from_slice(ident.date());
    line
}

/// A changeset of the people, times, headers and message of `commit`, of the line `line`, as
/// the import of git makes one of the commit git's import of the stream makes.
fn people(commit: &Commit, line: u64) -> Result<Changeset, Stop> {
    let refused = |problem| {
        Stop::from(Refusal {
            line,
            command: Some("commit"),
            problem,
        })
    };
    let committer_line = ident_line(&commit.committer);
    let author_line = commit
        .author
        .as_ref()
        .map_or_else(|| committer_line.clone(), ident_line);
    let read = |text: &[u8], role| {
        convert::person(text, role, Config::default()).map_err(|_| {
            refused(Problem::Time {
                line: text.to_vec(),
            })
        })
    };
    let (author, author_time) = read(&author_line, Role::Author)?;
    let mut changeset = Changeset::new(author, author_time);
    if committer_line != author_line {
        let (committer, commit_time) = read(&committer_line, Role::Committer)?;
        changeset.committer = Some(committer);
        changeset.commit_time = Some(commit_time);
    }
    let message = &commit.message.bytes;
    changeset.message = String::from_utf8_lossy(message).into_owned();

    // The headers git writes after the committer, in its order: `encoding`, then one
    // signature of each algorithm.
    let mut headers = Vec::new();
    if let Some(encoding) = &commit.encoding {
        headers.extend_from_slice(b"encoding ");
        headers.extend_from_slice(encoding.as_bytes());
        headers.push(b'\n');
    }
    for (algorithm, name) in [
        (HashAlgorithm::Sha1, b"gpgsig ".as_slice()),
        (HashAlgorithm::Sha256, b"gpgsig-sha256 ".as_slice()),
    ] {
        let mut of = commit
            .signatures
            .iter()
            .filter(|signature| signature.algorithm == algorithm);
        let Some(signature) = of.next() else {
            continue;
        };
        if of.next().is_some() {
            return Err(refused(Problem::Signatures(algorithm)));
        }
        headers.extend_from_slice(name);
        for &byte in &signature.data.bytes {
            headers.push(byte);
            if byte == b'\n' {
                headers.push(b' ');
            }
        }
        headers.push(b'\n');
    }
    let extra = &mut changeset.extra;
    if !headers.is_empty() {
        extra.insert(HEADERS.to_owned(), convert::encode_bytes(&headers));
    }
    if convert::written(&changeset.author, changeset.author_time).as_deref()
        != Some(author_line.as_slice())
    {
        changeset
            .extra
            .insert(AUTHOR.to_owned(), convert::encode_bytes(&author_line));
    }
    if let (Some(committer), Some(time)) = (&changeset.committer, changeset.commit_time)
        && convert::written(committer, time).as_deref() != Some(committer_line.as_slice())
    {
        changeset
            .extra
            .insert(COMMITTER.to_owned(), convert::encode_bytes(&committer_line));
    }
    if std::str::from_utf8(message).is_err() {
        changeset
            .extra
            .insert(MESSAGE.to_owned(), convert::encode_bytes(message));
    }
    Ok(changeset)
}

/// The changeset of `commit`, of the line `line`, whose parents are `parents`, its first
/// parent's tree changed by `files` and what it keeps outside by `outside`; and the nodes of
/// its sharded list of file changes, if it has one, to put.
fn changeset_of(
    commit: &Commit,
    line: u64,
    parents: &[ChangesetId],
    files: Vec<(RepoPath, Option<File>)>,
    outside: &[(RepoPath, Option<Outside>)],
) -> Result<(Changeset, Vec<NewObject>), Stop> {
    let mut changeset = people(commit, line)?;
    changeset.parents = parents.to_vec();
    let mut nodes: Vec<NewObject> = Vec::new();
    let mut builder = FileChangesBuilder::new(parents, |node| nodes.push(node));
    for (path, file) in files {
        let change = match file {
            Some(file) => FileChange::Change {
                content: file.content,
                size: file.size,
                kind: file.kind,
                copy_from: None,
            },
            None => FileChange::Delete,
        };
        builder
            .push(path, change)
            .map_err(|error| stopped(format!("the changes of a commit: {error}")))?;
    }
    let built = builder
        .finish()
        .map_err(|error| stopped(format!("the changes of a commit: {error}")))?;
    changeset.file_changes = built.file_changes;
    if !outside.is_empty() {
        let items = outside
            .iter()
            .map(|(path, entry)| {
                convert::outside_value(
                    path.as_str().as_bytes(),
                    entry.as_ref().map(|entry| crate::changes::Outside {
                        mode: entry.mode.to_string(),
                        id: entry.id,
                    }),
                )
            })
            .collect();
        changeset
            .extra
            .insert(OUTSIDE.to_owned(), convert::encode(&Value::Array(items)));
    }
    Ok((changeset, nodes))
}

/// Puts the nodes of a sharded list of file changes, in calls within the bounds of one.
async fn put_nodes<A: RepoApi>(api: &A, nodes: Vec<NewObject>) -> Result<(), Stop> {
    let mut call: Vec<Vec<u8>> = Vec::new();
    let mut call_bytes = 0;
    let mut nodes = nodes.into_iter().peekable();
    while let Some(node) = nodes.next() {
        call_bytes += node.bytes.len() as u64;
        call.push(node.bytes);
        let full = nodes.peek().is_none_or(|next| {
            call.len() == MAX_ITEMS || call_bytes + next.bytes.len() as u64 > MAX_CALL_BYTES
        });
        if full {
            api.put_change_lists(std::mem::take(&mut call))
                .await
                .map_err(repository("putting lists of file changes"))?;
            call_bytes = 0;
        }
    }
    Ok(())
}

/// The directory `tree` of the repository, read whole.
fn load_dir<A: RepoApi>(api: &A, tree: TreeId) -> Loading<'_> {
    Box::pin(async move {
        let mut dir = Dir::default();
        let mut after = None;
        loop {
            let listing = api
                .list_tree(tree, after.as_ref(), MAX_LISTING)
                .await
                .map_err(repository("reading a tree"))?;
            for (name, entry) in &listing.entries {
                let node = match entry {
                    TreeEntry::File {
                        content,
                        size,
                        kind,
                    } => Node::File(Arc::new(File {
                        content: *content,
                        size: *size,
                        kind: *kind,
                    })),
                    TreeEntry::Dir { tree, .. } => Node::Dir(load_dir(api, *tree).await?),
                    // A ref's tree holds none.
                    TreeEntry::Conflict { .. } => continue,
                };
                dir.insert(Arc::from(name.as_str()), node);
            }
            after = listing.entries.last().map(|(name, _)| name.clone());
            if !listing.more {
                return Ok(Arc::new(dir));
            }
        }
    })
}

/// What the changeset `at` keeps outside Urd's tree, read from its first parents down.
async fn kept_at<A: RepoApi>(api: &A, at: ChangesetId) -> Result<Kept, Stop> {
    let kept = crate::export::keys::kept_at(api, at)
        .await
        .map_err(|error| stopped(format!("what {at} keeps outside Urd's tree: {error}")))?;
    let mut entries = Kept::new();
    for (path, mode, id) in kept.outside() {
        let path = std::str::from_utf8(path)
            .ok()
            .and_then(|path| RepoPath::new(path).ok())
            .ok_or_else(|| {
                stopped(format!(
                    "{at} keeps outside Urd's tree `{}`, which is not a path of Urd's: a \
                     stream can't go on from it",
                    path.escape_ascii()
                ))
            })?;
        entries.insert(
            path,
            Outside {
                mode: Arc::from(mode),
                id,
            },
        );
    }
    Ok(entries)
}
