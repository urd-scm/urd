//! The engine against a model: a naive repository of maps, which knows nothing of stores.
//! Random sequences of calls, with batches broken in each way, on several workspaces, and
//! every read; the engine must give the same answers, and the same refusals, naming the
//! same changeset, path and rule. And the questions on history and on what changed, each
//! answered by its definition: ancestors by a search, ranges as sets, differences as the
//! files of two maps; asked a page at a time, and read whole in pages of every size.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use common::files::{File, Files, apply, children, differ};
use common::history::History;
use common::rules::check_rules;
use common::{MemEngine, Repo, build_changes, changeset, content, path, put_all, refused, run};
use proptest::prelude::*;
use proptest::test_runner::{TestRng, TestRunner};
use urd_engine::{
    ChangesPage, ChangesetRefusal, Created, Error, FilesPage, Found, HistoryPage, HistoryRange,
    Listing, MAX_LISTING, MAX_MATCHES, MAX_PAGE, Refusal, RepoApi, Workspace, WorkspaceName,
};
use urd_types::Hash;
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind};
use urd_types::id::{ChangesetId, ContentId, FileChangeListId, IdPrefix};
use urd_types::object::Object;
use urd_types::path::{Name, RepoPath};
use urd_types::shard::Change as FileDiff;
use urd_types::tree::{Entry, File as TreeFile};

/// The paths the changes are made at: nested, so that every rule of the tree can break.
const PATHS: &[&str] = &["a", "b", "d/c", "d/e", "d/e/f", "g/h"];
/// The directories listed, some of them never directories.
const DIRS: &[&str] = &["d", "d/e", "g", "a", "big", "x"];
/// The names a listing starts after.
const AFTER: &[&str] = &["a", "c", "d", "e", "f00100", "z"];
/// The paths a page of changes starts after: some changed, some between them, some below the
/// large changeset's.
const AFTER_PATHS: &[&str] = &[
    "a",
    "b",
    "c",
    "d/e",
    "d/e/f",
    "big/f00999",
    "big/f01999",
    "z",
];
/// The workspaces.
const WORKSPACES: &[&str] = &["default", "w1", "w2"];
/// The contents numbered below `CONTENTS`: the first `FIRST` and the large changeset's are put
/// before the calls, the others by the calls; number `CONTENTS` never is.
const CONTENTS: u64 = 6;
/// The contents put before the calls.
const FIRST: u64 = 3;
/// The changes of the large changeset, whose list is sharded.
const BIG: u64 = 2000;

#[derive(Clone, Debug)]
enum Pick {
    /// A known changeset, by its place among them.
    Known(usize),
    /// An earlier changeset of the batch, by its place.
    Earlier(usize),
    /// A changeset no one made.
    Stranger,
}

#[derive(Clone, Debug)]
enum Change {
    Write {
        content: u64,
        wrong_size: bool,
    },
    Delete,
    /// A copy of the file at a path in a parent, by their places.
    Copy {
        content: u64,
        from: usize,
        parent: usize,
    },
}

#[derive(Clone, Debug)]
enum Spec {
    Inline {
        parents: Vec<Pick>,
        changes: Vec<(usize, Change)>,
        snapshot: bool,
        millis: i64,
    },
    /// The large changeset, on these parents.
    Big { parents: Vec<Pick> },
    /// Bytes that are no changeset.
    Garbage(u8),
}

#[derive(Clone, Debug)]
enum Expected {
    Current,
    Zero,
    Other(u64),
}

#[derive(Clone, Debug)]
enum Op {
    Put(Vec<u64>),
    Has(Vec<u64>),
    Read(u64),
    /// Puts the nodes of the large changeset's list, but the one at this place.
    PutNodes(Option<usize>),
    Create {
        workspace: usize,
        batch: Vec<Spec>,
        expected: Expected,
    },
    /// Makes a batch known without moving any head.
    PutChangesets(Vec<Spec>),
    /// Sends again the last batch that moved the head of a workspace, at its version or at
    /// the one before.
    Resend {
        workspace: usize,
        stale: bool,
    },
    Workspace(usize),
    Changesets(Vec<Pick>),
    Entry {
        at: Pick,
        path: usize,
    },
    List {
        at: Pick,
        dir: Option<usize>,
        after: Option<usize>,
        limit: usize,
    },
    /// The changesets whose ids start with the first `digits` digits of a changeset's.
    Find {
        at: Pick,
        digits: usize,
    },
    History {
        include: Vec<Pick>,
        exclude: Vec<Pick>,
        limit: Limit,
    },
    /// A range of history read whole, in pages chained through their rests.
    PagedHistory {
        include: Vec<Pick>,
        exclude: Vec<Pick>,
        size: Size,
    },
    Ancestor {
        a: Pick,
        b: Pick,
    },
    Bases {
        a: Pick,
        b: Pick,
    },
    FirstParent {
        at: Pick,
        n: u64,
    },
    FileChanges {
        at: Pick,
        after: Option<usize>,
        limit: Limit,
    },
    /// The file changes of a changeset read whole, in pages chained through their last
    /// paths.
    PagedChanges {
        at: Pick,
        size: Size,
    },
    ChangedFiles {
        from: Option<Pick>,
        to: Option<Pick>,
        after: Option<usize>,
        limit: Limit,
    },
    /// The files that differ between two changesets read whole, in pages chained through
    /// their last paths.
    PagedFiles {
        from: Option<Pick>,
        to: Option<Pick>,
        size: Size,
    },
}

/// The limit of a page asked for.
#[derive(Clone, Copy, Debug)]
enum Limit {
    /// 0: refused.
    Zero,
    Small(usize),
    /// More than a page may hold: cut to one.
    Huge,
}

impl Limit {
    fn value(self) -> usize {
        match self {
            Self::Zero => 0,
            Self::Small(n) => n,
            Self::Huge => usize::MAX,
        }
    }
}

/// The size of the pages an answer is read whole in.
#[derive(Clone, Copy, Debug)]
enum Size {
    Small(usize),
    /// The largest size that divides the length of the answer and is at most its share of
    /// 2 or more: the pages, two or more, end with one exactly full.
    Exact(usize),
}

impl Size {
    /// The size for an answer of `len` items.
    fn of(self, len: usize) -> usize {
        match self {
            Self::Small(n) => n,
            Self::Exact(parts) => (1..=len.div_ceil(parts).max(1))
                .rev()
                .find(|d| len.is_multiple_of(*d))
                .unwrap_or(1),
        }
    }
}

fn pick() -> impl Strategy<Value = Pick> {
    prop_oneof![
        8 => (0..64_usize).prop_map(Pick::Known),
        4 => (0..8_usize).prop_map(Pick::Earlier),
        1 => Just(Pick::Stranger),
    ]
}

fn change() -> impl Strategy<Value = Change> {
    prop_oneof![
        6 => (0..CONTENTS + 1, prop::bool::weighted(0.1))
            .prop_map(|(content, wrong_size)| Change::Write { content, wrong_size }),
        2 => Just(Change::Delete),
        2 => (0..CONTENTS, 0..PATHS.len(), 0..2_usize)
            .prop_map(|(content, from, parent)| Change::Copy { content, from, parent }),
    ]
}

fn spec() -> impl Strategy<Value = Spec> {
    prop_oneof![
        12 => (
            prop::collection::vec(pick(), 0..3),
            prop::collection::vec((0..PATHS.len(), change()), 0..4),
            prop::bool::weighted(0.05),
            0..1000_i64,
        )
            .prop_map(|(parents, changes, snapshot, millis)| Spec::Inline {
                parents,
                changes,
                snapshot,
                millis
            }),
        1 => prop::collection::vec(pick(), 0..2).prop_map(|parents| Spec::Big { parents }),
        1 => any::<u8>().prop_map(Spec::Garbage),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => prop::collection::vec(0..CONTENTS + 1, 0..4).prop_map(Op::Put),
        1 => prop::collection::vec(0..CONTENTS + 1, 0..4).prop_map(Op::Has),
        1 => (0..CONTENTS + 1).prop_map(Op::Read),
        1 => prop::option::weighted(0.5, 0..8_usize).prop_map(Op::PutNodes),
        8 => (
            0..WORKSPACES.len(),
            prop_oneof![
                1 => Just(Vec::new()),
                15 => prop::collection::vec(spec(), 1..4),
            ],
            prop_oneof![
                8 => Just(Expected::Current),
                1 => Just(Expected::Zero),
                1 => (0..3_u64).prop_map(Expected::Other)
            ],
        )
            .prop_map(|(workspace, batch, expected)| Op::Create {
                workspace,
                batch,
                expected
            }),
        4 => prop_oneof![
            1 => Just(Vec::new()),
            15 => prop::collection::vec(spec(), 1..4),
        ]
        .prop_map(Op::PutChangesets),
        2 => (0..WORKSPACES.len(), any::<bool>())
            .prop_map(|(workspace, stale)| Op::Resend { workspace, stale }),
        1 => (0..WORKSPACES.len()).prop_map(Op::Workspace),
        1 => prop::collection::vec(pick(), 0..4).prop_map(Op::Changesets),
        2 => (pick(), 0..PATHS.len()).prop_map(|(at, path)| Op::Entry { at, path }),
        2 => (
            pick(),
            prop::option::of(0..DIRS.len()),
            prop::option::of(0..AFTER.len()),
            0..5_usize
        )
            .prop_map(|(at, dir, after, limit)| Op::List {
                at,
                dir,
                after,
                limit
            }),
    ]
}

fn limit() -> impl Strategy<Value = Limit> {
    prop_oneof![
        1 => Just(Limit::Zero),
        8 => (1..6_usize).prop_map(Limit::Small),
        1 => Just(Limit::Huge),
    ]
}

fn size() -> impl Strategy<Value = Size> {
    prop_oneof![
        2 => (1..5_usize).prop_map(Size::Small),
        3 => (2..5_usize).prop_map(Size::Exact),
    ]
}

/// The calls that make a history, and the questions on it.
fn question() -> impl Strategy<Value = Op> {
    let picks = || prop::collection::vec(pick(), 0..3);
    let side = || prop::option::weighted(0.9, pick());
    let after = || prop::option::of(0..AFTER_PATHS.len());
    // Mostly one digit, so that several changesets share it.
    let digits = || prop_oneof![3 => Just(1_usize), 1 => 2..4_usize, 1 => 4..65_usize];
    prop_oneof![
        4 => prop::collection::vec(0..CONTENTS + 1, 1..6).prop_map(Op::Put),
        1 => prop::option::weighted(0.5, 0..8_usize).prop_map(Op::PutNodes),
        12 => (
            0..WORKSPACES.len(),
            prop::collection::vec(spec(), 1..4),
        )
            .prop_map(|(workspace, batch)| Op::Create {
                workspace,
                batch,
                expected: Expected::Current,
            }),
        4 => (pick(), digits()).prop_map(|(at, digits)| Op::Find { at, digits }),
        3 => (picks(), picks(), limit())
            .prop_map(|(include, exclude, limit)| Op::History { include, exclude, limit }),
        4 => (picks(), picks(), size())
            .prop_map(|(include, exclude, size)| Op::PagedHistory { include, exclude, size }),
        2 => (pick(), pick()).prop_map(|(a, b)| Op::Ancestor { a, b }),
        2 => (pick(), pick()).prop_map(|(a, b)| Op::Bases { a, b }),
        2 => (pick(), 0..6_u64).prop_map(|(at, n)| Op::FirstParent { at, n }),
        2 => (pick(), after(), limit())
            .prop_map(|(at, after, limit)| Op::FileChanges { at, after, limit }),
        3 => (pick(), size()).prop_map(|(at, size)| Op::PagedChanges { at, size }),
        2 => (side(), side(), after(), limit())
            .prop_map(|(from, to, after, limit)| Op::ChangedFiles { from, to, after, limit }),
        3 => (side(), side(), size())
            .prop_map(|(from, to, size)| Op::PagedFiles { from, to, size }),
    ]
}

/// The large changeset's changes, its list and the list's nodes, the top one last.
struct Big {
    changes: BTreeMap<RepoPath, FileChange>,
    file_changes: FileChanges,
    nodes: Vec<(FileChangeListId, Vec<u8>)>,
}

impl Big {
    fn new() -> Self {
        let changes: BTreeMap<_, _> = (0..BIG)
            .map(|i| {
                (
                    path(&format!("big/f{i:05}")),
                    common::write(&big_content(i)),
                )
            })
            .collect();
        let (file_changes, nodes) = build_changes(&[], &changes);
        assert!(matches!(file_changes, FileChanges::Sharded(_)));
        let nodes = nodes
            .into_iter()
            .map(|node| (FileChangeListId::from_hash(node.hash), node.bytes))
            .collect();
        Self {
            changes,
            file_changes,
            nodes,
        }
    }
}

fn big_content(i: u64) -> Vec<u8> {
    format!("big {i}\n").into_bytes()
}

fn stranger() -> ChangesetId {
    ChangesetId::from_hash(Hash::from_bytes([0xee; 32]))
}

/// The naive repository.
#[derive(Default)]
struct Model {
    /// The length of each content put.
    contents: BTreeMap<ContentId, u64>,
    nodes: BTreeSet<FileChangeListId>,
    /// The files of each known changeset, and the changeset.
    known: BTreeMap<ChangesetId, (Files, Changeset)>,
    /// The known changesets, in the order they became known.
    order: Vec<ChangesetId>,
    /// Their parents.
    history: History,
    /// The changes each known changeset lists, in the order of paths.
    listed: BTreeMap<ChangesetId, Vec<(RepoPath, FileChange)>>,
    workspaces: BTreeMap<String, (Option<ChangesetId>, u64)>,
    /// The last batch that moved the head of each workspace.
    sent: BTreeMap<String, Vec<Vec<u8>>>,
}

/// What a creation must give, as the model sees it.
#[derive(Debug)]
enum Outcome {
    /// The head moves to the changeset: the version is the engine's to choose.
    Moves(ChangesetId),
    Gives(Result<Created, Error>),
}

impl Model {
    /// The changeset `pick` names, if any: an earlier one of the batch `batch` if there is
    /// one, else a known one, if there is one.
    fn parent(&self, pick: &Pick, batch: &[ChangesetId]) -> Option<ChangesetId> {
        match *pick {
            Pick::Earlier(i) if !batch.is_empty() => Some(batch[i % batch.len()]),
            Pick::Known(i) | Pick::Earlier(i) if !self.order.is_empty() => {
                Some(self.order[i % self.order.len()])
            }
            Pick::Known(_) | Pick::Earlier(_) => None,
            Pick::Stranger => Some(stranger()),
        }
    }

    /// The changeset `pick` names, or one no one made.
    fn pick(&self, pick: &Pick) -> ChangesetId {
        self.parent(pick, &[]).unwrap_or_else(stranger)
    }

    fn workspace(&self, name: &str) -> Option<Workspace> {
        self.workspaces
            .get(name)
            .map(|&(head, version)| Workspace { head, version })
    }

    /// The bytes of the changeset of `spec`, whose earlier changesets in the batch are
    /// `batch`.
    fn make(&self, spec: &Spec, batch: &[ChangesetId], big: &Big) -> Vec<u8> {
        match spec {
            Spec::Garbage(n) => vec![0xff, *n],
            Spec::Big { parents } => {
                let mut changeset = changeset(&self.parents(parents, batch), BTreeMap::new(), 0);
                changeset.file_changes = big.file_changes.clone();
                changeset.to_bytes()
            }
            Spec::Inline {
                parents,
                changes,
                snapshot,
                millis,
            } => {
                let parents = self.parents(parents, batch);
                let mut made = BTreeMap::new();
                for (at, change) in changes {
                    let change = match *change {
                        Change::Delete => FileChange::Delete,
                        Change::Write {
                            content: n,
                            wrong_size,
                        } => FileChange::Change {
                            content: ContentId::of(&content(n)),
                            size: content(n).len() as u64 + u64::from(wrong_size),
                            kind: FileKind::Regular,
                            copy_from: None,
                        },
                        Change::Copy {
                            content: n,
                            from,
                            parent,
                        } => FileChange::Change {
                            content: ContentId::of(&content(n)),
                            size: content(n).len() as u64,
                            kind: FileKind::Regular,
                            // With no parent, a plain write.
                            copy_from: parents
                                .get(parent % parents.len().max(1))
                                .map(|&parent| (path(PATHS[from]), parent)),
                        },
                    };
                    made.insert(path(PATHS[*at]), change);
                }
                let mut changeset = changeset(&parents, made, *millis);
                changeset.snapshot = *snapshot;
                changeset.to_bytes()
            }
        }
    }

    fn parents(&self, picks: &[Pick], batch: &[ChangesetId]) -> Vec<ChangesetId> {
        let mut parents = Vec::new();
        for pick in picks {
            if let Some(parent) = self.parent(pick, batch)
                && !parents.contains(&parent)
            {
                parents.push(parent);
            }
        }
        parents
    }

    /// Creates the changesets `batch` on `workspace`, expecting `expected`.
    fn create(&mut self, workspace: &str, batch: &[Vec<u8>], expected: u64, big: &Big) -> Outcome {
        if batch.is_empty() {
            return Outcome::Gives(Err(Error::Refused(Refusal::EmptyBatch)));
        }
        let mut last = None;
        for (index, bytes) in batch.iter().enumerate() {
            match self.add(index, bytes, big) {
                Ok(id) => last = Some(id),
                Err(refusal) => return Outcome::Gives(Err(Error::Refused(refusal))),
            }
        }
        let last = last.unwrap();
        let now = self.workspace(workspace);
        match now {
            Some(Workspace {
                head: Some(head),
                version,
            }) if head == last => Outcome::Gives(Ok(Created { head, version })),
            Some(Workspace { version, .. }) if version == expected && expected != 0 => {
                Outcome::Moves(last)
            }
            None if expected == 0 => Outcome::Moves(last),
            now => Outcome::Gives(Err(Error::Moved { now })),
        }
    }

    /// Makes the changesets `batch` known, moving nothing: what a creation does before it
    /// moves its head.
    fn put(&mut self, batch: &[Vec<u8>], big: &Big) -> Result<Vec<ChangesetId>, Refusal> {
        if batch.is_empty() {
            return Err(Refusal::EmptyBatch);
        }
        batch
            .iter()
            .enumerate()
            .map(|(index, bytes)| self.add(index, bytes, big))
            .collect()
    }

    /// Checks changeset `index` of a batch and makes it known.
    fn add(&mut self, index: usize, bytes: &[u8], big: &Big) -> Result<ChangesetId, Refusal> {
        let id = encoded_id(bytes);
        let refuse = |why| refused(index, id, why);
        let changeset =
            Changeset::from_bytes(bytes).map_err(|e| refuse(ChangesetRefusal::Undecodable(e)))?;
        if self.known.contains_key(&id) {
            return Ok(id);
        }
        for parent in &changeset.parents {
            if !self.known.contains_key(parent) {
                return Err(refuse(ChangesetRefusal::UnknownParent(*parent)));
            }
        }
        if changeset.snapshot {
            return Err(refuse(ChangesetRefusal::Snapshot));
        }
        let changes = match &changeset.file_changes {
            FileChanges::Inline(changes) => changes.clone(),
            FileChanges::Sharded(_) => {
                // The top node is read first, then the others in order.
                let (top, _) = big.nodes.last().unwrap();
                let order = std::iter::once(top).chain(big.nodes.iter().map(|(id, _)| id));
                if let Some(missing) = order.into_iter().find(|id| !self.nodes.contains(id)) {
                    return Err(refuse(ChangesetRefusal::MissingNode(*missing)));
                }
                big.changes.clone()
            }
        };
        for (path, change) in &changes {
            let FileChange::Change {
                content,
                size,
                copy_from,
                ..
            } = change
            else {
                continue;
            };
            let Some(&actual) = self.contents.get(content) else {
                return Err(refuse(ChangesetRefusal::MissingContent {
                    path: path.clone(),
                    content: *content,
                }));
            };
            if actual != *size {
                return Err(refuse(ChangesetRefusal::WrongSize {
                    path: path.clone(),
                    content: *content,
                    stated: *size,
                    actual,
                }));
            }
            if let Some((from, parent)) = copy_from
                && !self.known[parent].0.contains_key(from)
            {
                return Err(refuse(ChangesetRefusal::CopySource {
                    path: path.clone(),
                    from: from.clone(),
                    parent: *parent,
                }));
            }
        }
        let base = changeset
            .parents
            .first()
            .map_or_else(Files::default, |p| self.known[p].0.clone());
        let files = apply(&base, &changes).map_err(|r| refuse(ChangesetRefusal::Tree(r)))?;
        assert!(self.history.add(id, &changeset.parents));
        self.listed.insert(id, changes.into_iter().collect());
        self.known.insert(id, (files, changeset));
        self.order.push(id);
        Ok(id)
    }

    /// The first of `ids` the model does not know.
    fn first_unknown<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a ChangesetId>,
    ) -> Option<ChangesetId> {
        ids.into_iter()
            .copied()
            .find(|id| !self.known.contains_key(id))
    }

    /// What a search for `prefix` finds, by filtering every known changeset: the keys of
    /// the map are in the order of ids.
    fn find(&self, prefix: &IdPrefix) -> Found {
        let matches: Vec<_> = self
            .known
            .keys()
            .copied()
            .filter(|id| prefix.matches(&id.hash()))
            .collect();
        match matches.as_slice() {
            [] => Found::None,
            [id] => Found::One(*id),
            _ => Found::Several {
                first: matches[..matches.len().min(MAX_MATCHES)].to_vec(),
                more: matches.len() > MAX_MATCHES,
            },
        }
    }

    /// The whole range `include` minus `exclude`, or why a page of it of `limit` is
    /// refused: the limit first, then the first unknown changeset, of `exclude` first.
    fn range(
        &self,
        include: &[ChangesetId],
        exclude: &[ChangesetId],
        limit: usize,
    ) -> Result<Vec<ChangesetId>, Error> {
        if limit == 0 {
            return Err(Error::Refused(Refusal::ZeroLimit));
        }
        if let Some(id) = self.first_unknown(exclude.iter().chain(include)) {
            return Err(Error::Unknown(id));
        }
        Ok(self.history.range(include, exclude))
    }

    /// The changes `at` lists after `after`, or why a page of them of `limit` is refused.
    fn changes(
        &self,
        at: ChangesetId,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<(RepoPath, FileChange)>, Error> {
        if limit == 0 {
            return Err(Error::Refused(Refusal::ZeroLimit));
        }
        let listed = self.listed.get(&at).ok_or(Error::Unknown(at))?;
        Ok(listed
            .iter()
            .filter(|(path, _)| after.is_none_or(|after| path > after))
            .cloned()
            .collect())
    }

    /// The files that differ from `from` to `to` after `after`, or why a page of them of
    /// `limit` is refused.
    fn files(
        &self,
        from: Option<ChangesetId>,
        to: Option<ChangesetId>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<(RepoPath, FileDiff<TreeFile>)>, Error> {
        if limit == 0 {
            return Err(Error::Refused(Refusal::ZeroLimit));
        }
        if let Some(id) = self.first_unknown(from.iter().chain(&to)) {
            return Err(Error::Unknown(id));
        }
        let files =
            |id: Option<ChangesetId>| id.map_or_else(Files::new, |id| self.known[&id].0.clone());
        Ok(differ(&files(from), &files(to))
            .into_iter()
            .filter(|(path, _)| after.is_none_or(|after| path > after))
            .collect())
    }

    fn entry(&self, at: ChangesetId, at_path: &RepoPath) -> Result<Option<Entry>, ChangesetId> {
        let (files, _) = self.known.get(&at).ok_or(at)?;
        Ok(files.get(at_path).map(|file| file.entry()))
    }
}

fn encoded_id(bytes: &[u8]) -> ChangesetId {
    ChangesetId::from_hash(urd_types::object::ObjectType::Changeset.hash(bytes))
}

/// Whether `found` is what the model says of an entry, a file or a directory (`None`): a
/// directory's tree is the engine's.
fn same_entry(found: &Entry, model: Option<&File>) -> bool {
    match model {
        None => matches!(found, Entry::Dir { .. }),
        Some(file) => *found == file.entry(),
    }
}

/// Creates `bytes` on the workspace `name` expecting `expected`, through the engine and in
/// the model, and compares their answers.
async fn create(
    engine: &MemEngine,
    model: &mut Model,
    seen: &Seen,
    name: &str,
    bytes: Vec<Vec<u8>>,
    expected: u64,
    big: &Big,
) {
    let current = model.workspace(name).map_or(0, |w| w.version);
    let ws = WorkspaceName::new(name).unwrap();
    let found = engine.create_changesets(&ws, bytes.clone(), expected).await;
    let outcome = model.create(name, &bytes, expected, big);
    *seen.lock().unwrap().entry(kind(&outcome)).or_default() += 1;
    match outcome {
        Outcome::Moves(last) => {
            let created = found.unwrap();
            assert_eq!(created.head, last);
            assert!(created.version > current);
            model
                .workspaces
                .insert(name.into(), (Some(last), created.version));
            model.sent.insert(name.into(), bytes);
        }
        Outcome::Gives(Ok(created)) => assert_eq!(found.unwrap(), created),
        Outcome::Gives(Err(Error::Refused(refusal))) => match found {
            Err(Error::Refused(found)) => assert_eq!(found, refusal),
            other => panic!("{other:?}, not {refusal:?}"),
        },
        Outcome::Gives(Err(Error::Moved { now })) => match found {
            Err(Error::Moved { now: found }) => assert_eq!(found, now),
            other => panic!("{other:?}, not a lost race at {now:?}"),
        },
        Outcome::Gives(Err(other)) => unreachable!("{other:?}"),
    }
}

/// Puts the contents numbered `numbers` through the engine and in the model.
async fn put_contents(engine: &MemEngine, model: &mut Model, numbers: &[u64]) {
    let contents: Vec<_> = numbers.iter().map(|&n| content(n)).collect();
    let ids = engine.put_contents(contents.clone()).await.unwrap();
    for bytes in &contents {
        model
            .contents
            .insert(ContentId::of(bytes), bytes.len() as u64);
    }
    let expected: Vec<_> = contents.iter().map(|c| ContentId::of(c)).collect();
    assert_eq!(ids, expected);
}

/// Puts the changesets of `batch` through the engine and in the model, compares their
/// answers, and checks that no head moved.
async fn put(engine: &MemEngine, model: &mut Model, seen: &Seen, batch: &[Spec], big: &Big) {
    let mut ids = Vec::new();
    let mut bytes = Vec::new();
    for spec in batch {
        let made = model.make(spec, &ids, big);
        ids.push(encoded_id(&made));
        bytes.push(made);
    }
    let heads = model.workspaces.clone();
    let found = engine.put_changesets(bytes.clone()).await;
    let expected = model.put(&bytes, big);
    note(seen, put_kind(&expected));
    match (found, expected) {
        (Ok(found), Ok(expected)) => assert_eq!(found, expected),
        (Err(Error::Refused(found)), Err(expected)) => assert_eq!(found, expected),
        (found, expected) => panic!("{found:?}, not {expected:?}"),
    }
    for (name, head) in heads {
        let ws = WorkspaceName::new(&name).unwrap();
        let now = engine.workspace(&ws).await.unwrap();
        assert_eq!(now.map(|w| (w.head, w.version)), Some(head));
    }
}

/// Reads the entry at `at_path` in `at`, and compares it with the model's.
async fn check_entry(engine: &MemEngine, model: &Model, at: ChangesetId, at_path: &RepoPath) {
    let found = engine.entry(at, at_path).await;
    match model.entry(at, at_path) {
        Err(unknown) => {
            assert!(matches!(found, Err(Error::Unknown(id)) if id == unknown));
        }
        Ok(Some(entry)) => assert_eq!(found.unwrap(), Some(entry)),
        Ok(None) => {
            let (files, _) = &model.known[&at];
            let is_dir = files.keys().any(|f| at_path.is_ancestor_of(f));
            let found = found.unwrap();
            if is_dir {
                assert!(matches!(found, Some(Entry::Dir { .. })), "{found:?}");
            } else {
                assert_eq!(found, None);
            }
        }
    }
}

/// Lists `dir` in `at`, and compares the listing with the model's.
async fn check_list(
    engine: &MemEngine,
    model: &Model,
    at: ChangesetId,
    dir: Option<&RepoPath>,
    after: Option<&Name>,
    limit: usize,
) {
    let found = engine.list_dir(at, dir, after, limit).await;
    let Some((files, _)) = model.known.get(&at) else {
        assert!(matches!(found, Err(Error::Unknown(id)) if id == at));
        return;
    };
    let found: Listing = found.unwrap();
    let is_dir = dir.is_none_or(|d| files.keys().any(|f| d.is_ancestor_of(f)));
    let children = if is_dir {
        children(files, dir)
    } else {
        BTreeMap::new()
    };
    let left: Vec<_> = children
        .iter()
        .filter(|(name, _)| after.is_none_or(|a| name.as_str() > a.as_str()))
        .collect();
    let limit = limit.min(MAX_LISTING);
    assert_eq!(found.entries.len(), left.len().min(limit));
    assert_eq!(found.more, left.len() > limit);
    for ((name, entry), (model_name, model_entry)) in found.entries.iter().zip(&left) {
        assert_eq!(name.as_str(), model_name.as_str());
        assert!(same_entry(entry, model_entry.as_ref()), "{name}");
    }
}

/// The model of a repository just made, where the first contents and the large
/// changeset's are put, through `engine` too.
async fn start(engine: &MemEngine) -> Model {
    let mut model = Model::default();
    model.workspaces.insert("default".into(), (None, 1));
    let mut contents: Vec<_> = (0..BIG).map(big_content).collect();
    contents.extend((0..FIRST).map(content));
    put_all(engine, &contents).await;
    for bytes in &contents {
        model
            .contents
            .insert(ContentId::of(bytes), bytes.len() as u64);
    }
    model
}

/// Puts the nodes of the large changeset's list, but the one at `skip`.
async fn put_nodes(engine: &MemEngine, model: &mut Model, big: &Big, skip: Option<usize>) {
    let nodes: Vec<_> = big
        .nodes
        .iter()
        .enumerate()
        .filter(|(i, _)| skip.is_none_or(|s| s % big.nodes.len() != *i))
        .map(|(_, node)| node.clone())
        .collect();
    let ids = engine
        .put_change_lists(nodes.iter().map(|(_, b)| b.clone()).collect())
        .await
        .unwrap();
    assert_eq!(ids, nodes.iter().map(|(id, _)| *id).collect::<Vec<_>>());
    model.nodes.extend(ids);
}

/// Compares an error of the engine with the model's: the same refusal, or the same unknown
/// changeset.
fn same_error<T: std::fmt::Debug>(found: &Result<T, Error>, expected: &Error) {
    match (found, expected) {
        (Err(Error::Refused(found)), Error::Refused(expected)) => assert_eq!(found, expected),
        (Err(Error::Unknown(found)), Error::Unknown(expected)) => assert_eq!(found, expected),
        (found, expected) => panic!("{found:?}, not {expected:?}"),
    }
}

/// The first page of `all` asked with `limit`, cut to a page, and whether more follow.
fn first_page<T: Clone>(all: &[T], limit: usize) -> (Vec<T>, bool) {
    let cut = limit.min(MAX_PAGE);
    (all[..all.len().min(cut)].to_vec(), all.len() > cut)
}

/// The ids of a page of history.
fn page_ids(page: &HistoryPage) -> Vec<ChangesetId> {
    page.changesets.iter().map(|(id, _)| *id).collect()
}

/// Asks a page of history, and compares it with the model's, its rest read whole.
async fn check_history(
    engine: &MemEngine,
    model: &Model,
    include: &[ChangesetId],
    exclude: &[ChangesetId],
    limit: usize,
    seen: &Seen,
) {
    let found = engine.history(include, exclude, limit).await;
    let all = match model.range(include, exclude, limit) {
        Err(error) => {
            same_error(&found, &error);
            note(seen, error_kind("history", &error));
            return;
        }
        Ok(all) => all,
    };
    let page = found.unwrap();
    let (first, more) = first_page(&all, limit);
    assert_eq!(page_ids(&page), first, "{include:?} - {exclude:?}");
    for (id, changeset) in &page.changesets {
        assert_eq!(*changeset, model.known[id].1);
    }
    assert_eq!(page.rest.is_some(), more, "{include:?} - {exclude:?}");
    if let Some(rest) = page.rest {
        note(seen, "history: a rest");
        let rest = read_history(engine, &rest, MAX_PAGE).await;
        assert_eq!(rest, all[first.len()..]);
    }
}

/// The range `range` read whole in pages of `size`, chained through their rests: each page
/// with a rest is full.
async fn read_history(engine: &MemEngine, range: &HistoryRange, size: usize) -> Vec<ChangesetId> {
    let mut all = Vec::new();
    let mut range = range.clone();
    loop {
        let page = engine
            .history(&range.include, &range.exclude, size)
            .await
            .unwrap();
        all.extend(page_ids(&page));
        let Some(rest) = page.rest else {
            return all;
        };
        assert_eq!(
            page.changesets.len(),
            size.min(MAX_PAGE),
            "a page with a rest is full"
        );
        range = rest;
    }
}

/// Reads the range `include` minus `exclude` whole, in pages of a size of `size`, chained
/// through their rests: each page is the next part of the model's range, full unless it is
/// the last, and only the last has no rest.
async fn check_paged_history(
    engine: &MemEngine,
    model: &Model,
    include: &[ChangesetId],
    exclude: &[ChangesetId],
    size: Size,
    seen: &Seen,
) {
    let all = match model.range(include, exclude, 1) {
        Ok(all) => all,
        Err(error) => {
            same_error(&engine.history(include, exclude, 1).await, &error);
            return;
        }
    };
    let size = size.of(all.len());
    note_last_page(seen, "history: the last page exactly full", all.len(), size);
    let mut range = HistoryRange {
        include: include.to_vec(),
        exclude: exclude.to_vec(),
    };
    let mut given = 0;
    loop {
        let page = engine
            .history(&range.include, &range.exclude, size)
            .await
            .unwrap();
        let (expected, more) = first_page(&all[given..], size);
        assert_eq!(page_ids(&page), expected, "after {given} of {all:?}");
        assert_eq!(page.rest.is_some(), more, "after {given} of {all:?}");
        if more {
            note(seen, "history: a rest");
        }
        given += expected.len();
        match page.rest {
            Some(rest) => range = rest,
            None => break,
        }
    }
    assert_eq!(given, all.len());
}

/// Notes `kind` if the last page of an answer of `len` items in pages of `size` is exactly
/// full, and there are two pages or more.
fn note_last_page(seen: &Seen, kind: &'static str, len: usize, size: usize) {
    let size = size.min(MAX_PAGE);
    if len > size && len.is_multiple_of(size) {
        note(seen, kind);
    }
}

/// Asks a page of the changes `at` lists, and compares it with the model's.
async fn check_changes(
    engine: &MemEngine,
    model: &Model,
    at: ChangesetId,
    after: Option<&RepoPath>,
    limit: usize,
    seen: &Seen,
) {
    let found = engine.file_changes(at, after, limit).await;
    match model.changes(at, after, limit) {
        Err(error) => {
            same_error(&found, &error);
            note(seen, error_kind("changes", &error));
        }
        Ok(all) => {
            let (changes, more) = first_page(&all, limit);
            assert_eq!(
                found.unwrap(),
                ChangesPage { changes, more },
                "{at} after {after:?}"
            );
            if more {
                note(seen, "changes: more");
            }
        }
    }
}

/// Reads the changes `at` lists whole, in pages chained through their last paths: each page
/// is the next part of the model's list, full unless it is the last, and only the last says
/// that nothing follows.
async fn check_paged_changes(
    engine: &MemEngine,
    model: &Model,
    at: ChangesetId,
    size: Size,
    seen: &Seen,
) {
    let all = match model.changes(at, None, 1) {
        Ok(all) => all,
        Err(error) => {
            same_error(&engine.file_changes(at, None, 1).await, &error);
            return;
        }
    };
    let size = size.of(all.len());
    note_last_page(seen, "changes: the last page exactly full", all.len(), size);
    let mut after: Option<RepoPath> = None;
    let mut given = 0;
    loop {
        let page = engine.file_changes(at, after.as_ref(), size).await.unwrap();
        let (changes, more) = first_page(&all[given..], size);
        given += changes.len();
        assert_eq!(page, ChangesPage { changes, more }, "{at} after {after:?}");
        if !page.more {
            break;
        }
        note(seen, "changes: more");
        after = page.changes.last().map(|(path, _)| path.clone());
    }
    assert_eq!(given, all.len());
}

/// Asks a page of the files that differ from `from` to `to`, and compares it with the
/// model's.
async fn check_files(
    engine: &MemEngine,
    model: &Model,
    from: Option<ChangesetId>,
    to: Option<ChangesetId>,
    after: Option<&RepoPath>,
    limit: usize,
    seen: &Seen,
) {
    let found = engine.changed_files(from, to, after, limit).await;
    match model.files(from, to, after, limit) {
        Err(error) => {
            same_error(&found, &error);
            note(seen, error_kind("files", &error));
        }
        Ok(all) => {
            let (files, more) = first_page(&all, limit);
            let page = found.unwrap();
            assert_eq!(
                page,
                FilesPage {
                    files,
                    conflicted: Vec::new(),
                    more,
                },
                "{from:?} to {to:?} after {after:?}"
            );
            if more {
                note(seen, "files: more");
            }
            if from == to && from.is_some() {
                note(seen, "files: one changeset twice");
            }
            if from.is_none() != to.is_none() && !page.files.is_empty() {
                note(seen, "files: from or to no tree");
            }
        }
    }
}

/// Reads the files that differ from `from` to `to` whole, in pages chained through their
/// last paths, as [`check_paged_changes`] reads changes.
async fn check_paged_files(
    engine: &MemEngine,
    model: &Model,
    from: Option<ChangesetId>,
    to: Option<ChangesetId>,
    size: Size,
    seen: &Seen,
) {
    let all = match model.files(from, to, None, 1) {
        Ok(all) => all,
        Err(error) => {
            same_error(&engine.changed_files(from, to, None, 1).await, &error);
            return;
        }
    };
    let size = size.of(all.len());
    note_last_page(seen, "files: the last page exactly full", all.len(), size);
    if from.is_none() != to.is_none() && !all.is_empty() {
        note(seen, "files: from or to no tree");
    }
    let mut after: Option<RepoPath> = None;
    let mut given = 0;
    loop {
        let page = engine
            .changed_files(from, to, after.as_ref(), size)
            .await
            .unwrap();
        let (files, more) = first_page(&all[given..], size);
        given += files.len();
        assert_eq!(
            page,
            FilesPage {
                files,
                conflicted: Vec::new(),
                more,
            },
            "{from:?} to {to:?} after {after:?}"
        );
        if !page.more {
            break;
        }
        note(seen, "files: more");
        after = page.files.last().map(|(path, _)| path.clone());
    }
    assert_eq!(given, all.len());
}

/// Counts an outcome of a question.
fn note(seen: &Seen, kind: &'static str) {
    *seen.lock().unwrap().entry(kind).or_default() += 1;
}

/// The kind of an error of a question on `what`.
fn error_kind(what: &'static str, error: &Error) -> &'static str {
    match (what, error) {
        ("history", Error::Unknown(_)) => "history: an unknown changeset",
        ("history", _) => "history: a limit of 0",
        ("changes", Error::Unknown(_)) => "changes: an unknown changeset",
        ("changes", _) => "changes: a limit of 0",
        (_, Error::Unknown(_)) => "files: an unknown changeset",
        _ => "files: a limit of 0",
    }
}

/// How many times each kind of outcome was seen.
type Seen = Mutex<BTreeMap<&'static str, usize>>;

async fn check(ops: Vec<Op>, seen: &Seen) {
    let repo = Repo::new().await;
    let engine: &MemEngine = &repo.engine;
    let big = Big::new();
    let mut model = start(engine).await;
    for op in ops {
        match op {
            Op::Put(numbers) => put_contents(engine, &mut model, &numbers).await,
            Op::Has(numbers) => {
                let ids: Vec<_> = numbers
                    .iter()
                    .map(|&n| ContentId::of(&content(n)))
                    .collect();
                let expected: Vec<_> = ids
                    .iter()
                    .map(|id| model.contents.contains_key(id))
                    .collect();
                assert_eq!(engine.has_contents(&ids).await.unwrap(), expected);
            }
            Op::Read(n) => {
                let id = ContentId::of(&content(n));
                let expected = model.contents.contains_key(&id).then(|| content(n));
                assert_eq!(engine.read_content(id).await.unwrap(), expected);
            }
            Op::PutNodes(skip) => put_nodes(engine, &mut model, &big, skip).await,
            Op::Create {
                workspace,
                batch,
                expected,
            } => {
                let name = WORKSPACES[workspace];
                let mut ids = Vec::new();
                let mut bytes = Vec::new();
                for spec in &batch {
                    let made = model.make(spec, &ids, &big);
                    ids.push(encoded_id(&made));
                    bytes.push(made);
                }
                let current = model.workspace(name).map_or(0, |w| w.version);
                let expected = match expected {
                    Expected::Current => current,
                    Expected::Zero => 0,
                    Expected::Other(k) if current > k + 1 => current - 1 - k,
                    Expected::Other(k) => current + 1 + k,
                };
                create(engine, &mut model, seen, name, bytes, expected, &big).await;
            }
            Op::PutChangesets(batch) => put(engine, &mut model, seen, &batch, &big).await,
            Op::Resend { workspace, stale } => {
                let name = WORKSPACES[workspace];
                let Some(bytes) = model.sent.get(name).cloned() else {
                    continue;
                };
                let current = model.workspace(name).map_or(0, |w| w.version);
                let expected = if stale { current - 1 } else { current };
                create(engine, &mut model, seen, name, bytes, expected, &big).await;
            }
            Op::Workspace(workspace) => {
                let name = WORKSPACES[workspace];
                let ws = WorkspaceName::new(name).unwrap();
                assert_eq!(engine.workspace(&ws).await.unwrap(), model.workspace(name));
            }
            Op::Changesets(picks) => {
                let ids: Vec<_> = picks.iter().map(|p| model.pick(p)).collect();
                let expected: Vec<_> = ids
                    .iter()
                    .map(|id| model.known.get(id).map(|(_, c)| c.clone()))
                    .collect();
                assert_eq!(engine.changesets(&ids).await.unwrap(), expected);
            }
            Op::Entry { at, path: at_path } => {
                check_entry(engine, &model, model.pick(&at), &path(PATHS[at_path])).await;
            }
            Op::List {
                at,
                dir,
                after,
                limit,
            } => {
                let dir = dir.map(|d| path(DIRS[d]));
                let after = after.map(|a| Name::new(AFTER[a]).unwrap());
                let at = model.pick(&at);
                check_list(engine, &model, at, dir.as_ref(), after.as_ref(), limit).await;
            }
            question => ask(engine, &model, question, seen).await,
        }
    }
    let state = check_rules(&repo.objects, &repo.meta).await.unwrap();
    let heads: BTreeMap<_, _> = state.workspaces.into_iter().collect();
    assert_eq!(heads, model.workspaces);
}

/// Asks the engine `question`, and compares its answer with the model's.
async fn ask(engine: &MemEngine, model: &Model, question: Op, seen: &Seen) {
    match question {
        Op::FileChanges { .. }
        | Op::PagedChanges { .. }
        | Op::ChangedFiles { .. }
        | Op::PagedFiles { .. } => ask_changes(engine, model, question, seen).await,
        question => ask_history(engine, model, question, seen).await,
    }
}

/// Asks the engine `question`, on history, and compares its answer with the model's.
async fn ask_history(engine: &MemEngine, model: &Model, question: Op, seen: &Seen) {
    match question {
        Op::Find { at, digits } => {
            let text = model.pick(&at).hash().to_string();
            let prefix: IdPrefix = text[..digits].parse().unwrap();
            let found = engine.find_changesets(&prefix).await.unwrap();
            let expected = model.find(&prefix);
            note(
                seen,
                match &expected {
                    Found::None => "find: none",
                    Found::One(_) => "find: one",
                    Found::Several { .. } => "find: several",
                },
            );
            assert_eq!(found, expected, "{prefix}");
        }
        Op::History {
            include,
            exclude,
            limit,
        } => {
            let include: Vec<_> = include.iter().map(|p| model.pick(p)).collect();
            let exclude: Vec<_> = exclude.iter().map(|p| model.pick(p)).collect();
            check_history(engine, model, &include, &exclude, limit.value(), seen).await;
        }
        Op::PagedHistory {
            include,
            exclude,
            size,
        } => {
            let include: Vec<_> = include.iter().map(|p| model.pick(p)).collect();
            let exclude: Vec<_> = exclude.iter().map(|p| model.pick(p)).collect();
            check_paged_history(engine, model, &include, &exclude, size, seen).await;
        }
        Op::Ancestor { a, b } => {
            let (a, b) = (model.pick(&a), model.pick(&b));
            let found = engine.is_ancestor(a, b).await;
            if let Some(id) = model.first_unknown([&a, &b]) {
                same_error(&found, &Error::Unknown(id));
            } else {
                let expected = model.history.is_ancestor(a, b);
                note(
                    seen,
                    if expected {
                        "ancestor: yes"
                    } else {
                        "ancestor: no"
                    },
                );
                assert_eq!(found.unwrap(), expected);
            }
        }
        Op::Bases { a, b } => {
            let (a, b) = (model.pick(&a), model.pick(&b));
            let found = engine.merge_bases(a, b).await;
            if let Some(id) = model.first_unknown([&a, &b]) {
                same_error(&found, &Error::Unknown(id));
            } else {
                let expected = model.history.merge_bases(a, b);
                note(
                    seen,
                    match expected.len() {
                        0 => "merge bases: none",
                        1 => "merge bases: one",
                        _ => "merge bases: several",
                    },
                );
                assert_eq!(found.unwrap(), expected);
            }
        }
        Op::FirstParent { at, n } => {
            let at = model.pick(&at);
            let found = engine.first_parent_ancestor(at, n).await;
            if let Some(id) = model.first_unknown([&at]) {
                same_error(&found, &Error::Unknown(id));
            } else {
                let expected = model.history.first_parent_ancestor(at, n);
                if expected.is_none() {
                    note(seen, "first parent: past the root");
                }
                assert_eq!(found.unwrap(), expected);
            }
        }
        other => panic!("not a question on history: {other:?}"),
    }
}

/// Asks the engine `question`, on what changed, and compares its answer with the model's.
async fn ask_changes(engine: &MemEngine, model: &Model, question: Op, seen: &Seen) {
    match question {
        Op::FileChanges { at, after, limit } => {
            let at = model.pick(&at);
            let after = after.map(|a| path(AFTER_PATHS[a]));
            check_changes(engine, model, at, after.as_ref(), limit.value(), seen).await;
        }
        Op::PagedChanges { at, size } => {
            check_paged_changes(engine, model, model.pick(&at), size, seen).await;
        }
        Op::ChangedFiles {
            from,
            to,
            after,
            limit,
        } => {
            let from = from.map(|p| model.pick(&p));
            let to = to.map(|p| model.pick(&p));
            let after = after.map(|a| path(AFTER_PATHS[a]));
            check_files(engine, model, from, to, after.as_ref(), limit.value(), seen).await;
        }
        Op::PagedFiles { from, to, size } => {
            let from = from.map(|p| model.pick(&p));
            let to = to.map(|p| model.pick(&p));
            check_paged_files(engine, model, from, to, size, seen).await;
        }
        other => panic!("not a question on what changed: {other:?}"),
    }
}

/// The kind of an outcome, to count them.
fn kind(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Moves(_) => "the head moves",
        Outcome::Gives(Ok(_)) => "the head is there already",
        Outcome::Gives(Err(Error::Moved { .. })) => "a lost race",
        Outcome::Gives(Err(Error::Refused(Refusal::EmptyBatch))) => "an empty batch",
        Outcome::Gives(Err(Error::Refused(Refusal::Changeset { why, .. }))) => match **why {
            ChangesetRefusal::Undecodable(_) => "undecodable",
            ChangesetRefusal::UnknownParent(_) => "an unknown parent",
            ChangesetRefusal::Snapshot => "a snapshot",
            ChangesetRefusal::MissingNode(_) => "a missing node",
            ChangesetRefusal::MissingContent { .. } => "missing contents",
            ChangesetRefusal::WrongSize { .. } => "a wrong size",
            ChangesetRefusal::CopySource { .. } => "a copy from no file",
            ChangesetRefusal::Tree(_) => "changes that do not apply",
            _ => "another refusal",
        },
        Outcome::Gives(Err(_)) => "another error",
    }
}

/// The kind of the outcome of a put of changesets, to count them.
fn put_kind(outcome: &Result<Vec<ChangesetId>, Refusal>) -> &'static str {
    match outcome {
        Ok(_) => "put: known",
        Err(Refusal::EmptyBatch) => "put: an empty batch",
        Err(Refusal::Changeset { why, .. }) => match **why {
            ChangesetRefusal::Undecodable(_) => "put: undecodable",
            ChangesetRefusal::UnknownParent(_) => "put: an unknown parent",
            ChangesetRefusal::Snapshot => "put: a snapshot",
            ChangesetRefusal::MissingNode(_) => "put: a missing node",
            ChangesetRefusal::MissingContent { .. } => "put: missing contents",
            ChangesetRefusal::WrongSize { .. } => "put: a wrong size",
            ChangesetRefusal::CopySource { .. } => "put: a copy from no file",
            ChangesetRefusal::Tree(_) => "put: changes that do not apply",
            _ => "put: another refusal",
        },
        Err(_) => "put: another error",
    }
}

/// Every outcome the model can give.
const KINDS: &[&str] = &[
    "the head moves",
    "the head is there already",
    "a lost race",
    "an empty batch",
    "undecodable",
    "an unknown parent",
    "a snapshot",
    "a missing node",
    "missing contents",
    "a wrong size",
    "a copy from no file",
    "changes that do not apply",
    "put: known",
    "put: an empty batch",
    "put: undecodable",
    "put: an unknown parent",
    "put: a snapshot",
    "put: a missing node",
    "put: missing contents",
    "put: a wrong size",
    "put: a copy from no file",
    "put: changes that do not apply",
];

#[test]
fn the_engine_answers_as_the_model() {
    let config = ProptestConfig {
        cases: 64,
        ..ProptestConfig::default()
    };
    let ops = prop::collection::vec(op(), 1..40);
    // Every outcome must come, and a rare one can't be left to chance: the cases that must
    // show each are drawn from a fixed seed, the same on every machine and every run. Then as
    // many cases drawn at random check the model further.
    let fixed = TestRng::deterministic_rng(config.rng_algorithm);
    let fixed = TestRunner::new_with_rng(config.clone(), fixed);
    let (seen, others) = (Seen::default(), Seen::default());
    for (mut runner, seen) in [(fixed, &seen), (TestRunner::new(config), &others)] {
        let result = runner.run(&ops, |ops| {
            run(check(ops, seen));
            Ok(())
        });
        if let Err(error) = result {
            panic!("{error}");
        }
    }
    let seen = seen.lock().unwrap();
    eprintln!("the outcomes of the creations: {seen:#?}");
    for kind in KINDS {
        assert!(seen.contains_key(kind), "never: {kind}");
    }
}

/// Every outcome of a question the model must see. Several merge bases need a criss-cross
/// of merges, which random parents seldom make: the tests by hand have one.
const QUESTION_KINDS: &[&str] = &[
    "find: none",
    "find: one",
    "find: several",
    "history: a rest",
    "history: the last page exactly full",
    "history: an unknown changeset",
    "history: a limit of 0",
    "ancestor: yes",
    "ancestor: no",
    "merge bases: none",
    "merge bases: one",
    "first parent: past the root",
    "changes: more",
    "changes: the last page exactly full",
    "changes: an unknown changeset",
    "changes: a limit of 0",
    "files: more",
    "files: the last page exactly full",
    "files: one changeset twice",
    "files: from or to no tree",
    "files: an unknown changeset",
    "files: a limit of 0",
];

#[test]
fn the_engine_answers_questions_as_the_model() {
    let config = ProptestConfig {
        cases: 64,
        ..ProptestConfig::default()
    };
    let ops = prop::collection::vec(question(), 10..60);
    // Every outcome must come, and a rare one can't be left to chance: the cases that must
    // show each are drawn from a fixed seed, the same on every machine and every run. Then as
    // many cases drawn at random check the model further.
    let fixed = TestRng::deterministic_rng(config.rng_algorithm);
    let fixed = TestRunner::new_with_rng(config.clone(), fixed);
    let (seen, others) = (Seen::default(), Seen::default());
    for (mut runner, seen) in [(fixed, &seen), (TestRunner::new(config), &others)] {
        let result = runner.run(&ops, |ops| {
            run(check(ops, seen));
            Ok(())
        });
        if let Err(error) = result {
            panic!("{error}");
        }
    }
    let seen = seen.lock().unwrap();
    eprintln!("the outcomes of the questions: {seen:#?}");
    for kind in QUESTION_KINDS {
        assert!(seen.contains_key(kind), "never: {kind}");
    }
}
