//! A repository through a client and a server is the repository: random sequences of
//! calls, of every method of the interface, on an engine in the test's process and through
//! a client on a server of a second engine, from the same start. Every answer, and every
//! error, must be the same, naming the same changeset, path and rule.
//!
//! Over a real socket of the loopback, then in the simulation of the network; and over the
//! loopback between two repositories on disk, the server's metadata a group of one voter.
//! The clocks of both engines stand still at the same time, so that a land rebased on each
//! makes the same changesets.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use common::{Frozen, Repo, Scratch, Server, changeset, content, encoded, path, run, write};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};
use urd_engine::{
    Annotation, Engine, LandRequest, Moves, RefName, RefRules, RepoApi, SourceId, SourceIdPrefix,
    SourceName, Tag, Tagger, WorkspaceName,
};
use urd_env::sim::Sim;
use urd_env::{Env, Net, RealEnv};
use urd_git::oid::{Kind, oid};
use urd_local::{Local, Options as LocalOptions};
use urd_rpc::RemoteClient;
use urd_types::Hash;
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind, Person, Timestamp};
use urd_types::id::{ChangesetId, ContentId, IdPrefix, TreeId};
use urd_types::path::{Name, RepoPath};

/// The paths the changes are made at: nested, so that the rules of trees can break.
const PATHS: &[&str] = &["a", "b", "d/c", "d/e", "d/e/f"];
/// The directories listed, some never directories.
const DIRS: &[&str] = &["d", "d/e", "big", "a", "x"];
/// The names and paths a page starts after.
const AFTER: &[&str] = &["a", "c", "d", "f01000", "z"];
/// The workspaces.
const WORKSPACES: &[&str] = &["default", "w1"];
/// The names of refs and tags: two of them clash.
const NAMES: &[&str] = &["main", "dev", "main/x", "v1"];
/// The ref the start makes, at the first changeset, that most lands go onto.
const DEV: usize = 1;
/// The sources of maps.
const SOURCES: &[&str] = &["git", "hg"];
/// The contents numbered below `CONTENTS` exist; the first `FIRST` are put at the start.
const CONTENTS: u64 = 6;
const FIRST: u64 = 3;
/// The files of the large changeset, whose list of changes is sharded.
const BIG: u64 = 2000;

/// A changeset the calls name.
#[derive(Clone, Debug)]
enum Pick {
    /// A known changeset, by its place among them.
    Known(usize),
    /// A changeset no one made.
    Stranger(u8),
}

/// A parent of a changeset of a batch.
#[derive(Clone, Debug)]
enum Parent {
    Pick(Pick),
    /// An earlier changeset of the batch, by its place.
    Earlier(usize),
}

/// A change of a changeset of a batch.
#[derive(Clone, Debug)]
enum Change {
    Write { content: u64, wrong_size: bool },
    Delete,
}

/// A changeset of a batch.
#[derive(Clone, Debug)]
enum Spec {
    Made {
        parents: Vec<Parent>,
        changes: Vec<(usize, Change)>,
        millis: u8,
    },
    /// Bytes that are no changeset.
    Garbage,
}

#[derive(Clone, Debug)]
enum Op {
    HasContents(Vec<u64>),
    PutContents(Vec<u64>),
    PutTooMany,
    PutChangeLists {
        valid: bool,
    },
    ReadContent(u64),
    ContentInfos(Vec<u64>),
    ContentsOfGitBlobs(Vec<u64>),
    Workspace(usize),
    Create {
        ws: usize,
        batch: Vec<Spec>,
        stale: bool,
    },
    PutChangesets(Vec<Spec>),
    Reference(usize),
    Refs {
        after: Option<usize>,
        limit: usize,
    },
    MakeRef {
        name: usize,
        head: Pick,
        anywhere: bool,
    },
    MoveRef {
        name: usize,
        to: Pick,
        stale: bool,
    },
    Tag(usize),
    Tags {
        after: Option<usize>,
        limit: usize,
    },
    TagChangesets {
        after: Option<usize>,
        limit: usize,
    },
    MakeTag {
        name: usize,
        at: Pick,
        annotated: bool,
    },
    DeclareSource {
        source: usize,
        config: u8,
    },
    Declaration(usize),
    MapIds {
        source: usize,
        entries: Vec<(u8, Pick)>,
    },
    MappedIds {
        source: usize,
        ids: Vec<u8>,
    },
    FindMappedIds {
        source: usize,
        digits: u8,
    },
    Changesets(Vec<Pick>),
    Entry {
        at: Pick,
        path: usize,
    },
    ListDir {
        at: Pick,
        dir: Option<usize>,
        after: Option<usize>,
        limit: usize,
    },
    RootTree(Pick),
    GitTree(Pick),
    ListTree {
        at: Pick,
        after: Option<usize>,
        limit: usize,
    },
    FindChangesets {
        at: Pick,
        digits: usize,
    },
    History {
        include: Vec<Pick>,
        exclude: Vec<Pick>,
        limit: usize,
    },
    IsAncestor(Pick, Pick),
    MergeBases(Pick, Pick),
    FirstParentAncestor(Pick, u64),
    FileChanges {
        of: Pick,
        after: Option<usize>,
        limit: usize,
    },
    ChangedFiles {
        from: Option<Pick>,
        to: Option<Pick>,
        after: Option<usize>,
        limit: usize,
    },
    Land {
        ws: usize,
        onto: usize,
        squash: bool,
        message: bool,
        stale: bool,
    },
}

fn pick() -> impl Strategy<Value = Pick> {
    prop_oneof![
        8 => (0..64_usize).prop_map(Pick::Known),
        1 => any::<u8>().prop_map(Pick::Stranger),
    ]
}

fn parent() -> impl Strategy<Value = Parent> {
    prop_oneof![
        3 => pick().prop_map(Parent::Pick),
        1 => (0..4_usize).prop_map(Parent::Earlier),
    ]
}

fn change() -> impl Strategy<Value = Change> {
    prop_oneof![
        4 => (
            prop_oneof![4 => 0..FIRST, 1 => FIRST..=CONTENTS],
            prop::bool::weighted(0.05),
        )
            .prop_map(|(content, wrong_size)| Change::Write { content, wrong_size }),
        1 => Just(Change::Delete),
    ]
}

fn spec() -> impl Strategy<Value = Spec> {
    prop_oneof![
        12 => (
            prop::collection::vec(parent(), 0..=2),
            prop::collection::vec((0..PATHS.len(), change()), 0..4),
            any::<u8>(),
        )
            .prop_map(|(parents, changes, millis)| Spec::Made { parents, changes, millis }),
        1 => Just(Spec::Garbage),
    ]
}

fn batch() -> impl Strategy<Value = Vec<Spec>> {
    prop::collection::vec(spec(), 0..4)
}

fn contents() -> impl Strategy<Value = Vec<u64>> {
    prop::collection::vec(0..=CONTENTS, 0..4)
}

fn limit() -> impl Strategy<Value = usize> {
    prop_oneof![1 => Just(0_usize), 6 => 1..4_usize, 1 => Just(5000_usize)]
}

fn maybe(n: usize) -> impl Strategy<Value = Option<usize>> {
    prop::option::of(0..n)
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        1 => contents().prop_map(Op::HasContents),
        1 => contents().prop_map(Op::PutContents),
        1 => Just(Op::PutTooMany),
        1 => any::<bool>().prop_map(|valid| Op::PutChangeLists { valid }),
        1 => (0..=CONTENTS).prop_map(Op::ReadContent),
        1 => contents().prop_map(Op::ContentInfos),
        1 => contents().prop_map(Op::ContentsOfGitBlobs),
        1 => (0..WORKSPACES.len()).prop_map(Op::Workspace),
        4 => (0..WORKSPACES.len(), batch(), prop::bool::weighted(0.2))
            .prop_map(|(ws, batch, stale)| Op::Create { ws, batch, stale }),
        2 => batch().prop_map(Op::PutChangesets),
        1 => (0..NAMES.len()).prop_map(Op::Reference),
        1 => (maybe(NAMES.len()), limit()).prop_map(|(after, limit)| Op::Refs { after, limit }),
        2 => (0..NAMES.len(), pick(), any::<bool>())
            .prop_map(|(name, head, anywhere)| Op::MakeRef { name, head, anywhere }),
        2 => (0..NAMES.len(), pick(), prop::bool::weighted(0.2))
            .prop_map(|(name, to, stale)| Op::MoveRef { name, to, stale }),
        1 => (0..NAMES.len()).prop_map(Op::Tag),
        1 => (maybe(NAMES.len()), limit()).prop_map(|(after, limit)| Op::Tags { after, limit }),
        1 => (maybe(NAMES.len()), limit())
            .prop_map(|(after, limit)| Op::TagChangesets { after, limit }),
        2 => (0..NAMES.len(), pick(), any::<bool>())
            .prop_map(|(name, at, annotated)| Op::MakeTag { name, at, annotated }),
        1 => (0..SOURCES.len(), 0..2_u8)
            .prop_map(|(source, config)| Op::DeclareSource { source, config }),
        1 => (0..SOURCES.len()).prop_map(Op::Declaration),
        2 => (0..SOURCES.len(), prop::collection::vec((0..6_u8, pick()), 0..4))
            .prop_map(|(source, entries)| Op::MapIds { source, entries }),
        1 => (0..SOURCES.len(), prop::collection::vec(0..6_u8, 0..4))
            .prop_map(|(source, ids)| Op::MappedIds { source, ids }),
        1 => (0..SOURCES.len(), 1..3_u8)
            .prop_map(|(source, digits)| Op::FindMappedIds { source, digits }),
        1 => prop::collection::vec(pick(), 0..4).prop_map(Op::Changesets),
        1 => (pick(), 0..PATHS.len()).prop_map(|(at, path)| Op::Entry { at, path }),
        2 => (pick(), maybe(DIRS.len()), maybe(AFTER.len()), limit())
            .prop_map(|(at, dir, after, limit)| Op::ListDir { at, dir, after, limit }),
        1 => pick().prop_map(Op::RootTree),
        1 => pick().prop_map(Op::GitTree),
        1 => (pick(), maybe(AFTER.len()), limit())
            .prop_map(|(at, after, limit)| Op::ListTree { at, after, limit }),
        1 => (pick(), 1..6_usize).prop_map(|(at, digits)| Op::FindChangesets { at, digits }),
        2 => (
            prop::collection::vec(pick(), 0..3),
            prop::collection::vec(pick(), 0..2),
            limit(),
        )
            .prop_map(|(include, exclude, limit)| Op::History { include, exclude, limit }),
        1 => (pick(), pick()).prop_map(|(a, b)| Op::IsAncestor(a, b)),
        1 => (pick(), pick()).prop_map(|(a, b)| Op::MergeBases(a, b)),
        1 => (pick(), 0..4_u64).prop_map(|(of, n)| Op::FirstParentAncestor(of, n)),
        1 => (pick(), maybe(AFTER.len()), limit())
            .prop_map(|(of, after, limit)| Op::FileChanges { of, after, limit }),
        1 => (
            prop::option::of(pick()),
            prop::option::of(pick()),
            maybe(AFTER.len()),
            limit(),
        )
            .prop_map(|(from, to, after, limit)| Op::ChangedFiles { from, to, after, limit }),
        3 => (
            0..WORKSPACES.len(),
            prop_oneof![3 => Just(DEV), 1 => 0..NAMES.len()],
            any::<bool>(),
            any::<bool>(),
            prop::bool::weighted(0.2),
        )
            .prop_map(|(ws, onto, squash, message, stale)| Op::Land {
                ws,
                onto,
                squash,
                message,
                stale,
            }),
    ]
}

/// What the calls know: the changesets made, in the order they were.
struct Known {
    changesets: Vec<ChangesetId>,
    /// The nodes of the large changeset's list of changes.
    nodes: Vec<Vec<u8>>,
}

impl Known {
    fn changeset(&self, pick: &Pick) -> ChangesetId {
        match *pick {
            Pick::Known(i) if !self.changesets.is_empty() => {
                self.changesets[i % self.changesets.len()]
            }
            Pick::Known(i) => stranger(u8::try_from(i % 256).unwrap()),
            Pick::Stranger(n) => stranger(n),
        }
    }

    fn changesets(&self, picks: &[Pick]) -> Vec<ChangesetId> {
        picks.iter().map(|pick| self.changeset(pick)).collect()
    }

    fn batch(&self, specs: &[Spec]) -> Vec<Vec<u8>> {
        let mut ids: Vec<ChangesetId> = Vec::new();
        let mut bytes = Vec::new();
        for spec in specs {
            match spec {
                Spec::Made {
                    parents,
                    changes,
                    millis,
                } => {
                    let parents: Vec<ChangesetId> = parents
                        .iter()
                        .map(|parent| match parent {
                            Parent::Pick(pick) => self.changeset(pick),
                            Parent::Earlier(i) if !ids.is_empty() => ids[i % ids.len()],
                            Parent::Earlier(i) => stranger(u8::try_from(*i).unwrap()),
                        })
                        .collect();
                    let changes: BTreeMap<RepoPath, FileChange> = changes
                        .iter()
                        .map(|(at, change)| (path(PATHS[*at]), file_change(change)))
                        .collect();
                    let (encoded, id) = encoded(&changeset(&parents, changes, i64::from(*millis)));
                    ids.push(id);
                    bytes.push(encoded);
                }
                Spec::Garbage => bytes.push(b"no changeset".to_vec()),
            }
        }
        bytes
    }
}

/// An id no one made, numbered `n`.
fn stranger(n: u8) -> ChangesetId {
    ChangesetId::of(&[0xee, n])
}

fn file_change(change: &Change) -> FileChange {
    match *change {
        Change::Write {
            content: n,
            wrong_size,
        } => {
            let bytes = content(n);
            FileChange::Change {
                content: ContentId::of(&bytes),
                size: bytes.len() as u64 + u64::from(wrong_size),
                kind: FileKind::Regular,
                copy_from: None,
            }
        }
        Change::Delete => FileChange::Delete,
    }
}

fn ws(i: usize) -> WorkspaceName {
    WorkspaceName::new(WORKSPACES[i]).unwrap()
}

fn name(i: usize) -> RefName {
    RefName::new(NAMES[i]).unwrap()
}

fn source(i: usize) -> SourceName {
    SourceName::new(SOURCES[i]).unwrap()
}

fn source_id(n: u8) -> SourceId {
    SourceId::new(vec![0x5a, n]).unwrap()
}

fn after_name(i: Option<usize>) -> Option<Name> {
    i.map(|i| Name::new(AFTER[i]).unwrap())
}

fn after_path(i: Option<usize>) -> Option<RepoPath> {
    i.map(|i| path(AFTER[i]))
}

/// A tag at `at`, annotated or not.
fn tag(at: ChangesetId, annotated: bool) -> Tag {
    Tag {
        changeset: at,
        annotation: annotated.then(|| Annotation {
            tagger: Some(Tagger {
                person: Person {
                    name: "Ada".into(),
                    email: "ada@example.com".into(),
                },
                time: Timestamp {
                    millis: 1_000,
                    offset_minutes: 60,
                },
            }),
            message: "a release\n".into(),
            extra: BTreeMap::new(),
        }),
    }
}

/// Makes one call `op` on `repo`; gives its answer as text, and the changesets it made.
#[allow(
    clippy::too_many_lines,
    reason = "one arm for each call of the interface"
)]
async fn apply<A: RepoApi>(repo: &A, op: &Op, known: &Known) -> (String, Vec<ChangesetId>) {
    let mut made = Vec::new();
    let answer = match op {
        Op::HasContents(ns) => {
            let ids: Vec<ContentId> = ns.iter().map(|&n| ContentId::of(&content(n))).collect();
            format!("{:?}", repo.has_contents(&ids).await)
        }
        Op::PutContents(ns) => {
            let contents = ns.iter().map(|&n| content(n)).collect();
            format!("{:?}", repo.put_contents(contents).await)
        }
        Op::PutTooMany => format!("{:?}", repo.put_contents(vec![Vec::new(); 1025]).await),
        Op::PutChangeLists { valid } => {
            let nodes = if *valid {
                known.nodes.clone()
            } else {
                vec![b"no node".to_vec()]
            };
            format!("{:?}", repo.put_change_lists(nodes).await)
        }
        Op::ReadContent(n) => format!("{:?}", repo.read_content(ContentId::of(&content(*n))).await),
        Op::ContentInfos(ns) => {
            let ids: Vec<ContentId> = ns.iter().map(|&n| ContentId::of(&content(n))).collect();
            format!("{:?}", repo.content_infos(&ids).await)
        }
        Op::ContentsOfGitBlobs(ns) => {
            let blobs: Vec<_> = ns
                .iter()
                .map(|&n| oid(Kind::Blob, &content(n)).unwrap())
                .collect();
            format!("{:?}", repo.contents_of_git_blobs(&blobs).await)
        }
        Op::Workspace(i) => format!("{:?}", repo.workspace(&ws(*i)).await),
        Op::Create {
            ws: i,
            batch,
            stale,
        } => {
            let version = repo
                .workspace(&ws(*i))
                .await
                .unwrap()
                .map_or(0, |workspace| workspace.version);
            let expected = if *stale { version + 1 } else { version };
            let answer = repo
                .create_changesets(&ws(*i), known.batch(batch), expected)
                .await;
            if let Ok(created) = &answer {
                made.push(created.head);
            }
            format!("{answer:?}")
        }
        Op::PutChangesets(batch) => {
            let answer = repo.put_changesets(known.batch(batch)).await;
            if let Ok(ids) = &answer {
                made.extend(ids);
            }
            format!("{answer:?}")
        }
        Op::Reference(i) => format!("{:?}", repo.reference(&name(*i)).await),
        Op::Refs { after, limit } => {
            let after = after.map(name);
            format!("{:?}", repo.refs(after.as_ref(), *limit).await)
        }
        Op::MakeRef {
            name: i,
            head,
            anywhere,
        } => {
            let rules = RefRules {
                moves: if *anywhere {
                    Moves::Anywhere
                } else {
                    Moves::Forward
                },
                ..RefRules::default()
            };
            format!(
                "{:?}",
                repo.make_ref(&name(*i), known.changeset(head), rules).await
            )
        }
        Op::MoveRef { name: i, to, stale } => {
            let version = repo
                .reference(&name(*i))
                .await
                .unwrap()
                .map_or(0, |reference| reference.version);
            let expected = if *stale { version + 1 } else { version };
            format!(
                "{:?}",
                repo.move_ref(&name(*i), known.changeset(to), expected)
                    .await
            )
        }
        Op::Tag(i) => format!("{:?}", repo.tag(&name(*i)).await),
        Op::Tags { after, limit } => {
            let after = after.map(name);
            format!("{:?}", repo.tags(after.as_ref(), *limit).await)
        }
        Op::TagChangesets { after, limit } => {
            let after = after.map(name);
            format!("{:?}", repo.tag_changesets(after.as_ref(), *limit).await)
        }
        Op::MakeTag {
            name: i,
            at,
            annotated,
        } => format!(
            "{:?}",
            repo.make_tag(&name(*i), tag(known.changeset(at), *annotated))
                .await
        ),
        Op::DeclareSource { source: i, config } => format!(
            "{:?}",
            repo.declare_source(&source(*i), Hash::from_bytes([*config; 32]))
                .await
        ),
        Op::Declaration(i) => format!("{:?}", repo.declaration(&source(*i)).await),
        Op::MapIds { source: i, entries } => {
            let entries = entries
                .iter()
                .map(|(n, pick)| (source_id(*n), known.changeset(pick)))
                .collect();
            format!("{:?}", repo.map_ids(&source(*i), entries).await)
        }
        Op::MappedIds { source: i, ids } => {
            let ids: Vec<SourceId> = ids.iter().map(|&n| source_id(n)).collect();
            format!("{:?}", repo.mapped_ids(&source(*i), &ids).await)
        }
        Op::FindMappedIds { source: i, digits } => {
            let prefix: SourceIdPrefix = if *digits == 1 { "5" } else { "5a" }.parse().unwrap();
            format!("{:?}", repo.find_mapped_ids(&source(*i), &prefix).await)
        }
        Op::Changesets(picks) => {
            format!("{:?}", repo.changesets(&known.changesets(picks)).await)
        }
        Op::Entry { at, path: p } => format!(
            "{:?}",
            repo.entry(known.changeset(at), &path(PATHS[*p])).await
        ),
        Op::ListDir {
            at,
            dir,
            after,
            limit,
        } => {
            let dir = dir.map(|i| path(DIRS[i]));
            let after = after_name(*after);
            format!(
                "{:?}",
                repo.list_dir(known.changeset(at), dir.as_ref(), after.as_ref(), *limit)
                    .await
            )
        }
        Op::RootTree(at) => format!("{:?}", repo.root_tree(known.changeset(at)).await),
        Op::GitTree(at) => format!("{:?}", repo.git_tree(known.changeset(at)).await),
        Op::ListTree { at, after, limit } => {
            let tree = repo
                .root_tree(known.changeset(at))
                .await
                .unwrap_or_else(|_| TreeId::of(b"no tree"));
            let after = after_name(*after);
            format!("{:?}", repo.list_tree(tree, after.as_ref(), *limit).await)
        }
        Op::FindChangesets { at, digits } => {
            let text = known.changeset(at).to_string();
            let prefix: IdPrefix = text[..*digits].parse().unwrap();
            format!("{:?}", repo.find_changesets(&prefix).await)
        }
        Op::History {
            include,
            exclude,
            limit,
        } => format!(
            "{:?}",
            repo.history(
                &known.changesets(include),
                &known.changesets(exclude),
                *limit
            )
            .await
        ),
        Op::IsAncestor(a, b) => format!(
            "{:?}",
            repo.is_ancestor(known.changeset(a), known.changeset(b))
                .await
        ),
        Op::MergeBases(a, b) => format!(
            "{:?}",
            repo.merge_bases(known.changeset(a), known.changeset(b))
                .await
        ),
        Op::FirstParentAncestor(of, n) => format!(
            "{:?}",
            repo.first_parent_ancestor(known.changeset(of), *n).await
        ),
        Op::FileChanges { of, after, limit } => {
            let after = after_path(*after);
            format!(
                "{:?}",
                repo.file_changes(known.changeset(of), after.as_ref(), *limit)
                    .await
            )
        }
        Op::ChangedFiles {
            from,
            to,
            after,
            limit,
        } => {
            let after = after_path(*after);
            format!(
                "{:?}",
                repo.changed_files(
                    from.as_ref().map(|pick| known.changeset(pick)),
                    to.as_ref().map(|pick| known.changeset(pick)),
                    after.as_ref(),
                    *limit
                )
                .await
            )
        }
        Op::Land {
            ws: i,
            onto,
            squash,
            message,
            stale,
        } => {
            let version = repo
                .workspace(&ws(*i))
                .await
                .unwrap()
                .map_or(0, |workspace| workspace.version);
            let request = LandRequest {
                workspace: ws(*i),
                expected: if *stale { version + 1 } else { version },
                onto: name(*onto),
                squash: *squash,
                message: message.then(|| "landed as one".to_owned()),
                agent: None,
            };
            let answer = repo.land(request).await;
            if let Ok(landed) = &answer {
                made.extend(landed.landed.iter().map(|&(_, made)| made));
            }
            format!("{answer:?}")
        }
    };
    (answer, made)
}

/// Brings `repo` to the start every run begins at: the first contents, a first changeset,
/// and a large one whose list of changes is sharded, on the default workspace; the first
/// source declared; and the ref [`DEV`] at the first changeset. Gives what the calls know.
async fn start<A: RepoApi>(repo: &A) -> Known {
    let first: Vec<Vec<u8>> = (0..FIRST).map(content).collect();
    repo.put_contents(first).await.unwrap();
    let big: Vec<Vec<u8>> = (0..BIG).map(|n| content(10_000 + n)).collect();
    for chunk in big.chunks(1_000) {
        repo.put_contents(chunk.to_vec()).await.unwrap();
    }
    let root = changeset(&[], [(path("a"), write(&content(0)))].into(), 0);
    let (root_bytes, root_id) = encoded(&root);
    let changes: BTreeMap<RepoPath, FileChange> = (0..BIG)
        .map(|n| (path(&format!("big/f{n:05}")), write(&content(10_000 + n))))
        .collect();
    let mut nodes = Vec::new();
    let built = FileChanges::build(&[root_id], &changes, |node| nodes.push(node.bytes)).unwrap();
    assert!(!nodes.is_empty(), "the large changeset's list is sharded");
    repo.put_change_lists(nodes.clone()).await.unwrap();
    let mut large: Changeset = changeset(&[root_id], BTreeMap::new(), 1);
    large.file_changes = built.file_changes;
    let (large_bytes, large_id) = encoded(&large);
    let workspace = WorkspaceName::default_workspace();
    let version = repo.workspace(&workspace).await.unwrap().unwrap().version;
    repo.create_changesets(&workspace, vec![root_bytes, large_bytes], version)
        .await
        .unwrap();
    repo.declare_source(&source(0), Hash::from_bytes([0; 32]))
        .await
        .unwrap();
    repo.make_ref(&name(DEV), root_id, RefRules::default())
        .await
        .unwrap();
    Known {
        changesets: vec![root_id, large_id],
        nodes,
    }
}

/// Runs `ops` on `local` and on `remote`, which start the same: the first difference, if
/// any.
async fn compare<L: RepoApi, R: RepoApi>(local: &L, remote: &R, ops: &[Op]) -> Result<(), String> {
    let mut known = start(local).await;
    let remote_known = start(remote).await;
    if known.changesets != remote_known.changesets {
        return Err("the two starts differ".into());
    }
    for (step, op) in ops.iter().enumerate() {
        let (expected, made) = apply(local, op, &known).await;
        let (answer, _) = apply(remote, op, &known).await;
        if expected != answer {
            return Err(format!(
                "step {step}, {op:?}:\n  in process: {expected}\n  remote:     {answer}"
            ));
        }
        known.changesets.extend(made);
    }
    Ok(())
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    prop::collection::vec(op(), 1..48)
}

#[test]
fn over_the_loopback_a_remote_repository_answers_as_one_in_process() {
    let mut runner = TestRunner::new(Config {
        cases: 32,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&ops(), |ops| {
            let outcome = run(async {
                let env = RealEnv::new();
                let local = Repo::new(Frozen(env.clone())).await;
                let behind = Repo::new(Frozen(env.clone())).await;
                let server =
                    Server::start(&env, vec![("team/mono", Arc::clone(&behind.engine))]).await;
                let remote = server.client(&env, "team/mono");
                let outcome = compare(&*local.engine, &remote, &ops).await;
                server.stop().await;
                outcome
            });
            prop_assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
            Ok(())
        })
        .unwrap();
}

/// An engine over a repository of `urd-local` in `dir`, deferring durability as a
/// server's do, its metadata a group of one voter if `group`; and the repository, to
/// close.
async fn on_disk(
    env: Frozen<RealEnv>,
    dir: &std::path::Path,
    group: bool,
) -> (Arc<impl RepoApi + 'static>, Local<Frozen<RealEnv>>) {
    let options = LocalOptions::default().with_defer(true);
    let options = if group {
        options.with_group(1)
    } else {
        options
    };
    let local = Local::init(env.clone(), dir, options).await.unwrap();
    assert_eq!(local.is_group(), group);
    let (engine, _) = Engine::init(env, local.clone(), local.meta().clone())
        .await
        .unwrap();
    (Arc::new(engine), local)
}

#[test]
fn a_remote_repository_whose_metadata_is_a_group_answers_as_one_in_process() {
    let mut runner = TestRunner::new(Config {
        cases: 12,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&ops(), |ops| {
            let outcome = run(async {
                let env = RealEnv::new();
                let (here, there) = (Scratch::new(), Scratch::new());
                let (local, plain) = on_disk(Frozen(env.clone()), &here.dir, false).await;
                let (behind, group) = on_disk(Frozen(env.clone()), &there.dir, true).await;
                let server = Server::start(&env, vec![("team/mono", behind)]).await;
                let remote = server.client(&env, "team/mono");
                let outcome = compare(&*local, &remote, &ops).await;
                server.stop().await;
                drop(local);
                plain.close().await.unwrap();
                group.close().await.unwrap();
                outcome
            });
            prop_assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
            Ok(())
        })
        .unwrap();
}

/// The port of the server in the simulation.
const PORT: u16 = 7700;

#[test]
fn in_the_simulation_a_remote_repository_answers_as_one_in_process() {
    let mut runner = TestRunner::new(Config {
        cases: 8,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&(ops(), any::<u64>()), |(ops, seed)| {
            let mut sim = Sim::new(seed);
            sim.host("server", |env| async move {
                let behind = Repo::new(Frozen(env.clone())).await;
                let listener = env.net().bind(PORT).await?;
                let engine = Arc::clone(&behind.engine);
                let router = urd_rpc::router(move |name: &str| {
                    (name == "mono").then(|| Arc::clone(&engine))
                });
                urd_rpc::serve(listener, router, std::future::pending()).await;
                Ok(())
            })
            .unwrap();
            sim.client("client", |env| async move {
                // The server binds its port in its first steps.
                tokio::time::sleep(Duration::from_millis(50)).await;
                let local = Repo::new(Frozen(env.clone())).await;
                let remote = RemoteClient::new(&env, &format!("http://server:{PORT}/mono"))
                    .map_err(io::Error::other)?
                    .with_timeout(Duration::from_secs(10));
                compare(&*local.engine, &remote, &ops)
                    .await
                    .map_err(io::Error::other)
            })
            .unwrap();
            let outcome = sim.run();
            prop_assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
            Ok(())
        })
        .unwrap();
}
