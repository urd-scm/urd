//! The readable views over the network: a changeset decoded is the changeset the repository
//! holds, field by field, on changesets drawn at random; a page of history is the page the
//! repository gives, page by page, and by path the changesets that change the path; a
//! diff names its files and the limits it holds them to, the contents of each side, and
//! each line of a hunk with its bytes and its newline; a revision resolves or says why not,
//! or what it could name. And every method, called by a plain HTTP client in Connect's JSON
//! with no generated code, gives a document a person or a program in any language reads.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::{MemEngine, Repo, Server, changeset, content, encoded, path, run, write};
use connectrpc::ErrorCode;
use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use urd_engine::{
    HistoryRange, Moves, RefName, RefRules, RepoApi, SourceId, SourceName, Tag, WorkspaceName,
};
use urd_env::{Env, Net, RealEnv};
use urd_proto::view::v1 as pv;
use urd_proto::view::v1::resolve_response::Outcome;
use urd_types::agent::{Agent, AgentId, AgentProgram, Model};
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind, Person, Timestamp};
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::path::RepoPath;

/// A client of the generated code alone.
fn client(server: &Server) -> pv::ViewClient<SharedHttp2Connection> {
    let connection = Http2Connection::lazy_plaintext(
        format!("http://127.0.0.1:{}", server.port).parse().unwrap(),
    )
    .shared(16);
    pv::ViewClient::new(
        connection,
        ClientConfig::new(server.url("mono").parse().unwrap()),
    )
}

/// Makes `changesets` in `repo`, in order, the head of `default` moving to the last; their
/// contents are those of [`content`] numbered 0 to 9.
async fn make(repo: &MemEngine<RealEnv>, changesets: &[Changeset]) -> Vec<ChangesetId> {
    repo.put_contents((0..10).map(content).collect())
        .await
        .unwrap();
    let workspace = WorkspaceName::default_workspace();
    let mut ids = Vec::new();
    for changeset in changesets {
        let (bytes, id) = encoded(changeset);
        let version = repo
            .workspace(&workspace)
            .await
            .unwrap()
            .map_or(0, |workspace| workspace.version);
        repo.create_changesets(&workspace, vec![bytes], version)
            .await
            .unwrap();
        ids.push(id);
    }
    ids
}

/// The change that writes the contents numbered `n` as a file of `kind`.
fn write_kind(n: u64, kind: FileKind) -> FileChange {
    let bytes = content(n);
    FileChange::Change {
        content: ContentId::of(&bytes),
        size: bytes.len() as u64,
        kind,
        copy_from: None,
    }
}

/// The id of a message, checked against the id it should be: its bytes and its digits.
fn same_id(message: &pv::Id, id: ChangesetId) {
    assert_eq!(message.value, id.hash().as_bytes().to_vec());
    assert_eq!(message.hex, id.to_string());
}

/// A person and a time of a message, checked against what the changeset holds.
fn same_person(message: &pv::Person, person: &Person, time: Timestamp) {
    assert_eq!(message.name, person.name);
    assert_eq!(message.email, person.email);
    let at = message.time.as_option().unwrap();
    assert_eq!(
        at.seconds * 1000 + i64::from(at.millis),
        time.millis,
        "{at:?}"
    );
    assert!(at.millis < 1000);
    assert_eq!(at.offset_minutes, i32::from(time.offset_minutes));
}

// ---------------------------------------------------------------------------------------
// Changesets, decoded.

/// The names of the files of the changesets drawn.
const NAMES: [&str; 6] = ["a", "b", "c", "d/e", "d/f", "g"];

/// What a file of a drawn tree is: its contents' number, and its kind.
type Drawn = (u64, FileKind);

fn kind() -> impl Strategy<Value = FileKind> + Clone {
    prop_oneof![
        Just(FileKind::Regular),
        Just(FileKind::Executable),
        Just(FileKind::Symlink),
    ]
}

fn person() -> impl Strategy<Value = Person> {
    ("\\PC{0,12}", "[a-z.@é]{0,12}").prop_map(|(name, email)| Person { name, email })
}

fn time() -> impl Strategy<Value = Timestamp> {
    (any::<i64>(), any::<i16>()).prop_map(|(millis, offset_minutes)| Timestamp {
        millis,
        offset_minutes,
    })
}

/// A changeset drawn: the tree of its parent, and what it does to each name (`None`: it
/// leaves it; `Some(None)`: it removes it, if the parent has it; `Some(Some(file))`: it
/// writes it, perhaps as it was).
#[derive(Clone, Debug)]
struct Case {
    parent: BTreeMap<usize, Drawn>,
    changes: BTreeMap<usize, Option<Drawn>>,
    author: Person,
    author_time: Timestamp,
    committer: Option<(Person, Timestamp)>,
    message: String,
    change: Option<[u8; ChangeId::LEN]>,
    /// The agent that made it, if one did: whether it gave its id, and its program.
    agent: Option<(bool, bool)>,
}

fn case() -> impl Strategy<Value = Case> {
    let file = (0..4u64, kind());
    (
        prop::collection::btree_map(0..NAMES.len(), file.clone(), 0..NAMES.len()),
        prop::collection::btree_map(0..NAMES.len(), prop::option::of(file), 0..=NAMES.len()),
        person(),
        time(),
        prop::option::of((person(), time())),
        "\\PC{0,30}(\n\n\\PC{0,30})?",
        prop::option::of(any::<[u8; ChangeId::LEN]>()),
        prop::option::of((any::<bool>(), any::<bool>())),
    )
        .prop_map(
            |(parent, changes, author, author_time, committer, message, change, agent)| Case {
                parent,
                changes,
                author,
                author_time,
                committer,
                message,
                change,
                agent,
            },
        )
}

impl Case {
    /// The changes of the changeset, by path: a removal only of a file of the parent.
    fn file_changes(&self) -> BTreeMap<RepoPath, FileChange> {
        self.changes
            .iter()
            .filter_map(|(&name, change)| match change {
                Some((n, kind)) => Some((path(NAMES[name]), write_kind(*n, *kind))),
                None => self
                    .parent
                    .contains_key(&name)
                    .then(|| (path(NAMES[name]), FileChange::Delete)),
            })
            .collect()
    }

    /// The files it changes, adds and removes, as its tree and its parent's differ.
    fn counts(&self) -> (u64, u64, u64) {
        let (mut modified, mut added, mut removed) = (0, 0, 0);
        for (name, change) in &self.changes {
            match (self.parent.get(name), change) {
                (Some(_), None) => removed += 1,
                (None, Some(_)) => added += 1,
                (Some(was), Some(now)) if was != now => modified += 1,
                _ => {}
            }
        }
        (modified, added, removed)
    }

    /// The agent that made the changeset, if one did.
    fn agent(&self) -> Option<Agent> {
        self.agent.map(|(id, program)| Agent {
            model: Model::new("acme,large,2.1").unwrap(),
            id: id.then(|| AgentId::new("run-7").unwrap()),
            program: program.then(|| AgentProgram::new("acme-cli/3.1").unwrap()),
        })
    }

    /// The parent and the changeset.
    fn changesets(&self) -> (Changeset, Changeset) {
        let files = self
            .parent
            .iter()
            .map(|(&name, &(n, kind))| (path(NAMES[name]), write_kind(n, kind)))
            .collect();
        let parent = changeset(&[], files, 0);
        let (_, parent_id) = encoded(&parent);
        let mut child = Changeset::new(self.author.clone(), self.author_time);
        child.parents = vec![parent_id];
        child.message.clone_from(&self.message);
        child.file_changes = FileChanges::Inline(self.file_changes());
        child.change_id = self.change.map(ChangeId::from_bytes);
        child.provenance = self.agent().map(|agent| agent.provenance());
        if let Some((committer, time)) = &self.committer {
            child.committer = Some(committer.clone());
            child.commit_time = Some(*time);
        }
        (parent, child)
    }
}

#[test]
fn a_changeset_is_decoded_as_the_repository_holds_it() {
    // One server for every case: its tasks run on the runtime's threads between the cases.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (repo, server, client) = runtime.block_on(async {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let client = client(&server);
        (repo, server, client)
    });
    let mut runner = TestRunner::new(Config {
        cases: 64,
        ..Config::default()
    });
    runner
        .run(&case(), |case| {
            runtime.block_on(check_decoded(&repo.engine, &client, &case));
            Ok(())
        })
        .unwrap();
    runtime.block_on(server.stop());
}

/// That the changeset of `case`, made in `repo`, is decoded as it is held.
async fn check_decoded(
    repo: &MemEngine<RealEnv>,
    client: &pv::ViewClient<SharedHttp2Connection>,
    case: &Case,
) {
    let (parent, child) = case.changesets();
    let ids = make(repo, &[parent, child.clone()]).await;
    let held = repo.changesets(&[ids[1]]).await.unwrap()[0]
        .clone()
        .unwrap();
    assert_eq!(held, child);
    let request = pv::ChangesetsRequest {
        ids: vec![ids[1].hash().as_bytes().to_vec(), vec![7; 32]],
        ..Default::default()
    };
    let answer = client.changesets(request).await.unwrap().into_owned();
    assert_eq!(answer.changesets.len(), 2);
    // An id the repository lacks has no changeset.
    assert!(answer.changesets[1].changeset.as_option().is_none());
    let decoded = answer.changesets[0].changeset.as_option().unwrap();
    same_id(decoded.id.as_option().unwrap(), ids[1]);
    assert_eq!(decoded.parents.len(), 1);
    same_id(&decoded.parents[0], ids[0]);
    same_person(
        decoded.author.as_option().unwrap(),
        &held.author,
        held.author_time,
    );
    // A changeset without a committer was committed by its author, when it was written.
    same_person(
        decoded.committer.as_option().unwrap(),
        held.committer.as_ref().unwrap_or(&held.author),
        held.commit_time.unwrap_or(held.author_time),
    );
    assert_eq!(decoded.message, held.message);
    // The change it is a version of, with its letters, if it records one.
    match held.change_id {
        Some(change) => {
            let decoded = decoded.change.as_option().unwrap();
            assert_eq!(decoded.value, change.as_bytes());
            assert_eq!(decoded.text, change.to_string());
        }
        None => assert!(decoded.change.as_option().is_none()),
    }
    // The agent that made it, as it declared itself, if one did.
    match case.agent() {
        Some(agent) => {
            let decoded = decoded.agent.as_option().unwrap();
            assert_eq!(decoded.model, agent.model.as_str());
            assert_eq!(
                decoded.id.as_deref(),
                agent.id.as_ref().map(AgentId::as_str)
            );
            assert_eq!(
                decoded.program.as_deref(),
                agent.program.as_ref().map(AgentProgram::as_str)
            );
        }
        None => assert!(decoded.agent.as_option().is_none()),
    }
    let files = decoded.files.as_option().unwrap();
    assert_eq!(
        (files.modified, files.added, files.removed),
        case.counts(),
        "{case:?}"
    );
}

// ---------------------------------------------------------------------------------------
// History, decoded.

/// A history of `count` changesets, each on one or two of the earlier ones, each changing
/// one of [`NAMES`] (or, one in five, none): the changesets, oldest first.
fn history(count: usize, seed: u64) -> Vec<Changeset> {
    let mut made: Vec<ChangesetId> = Vec::new();
    let mut changesets = Vec::new();
    let mut state = seed;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        state >> 33
    };
    for i in 0..count {
        let mut parents = Vec::new();
        if let Some(&last) = made.last() {
            parents.push(last);
            let other = made[usize::try_from(next()).unwrap() % made.len()];
            if next() % 4 == 0 && other != last {
                parents.push(other);
            }
        }
        let mut changes = BTreeMap::new();
        if next() % 5 != 0 {
            let name = NAMES[usize::try_from(next()).unwrap() % NAMES.len()];
            changes.insert(path(name), write_kind(next() % 10, FileKind::Regular));
        }
        let changeset = changeset(&parents, changes, i64::try_from(i).unwrap());
        made.push(encoded(&changeset).1);
        changesets.push(changeset);
    }
    changesets
}

/// The ids of a page of history decoded.
fn page_ids(changesets: &[pv::Changeset]) -> Vec<ChangesetId> {
    changesets
        .iter()
        .map(|changeset| {
            let id = changeset.id.as_option().unwrap();
            ChangesetId::from_hash(urd_types::Hash::from_bytes(
                id.value.as_slice().try_into().unwrap(),
            ))
        })
        .collect()
}

/// A range of history of a message, as the repository writes it.
fn range(message: &pv::HistoryRange) -> HistoryRange {
    let ids = |ids: &[pv::Id]| {
        ids.iter()
            .map(|id| {
                ChangesetId::from_hash(urd_types::Hash::from_bytes(
                    id.value.as_slice().try_into().unwrap(),
                ))
            })
            .collect()
    };
    HistoryRange {
        include: ids(&message.include),
        exclude: ids(&message.exclude),
    }
}

fn bytes_of(ids: &[ChangesetId]) -> Vec<Vec<u8>> {
    ids.iter().map(|id| id.hash().as_bytes().to_vec()).collect()
}

#[test]
fn history_is_the_repository_history_page_by_page() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let ids = make(&repo.engine, &history(120, 7)).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let client = client(&server);
        for (include, exclude, limit) in [
            (vec![ids[119]], vec![], 1),
            (vec![ids[119]], vec![], 7),
            (vec![ids[119], ids[50]], vec![ids[30]], 16),
            (vec![ids[80]], vec![ids[79]], 3),
            (vec![ids[119]], vec![], 1000),
        ] {
            let mut range = Some(HistoryRange { include, exclude });
            while let Some(asked) = range {
                let expected = repo
                    .engine
                    .history(&asked.include, &asked.exclude, limit)
                    .await
                    .unwrap();
                let request = pv::HistoryRequest {
                    include: bytes_of(&asked.include),
                    exclude: bytes_of(&asked.exclude),
                    limit: limit as u64,
                    ..Default::default()
                };
                let answer = client.history(request).await.unwrap().into_owned();
                let expected_ids: Vec<ChangesetId> =
                    expected.changesets.iter().map(|(id, _)| *id).collect();
                assert_eq!(page_ids(&answer.changesets), expected_ids);
                for (decoded, (_, held)) in answer.changesets.iter().zip(&expected.changesets) {
                    assert_eq!(decoded.message, held.message);
                    assert_eq!(decoded.parents.len(), held.parents.len());
                }
                let rest = answer.rest.as_option().map(self::range);
                assert_eq!(rest, expected.rest);
                range = rest;
            }
        }
        // A limit of 0 is a page of 100.
        let request = pv::HistoryRequest {
            include: bytes_of(&[ids[119]]),
            ..Default::default()
        };
        let answer = client.history(request).await.unwrap().into_owned();
        assert_eq!(answer.changesets.len(), urd_rpc::DEFAULT_PAGE);
        assert!(answer.rest.as_option().is_some());
        server.stop().await;
    });
}

#[test]
fn history_by_path_is_the_changesets_that_change_it() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let changesets = history(150, 11);
        let ids = make(&repo.engine, &changesets).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let client = client(&server);
        let all = repo
            .engine
            .history(&[ids[149]], &[], 1000)
            .await
            .unwrap()
            .changesets;
        assert_eq!(all.len(), 150);
        for at in ["a", "d", "d/e", "g", "z", "d/e/x"] {
            let at = path(at);
            let expected: Vec<ChangesetId> = all
                .iter()
                .filter(|(_, changeset)| match &changeset.file_changes {
                    FileChanges::Inline(changes) => changes
                        .keys()
                        .any(|changed| changed == &at || at.is_ancestor_of(changed)),
                    FileChanges::Sharded(_) => unreachable!(),
                })
                .map(|(id, _)| *id)
                .collect();
            for limit in [1, 4, 1000] {
                let mut found = Vec::new();
                let mut range = Some(HistoryRange {
                    include: vec![ids[149]],
                    exclude: vec![],
                });
                let mut pages = 0;
                while let Some(asked) = range {
                    let request = pv::HistoryRequest {
                        include: bytes_of(&asked.include),
                        exclude: bytes_of(&asked.exclude),
                        limit,
                        path: Some(at.as_str().to_owned()),
                        ..Default::default()
                    };
                    let answer = client.history(request).await.unwrap().into_owned();
                    let page = page_ids(&answer.changesets);
                    assert!(page.len() <= usize::try_from(limit).unwrap());
                    found.extend(page);
                    range = answer.rest.as_option().map(self::range);
                    pages += 1;
                    assert!(pages <= 200, "{at}: no end");
                }
                assert_eq!(found, expected, "{at}, limit {limit}");
            }
        }
        // A path that is not one is refused.
        let request = pv::HistoryRequest {
            include: bytes_of(&[ids[149]]),
            path: Some("a//b".to_owned()),
            ..Default::default()
        };
        let error = client.history(request).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgument);
        server.stop().await;
    });
}

// ---------------------------------------------------------------------------------------
// Diff and Resolve, through the generated code.

#[test]
#[allow(clippy::too_many_lines, reason = "one case after another, in order")]
fn a_diff_names_its_files_their_hunks_and_its_limits() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let old = b"one\ntwo\nthree\n".to_vec();
        let new = b"one\n2\nthree\n".to_vec();
        let binary = b"\0bin".to_vec();
        repo.engine
            .put_contents(vec![old.clone(), new.clone(), binary.clone()])
            .await
            .unwrap();
        let root = changeset(
            &[],
            [
                (path("text"), write(&old)),
                (path("gone"), write(&old)),
                (path("tool"), write(&old)),
                (path("moved"), write(&new)),
            ]
            .into(),
            1,
        );
        let (_, root_id) = encoded(&root);
        let mut tool = write(&old);
        if let FileChange::Change { kind, .. } = &mut tool {
            *kind = FileKind::Executable;
        }
        let renamed = FileChange::Change {
            content: ContentId::of(&new),
            size: new.len() as u64,
            kind: FileKind::Regular,
            copy_from: Some((path("moved"), root_id)),
        };
        let child = changeset(
            &[root_id],
            [
                (path("text"), write(&new)),
                (path("gone"), FileChange::Delete),
                (path("tool"), tool),
                (path("bin"), write(&binary)),
                (path("moved"), FileChange::Delete),
                (path("there"), renamed),
            ]
            .into(),
            2,
        );
        let ids = make(&repo.engine, &[root, child]).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let client = client(&server);
        let request = pv::DiffRequest {
            to: ids[1].hash().as_bytes().to_vec(),
            ..Default::default()
        };
        let answer = client.diff(request).await.unwrap().into_owned();
        same_id(answer.from.as_option().unwrap(), ids[0]);
        same_id(answer.to.as_option().unwrap(), ids[1]);
        assert!(!answer.more);
        let limits = answer.limits.as_option().unwrap();
        assert!(limits.files > 0 && limits.lines > 0 && limits.bytes > 0);
        assert!(limits.file_lines > 0 && limits.file_bytes > 0);
        let files: Vec<(&str, pv::Change, pv::Omitted)> = answer
            .files
            .iter()
            .map(|file| {
                (
                    file.path.as_str(),
                    file.change.as_known().unwrap(),
                    file.omitted.as_known().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            files,
            [
                ("bin", pv::Change::CHANGE_ADDED, pv::Omitted::OMITTED_BINARY),
                (
                    "gone",
                    pv::Change::CHANGE_REMOVED,
                    pv::Omitted::OMITTED_NONE
                ),
                (
                    "moved",
                    pv::Change::CHANGE_REMOVED,
                    pv::Omitted::OMITTED_NONE
                ),
                (
                    "text",
                    pv::Change::CHANGE_MODIFIED,
                    pv::Omitted::OMITTED_NONE
                ),
                (
                    "there",
                    pv::Change::CHANGE_RENAMED,
                    pv::Omitted::OMITTED_NONE
                ),
                (
                    "tool",
                    pv::Change::CHANGE_MODE_CHANGED,
                    pv::Omitted::OMITTED_NONE
                ),
            ]
        );
        let there = &answer.files[4];
        assert_eq!(there.from_path.as_deref(), Some("moved"));
        // The same bytes on both sides: no hunk.
        assert!(there.hunks.is_empty() && answer.files[5].hunks.is_empty());
        let text = &answer.files[3];
        assert_eq!((text.added_lines, text.removed_lines), (1, 1));
        assert_eq!(text.hunks.len(), 1);
        let hunk = &text.hunks[0];
        assert_eq!(
            (
                hunk.before_start,
                hunk.before_lines,
                hunk.after_start,
                hunk.after_lines
            ),
            (1, 3, 1, 3)
        );
        let lines: Vec<(pv::LineKind, &str)> = hunk
            .lines
            .iter()
            .map(|line| (line.kind.as_known().unwrap(), line.text.as_str()))
            .collect();
        assert_eq!(
            lines,
            [
                (pv::LineKind::LINE_KIND_UNCHANGED, "one"),
                (pv::LineKind::LINE_KIND_REMOVED, "two"),
                (pv::LineKind::LINE_KIND_ADDED, "2"),
                (pv::LineKind::LINE_KIND_UNCHANGED, "three"),
            ]
        );
        // Removed: a side before, none after, and its lines all removed.
        let gone = &answer.files[1];
        assert!(gone.before.as_option().is_some() && gone.after.as_option().is_none());
        assert_eq!(gone.removed_lines, 3);
        // The first parent named, the same files in two pages of three, the second after the
        // third file.
        let whole = answer.files.clone();
        let mut files = Vec::new();
        let mut after = None;
        loop {
            let request = pv::DiffRequest {
                from: Some(ids[0].hash().as_bytes().to_vec()),
                to: ids[1].hash().as_bytes().to_vec(),
                after: after.clone(),
                limit: 3,
                ..Default::default()
            };
            let answer = client.diff(request).await.unwrap().into_owned();
            assert!(answer.files.len() <= 3);
            files.extend(answer.files);
            if !answer.more {
                break;
            }
            after = files.last().map(|file| file.path.clone());
        }
        assert_eq!(files, whole);
        // The root against no changeset: every file added.
        let request = pv::DiffRequest {
            to: ids[0].hash().as_bytes().to_vec(),
            context: Some(0),
            ..Default::default()
        };
        let answer = client.diff(request).await.unwrap().into_owned();
        assert!(answer.from.as_option().is_none());
        assert_eq!(answer.files.len(), 4);
        // A changeset the repository lacks is not found, with the repository's error.
        let request = pv::DiffRequest {
            to: vec![9; 32],
            ..Default::default()
        };
        let error = client.diff(request).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound, "{error:?}");
        assert!(
            error
                .details
                .iter()
                .any(|detail| detail.type_url.ends_with(urd_proto::ERROR_DETAIL))
        );
        server.stop().await;
    });
}

#[test]
fn a_revision_resolves_or_says_why_not() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let client = client(&server);
        let resolve = |revision: &str| {
            let request = pv::ResolveRequest {
                revision: revision.to_owned(),
                ..Default::default()
            };
            let client = client.clone();
            async move { client.resolve(request).await.unwrap().into_owned() }
        };
        let reason = |answer: &pv::ResolveResponse| match &answer.outcome {
            Some(Outcome::Unknown(unknown)) => unknown.reason.as_known().unwrap(),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            reason(&resolve("@").await),
            pv::UnknownReason::UNKNOWN_REASON_NO_HISTORY
        );
        let ids = make(&repo.engine, &history(3, 5)).await;
        match resolve("@~1").await.outcome {
            Some(Outcome::Changeset(id)) => same_id(&id, ids[1]),
            other => panic!("{other:?}"),
        }
        match resolve(&ids[0].to_string()[..8].to_uppercase())
            .await
            .outcome
        {
            Some(Outcome::Changeset(id)) => same_id(&id, ids[0]),
            other => panic!("{other:?}"),
        }
        let past = resolve("@~3").await;
        assert_eq!(reason(&past), pv::UnknownReason::UNKNOWN_REASON_PAST_ROOT);
        match &past.outcome {
            Some(Outcome::Unknown(unknown)) => same_id(unknown.from.as_option().unwrap(), ids[2]),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            reason(&resolve("tag#nope").await),
            pv::UnknownReason::UNKNOWN_REASON_NO_TAG
        );
        assert_eq!(
            reason(&resolve("git#abcd").await),
            pv::UnknownReason::UNKNOWN_REASON_UNKNOWN_SOURCE
        );
        match resolve("@~x").await.outcome {
            Some(Outcome::Invalid(invalid)) => {
                assert_eq!(invalid.position, 2);
                assert_ne!(invalid.expected, "");
            }
            other => panic!("{other:?}"),
        }
        server.stop().await;
    });
}

#[test]
fn a_hunk_inside_a_file_numbers_its_lines_and_gives_each_line_s_bytes_and_newline() {
    use pv::LineKind::{
        LINE_KIND_ADDED as ADDED, LINE_KIND_REMOVED as REMOVED, LINE_KIND_UNCHANGED as UNCHANGED,
    };
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        // Twelve lines, the eighth not UTF-8, the last without a newline; the seventh
        // changes, and the last.
        let lines = |seventh: &[u8], last: &[u8]| {
            let mut bytes = Vec::new();
            for n in 1..=12 {
                match n {
                    7 => bytes.extend_from_slice(seventh),
                    8 => bytes.extend_from_slice(b"\xff\xfe eight"),
                    12 => bytes.extend_from_slice(last),
                    _ => bytes.extend_from_slice(format!("line {n}").as_bytes()),
                }
                if n < 12 {
                    bytes.push(b'\n');
                }
            }
            bytes
        };
        let old = lines(b"seven", b"twelve");
        let new = lines(b"SEVEN", b"TWELVE");
        repo.engine
            .put_contents(vec![old.clone(), new.clone()])
            .await
            .unwrap();
        let root = changeset(&[], [(path("f"), write(&old))].into(), 1);
        let (_, root_id) = encoded(&root);
        let child = changeset(&[root_id], [(path("f"), write(&new))].into(), 2);
        let ids = make(&repo.engine, &[root, child]).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let request = pv::DiffRequest {
            to: ids[1].hash().as_bytes().to_vec(),
            context: Some(1),
            ..Default::default()
        };
        let answer = client(&server).diff(request).await.unwrap().into_owned();
        let file = &answer.files[0];
        // Each side names its contents.
        for (side, bytes) in [(&file.before, &old), (&file.after, &new)] {
            let side = side.as_option().unwrap();
            let content = side.content.as_option().unwrap();
            assert_eq!(
                content.value,
                ContentId::of(bytes).hash().as_bytes().to_vec()
            );
            assert_eq!(side.size, bytes.len() as u64);
        }
        let numbers: Vec<(u32, u32, u32, u32)> = file
            .hunks
            .iter()
            .map(|hunk| {
                (
                    hunk.before_start,
                    hunk.before_lines,
                    hunk.after_start,
                    hunk.after_lines,
                )
            })
            .collect();
        assert_eq!(numbers, [(6, 3, 6, 3), (11, 2, 11, 2)]);
        let lines: Vec<(pv::LineKind, &str, Option<&[u8]>, bool)> = file
            .hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .map(|line| {
                (
                    line.kind.as_known().unwrap(),
                    line.text.as_str(),
                    line.raw.as_deref(),
                    line.no_newline,
                )
            })
            .collect();
        let eighth: &[u8] = b"\xff\xfe eight";
        assert_eq!(
            lines,
            [
                (UNCHANGED, "line 6", None, false),
                (REMOVED, "seven", None, false),
                (ADDED, "SEVEN", None, false),
                (UNCHANGED, "\u{fffd}\u{fffd} eight", Some(eighth), false),
                (UNCHANGED, "line 11", None, false),
                (REMOVED, "twelve", None, true),
                (ADDED, "TWELVE", None, true),
            ]
        );
        server.stop().await;
    });
}

#[test]
fn an_ambiguous_revision_names_what_it_could_be() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let (batch, ids): (Vec<_>, Vec<_>) = (0..1000)
            .map(|n| encoded(&changeset(&[], BTreeMap::new(), n)))
            .unzip();
        repo.engine.put_changesets(batch).await.unwrap();
        // The four digits most ids start with: two of them at least.
        let mut by_digits: BTreeMap<String, Vec<ChangesetId>> = BTreeMap::new();
        for id in &ids {
            let digits = id.to_string()[..4].to_owned();
            by_digits.entry(digits).or_default().push(*id);
        }
        let (digits, mut starting) = by_digits
            .into_iter()
            .max_by_key(|(_, ids)| ids.len())
            .unwrap();
        assert!(starting.len() > 1);
        starting.sort_unstable();
        // Commits of a source, more than ten of whose ids start alike.
        let git = SourceName::new("git").unwrap();
        repo.engine
            .declare_source(&git, urd_types::Hash::from_bytes([1; 32]))
            .await
            .unwrap();
        let commits: Vec<(SourceId, ChangesetId)> = (0..12_u8)
            .map(|n| {
                let mut id = vec![0xab, 0, n];
                id.resize(20, 7);
                (SourceId::new(id).unwrap(), ids[usize::from(n)])
            })
            .collect();
        repo.engine.map_ids(&git, commits.clone()).await.unwrap();
        // A ref and a tag of one name.
        let anywhere = RefRules {
            moves: Moves::Anywhere,
            ..RefRules::default()
        };
        let both = RefName::new("both").unwrap();
        repo.engine
            .make_ref(&both, ids[0], anywhere.clone())
            .await
            .unwrap();
        let tag = Tag {
            changeset: ids[1],
            annotation: None,
        };
        repo.engine.make_tag(&both, tag).await.unwrap();
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let client = client(&server);
        let ambiguous = |revision: String| {
            let client = client.clone();
            async move {
                let request = pv::ResolveRequest {
                    revision,
                    ..Default::default()
                };
                match client.resolve(request).await.unwrap().into_owned().outcome {
                    Some(Outcome::Ambiguous(ambiguous)) => ambiguous,
                    other => panic!("{other:?}"),
                }
            }
        };
        let matched = |ambiguous: &pv::Ambiguous| -> Vec<(ChangesetId, Option<String>)> {
            ambiguous
                .matches
                .iter()
                .map(|found| {
                    let id = found.changeset.as_option().unwrap();
                    let hash = urd_types::Hash::from_bytes(id.value.as_slice().try_into().unwrap());
                    (ChangesetId::from_hash(hash), found.source_id.clone())
                })
                .collect()
        };
        // The digits: the ids they start.
        let answer = ambiguous(digits.clone()).await;
        let first: Vec<_> = starting.iter().map(|id| (*id, None)).collect();
        assert_eq!((matched(&answer), answer.more), (first.clone(), false));
        assert_eq!(answer.forms, Vec::<String>::new());
        // The digits as a name too, once a ref has it: the ref's form, and the ids.
        let named = RefName::new(digits.clone()).unwrap();
        repo.engine
            .make_ref(&named, ids[2], anywhere)
            .await
            .unwrap();
        let answer = ambiguous(digits.clone()).await;
        assert_eq!(answer.forms, [format!("ref#{digits}")]);
        assert_eq!((matched(&answer), answer.more), (first, false));
        // A ref and a tag: their forms alone.
        let answer = ambiguous("both".to_owned()).await;
        assert_eq!(answer.forms, ["ref#both", "tag#both"]);
        assert_eq!((matched(&answer), answer.more), (Vec::new(), false));
        // The commits of a source: the first ten, each with its id in the source, and
        // more.
        let answer = ambiguous("git#ab00".to_owned()).await;
        let first: Vec<_> = commits[..10]
            .iter()
            .map(|(commit, id)| (*id, Some(commit.to_string())))
            .collect();
        assert_eq!((matched(&answer), answer.more), (first, true));
        server.stop().await;
    });
}

// ---------------------------------------------------------------------------------------
// Connect's JSON, by hand.

/// The status and the body of the answer to a Connect call in JSON of `body` to the method
/// `method` of the view of `repo`, by HTTP/1.1 written by hand.
async fn post_json(
    env: &RealEnv,
    port: u16,
    repo: &str,
    method: &str,
    body: &Value,
) -> (u16, Value) {
    let body = body.to_string();
    let head = format!(
        "POST /{repo}/urd.view.v1.View/{method} HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/json\r\nConnect-Protocol-Version: 1\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut stream = env.net().connect("127.0.0.1", port).await.unwrap();
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    let answer = String::from_utf8(answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    assert!(
        head.lines()
            .any(|line| line.eq_ignore_ascii_case("content-type: application/json")),
        "{head}"
    );
    let body = if head
        .lines()
        .any(|line| line.eq_ignore_ascii_case("transfer-encoding: chunked"))
    {
        unchunk(body)
    } else {
        body.to_owned()
    };
    (status, serde_json::from_str(&body).unwrap())
}

/// The body of a chunked HTTP/1.1 answer.
fn unchunk(mut body: &str) -> String {
    let mut out = String::new();
    loop {
        let (size, rest) = body.split_once("\r\n").unwrap();
        let size = usize::from_str_radix(size, 16).unwrap();
        if size == 0 {
            return out;
        }
        out.push_str(&rest[..size]);
        body = &rest[size + 2..];
    }
}

/// The id `id` as Connect's JSON writes bytes: standard base64.
fn base64_id(id: ChangesetId) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(id.hash().as_bytes())
}

#[test]
fn every_method_answers_readable_json_to_a_plain_client() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let text = b"line\n".to_vec();
        repo.engine.put_contents(vec![text.clone()]).await.unwrap();
        let mut root = changeset(&[], [(path("src/main.rs"), write(&text))].into(), 1_500);
        root.message = "First\n\nWith a body: é.".to_owned();
        root.author_time.offset_minutes = -300;
        let ids = make(&repo.engine, &[root]).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let port = server.port;
        let id = base64_id(ids[0]);
        let hex = ids[0].to_string();

        let (status, answer) =
            post_json(&env, port, "mono", "Changesets", &json!({ "ids": [id] })).await;
        assert_eq!(status, 200, "{answer}");
        let changeset = &answer["changesets"][0]["changeset"];
        assert_eq!(changeset["id"]["hex"], hex);
        assert_eq!(changeset["id"]["value"], id);
        assert_eq!(changeset["message"], "First\n\nWith a body: é.");
        assert_eq!(changeset["author"]["name"], "Ada");
        assert_eq!(changeset["author"]["email"], "ada@example.com");
        // 64-bit numbers are strings in Connect's JSON; names are in lower camel case.
        assert_eq!(changeset["author"]["time"]["seconds"], "1");
        assert_eq!(changeset["author"]["time"]["millis"], 500);
        assert_eq!(changeset["author"]["time"]["offsetMinutes"], -300);
        assert_eq!(changeset["committer"]["name"], "Ada");
        assert_eq!(changeset["files"]["added"], "1");
        assert_eq!(changeset["parents"], Value::Null);

        let (status, answer) = post_json(
            &env,
            port,
            "mono",
            "History",
            &json!({ "include": [id], "limit": 10, "path": "src" }),
        )
        .await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["changesets"][0]["id"]["hex"], hex);
        assert_eq!(answer["rest"], Value::Null);

        let (status, answer) = post_json(&env, port, "mono", "Diff", &json!({ "to": id })).await;
        assert_eq!(status, 200, "{answer}");
        let file = &answer["files"][0];
        assert_eq!(file["path"], "src/main.rs");
        assert_eq!(file["change"], "CHANGE_ADDED");
        assert_eq!(file["after"]["kind"], "FILE_KIND_REGULAR");
        assert_eq!(file["after"]["size"], "5");
        assert_eq!(file["addedLines"], 1);
        let hunk = &file["hunks"][0];
        assert_eq!(hunk["afterStart"], 1);
        assert_eq!(hunk["lines"][0]["kind"], "LINE_KIND_ADDED");
        assert_eq!(hunk["lines"][0]["text"], "line");
        assert!(answer["limits"]["files"].is_string());

        let (status, answer) = post_json(
            &env,
            port,
            "mono",
            "Resolve",
            &json!({ "revision": &hex[..10] }),
        )
        .await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["changeset"]["hex"], hex);
        let (status, answer) = post_json(
            &env,
            port,
            "mono",
            "Resolve",
            &json!({ "revision": "nowhere" }),
        )
        .await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["unknown"]["reason"], "UNKNOWN_REASON_NO_NAME");

        // An id that is not one is refused as such; a repository that is not there is not
        // found.
        let (status, answer) = post_json(
            &env,
            port,
            "mono",
            "Changesets",
            &json!({ "ids": ["AAEC"] }),
        )
        .await;
        assert_eq!(status, 400, "{answer}");
        assert_eq!(answer["code"], "invalid_argument");
        let (status, answer) =
            post_json(&env, port, "nowhere", "Changesets", &json!({ "ids": [id] })).await;
        assert_eq!(status, 404, "{answer}");
        assert_eq!(answer["code"], "not_found");
        server.stop().await;
    });
}

#[test]
fn a_view_can_be_fetched_with_get() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let ids = make(&repo.engine, &history(2, 3)).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        // A view has no side effects: a client may ask for it with GET, which caches keep.
        let message = json!({ "revision": "@" }).to_string();
        let message: String = message
            .bytes()
            .map(|byte| match byte {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => char::from(byte).to_string(),
                _ => format!("%{byte:02X}"),
            })
            .collect();
        let head = format!(
            "GET /mono/urd.view.v1.View/Resolve?connect=v1&encoding=json&message={message} \
             HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        );
        let mut stream = env.net().connect("127.0.0.1", server.port).await.unwrap();
        stream.write_all(head.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        let answer = String::from_utf8(answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.contains(&ids[1].to_string()), "{answer}");
        server.stop().await;
    });
}
