//! The engine against a model: a naive repository of maps, which knows nothing of stores.
//! Random sequences of calls, with batches broken in each way, on several workspaces, and
//! every read; the engine must give the same answers, and the same refusals, naming the
//! same changeset, path and rule.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use common::files::{File, Files, apply, children};
use common::rules::check_rules;
use common::{MemEngine, Repo, build_changes, changeset, content, path, put_all, refused, run};
use proptest::prelude::*;
use proptest::test_runner::TestRunner;
use urd_engine::{
    ChangesetRefusal, Created, Error, Listing, MAX_LISTING, Refusal, RepoApi, Workspace,
    WorkspaceName,
};
use urd_types::Hash;
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind};
use urd_types::id::{ChangesetId, ContentId, FileChangeListId};
use urd_types::object::Object;
use urd_types::path::{Name, RepoPath};
use urd_types::tree::Entry;

/// The paths the changes are made at: nested, so that every rule of the tree can break.
const PATHS: &[&str] = &["a", "b", "d/c", "d/e", "d/e/f", "g/h"];
/// The directories listed, some of them never directories.
const DIRS: &[&str] = &["d", "d/e", "g", "a", "big", "x"];
/// The names a listing starts after.
const AFTER: &[&str] = &["a", "c", "d", "e", "f00100", "z"];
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
            .map(|p| self.known[p].0.clone())
            .unwrap_or_default();
        let files = apply(&base, &changes).map_err(|r| refuse(ChangesetRefusal::Tree(r)))?;
        self.known.insert(id, (files, changeset));
        self.order.push(id);
        Ok(id)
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

/// How many times each kind of outcome was seen.
type Seen = Mutex<BTreeMap<&'static str, usize>>;

async fn check(ops: Vec<Op>, seen: &Seen) {
    let repo = Repo::new().await;
    let engine: &MemEngine = &repo.engine;
    let big = Big::new();
    let mut model = start(engine).await;
    for op in ops {
        match op {
            Op::Put(numbers) => {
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
        }
    }
    let state = check_rules(&repo.objects, &repo.meta).await.unwrap();
    let heads: BTreeMap<_, _> = state.workspaces.into_iter().collect();
    assert_eq!(heads, model.workspaces);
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
];

#[test]
fn the_engine_answers_as_the_model() {
    let seen = Seen::default();
    let config = ProptestConfig {
        cases: 64,
        ..ProptestConfig::default()
    };
    let mut runner = TestRunner::new(config);
    let ops = prop::collection::vec(op(), 1..40);
    let result = runner.run(&ops, |ops| {
        run(check(ops, &seen));
        Ok(())
    });
    if let Err(error) = result {
        panic!("{error}");
    }
    let seen = seen.lock().unwrap();
    eprintln!("the outcomes of the creations: {seen:#?}");
    for kind in KINDS {
        assert!(seen.contains_key(kind), "never: {kind}");
    }
}
