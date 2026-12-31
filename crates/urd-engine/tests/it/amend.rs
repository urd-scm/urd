//! A new version of a changeset of a workspace's stack: the head, or one lower with those
//! above rebased onto it, each keeping its change id; refused whole when a file does not
//! settle, with nothing moved; recorded in the workspace's log, so that an undo puts the
//! old head back, and among the versions of each change, with lands.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::expect_used,
    reason = "tests, which panic on a failure"
)]

use crate::common;

use std::collections::BTreeMap;

use common::rules::check_rules;
use common::stores::Gated;
use common::{
    Clock, EPOCH_MILLIS, MemEngine, Repo, changes, changeset, encoded, path, refusal, run, write,
    ws,
};
use proptest::prelude::*;
use urd_engine::state::{Cause, Move};
use urd_engine::{
    About, Amend, AmendMergedFile, AmendRefusal, Amended, Approvals, AttestationKind,
    ChangeVersion, ChangesetRefusal, CommitFiles, Contents, Created, Edit, Engine, Error,
    LandRefusal, LandRequest, RefName, RefRules, Refusal, Region, RepoApi, VersionCause, Workspace,
    WorkspaceName,
};
use urd_meta::MemMeta;
use urd_store::{MemObjects, RegionId};
use urd_types::agent::{Agent, AgentId, Model as AgentModel};
use urd_types::changeset::{Changeset, FileChange, FileKind, Person};
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::tree::Entry;

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// When the amends of these tests happen.
const AMEND_MILLIS: i64 = EPOCH_MILLIS + 86_400_000;

/// A repository whose `main` is at a first changeset of `files`, on the default workspace.
async fn repository(files: &[(&str, &[u8])]) -> (Repo, ChangesetId) {
    let repo = Repo::new().await;
    repo.engine
        .put_contents(files.iter().map(|(_, bytes)| bytes.to_vec()).collect())
        .await
        .unwrap();
    let root = changeset(
        &[],
        changes(files.iter().map(|(name, bytes)| (*name, write(bytes)))),
        EPOCH_MILLIS,
    );
    let (bytes, root_id) = encoded(&root);
    let default = WorkspaceName::default_workspace();
    let version = repo
        .engine
        .workspace(&default)
        .await
        .unwrap()
        .unwrap()
        .version;
    repo.engine
        .create_changesets(&default, vec![bytes], version)
        .await
        .unwrap();
    repo.engine
        .make_ref(&main_ref(), root_id, RefRules::default())
        .await
        .unwrap();
    repo.clock.set(AMEND_MILLIS);
    (repo, root_id)
}

/// The change id of the changeset made at `millis`.
fn change_of(millis: i64) -> ChangeId {
    let mut id = [0; 16];
    id[..8].copy_from_slice(&millis.to_be_bytes());
    ChangeId::from_bytes(id)
}

/// A changeset on `parent` of `files`, at `millis`, with a change id of its own.
fn work(parent: ChangesetId, files: Vec<(&str, FileChange)>, millis: i64) -> Changeset {
    let mut made = changeset(&[parent], changes(files), millis);
    made.message = format!("work at {millis}");
    made.change_id = Some(change_of(millis));
    made
}

/// Makes the workspace `name` at `base` through `api`, with a stack of one changeset for
/// each of `stack`, their contents put: the ids of its changesets, and its version.
async fn stack<A: RepoApi>(
    api: &A,
    name: &str,
    base: ChangesetId,
    stack: Vec<Vec<(&str, &[u8])>>,
    millis: i64,
) -> (Vec<ChangesetId>, u64) {
    let info = api
        .make_workspace(&ws(name), Some(base), None)
        .await
        .unwrap();
    let mut parent = base;
    let mut ids = Vec::new();
    let mut batch = Vec::new();
    for (n, files) in stack.into_iter().enumerate() {
        api.put_contents(files.iter().map(|(_, bytes)| bytes.to_vec()).collect())
            .await
            .unwrap();
        let files = files
            .into_iter()
            .map(|(name, bytes)| (name, write(bytes)))
            .collect();
        let (bytes, id) = encoded(&work(parent, files, millis + i64::try_from(n).unwrap()));
        batch.push(bytes);
        ids.push(id);
        parent = id;
    }
    let created = api
        .create_changesets(&ws(name), batch, info.version)
        .await
        .unwrap();
    (ids, created.version)
}

/// The edit that writes `bytes`, sent inline.
fn put(bytes: &[u8]) -> Edit {
    Edit::Put {
        contents: Contents::Bytes(bytes.to_vec()),
        kind: FileKind::Regular,
    }
}

/// The amend of `target` in the workspace `name` at `expected`, onto `main`.
fn amend(name: &str, expected: u64, target: ChangesetId, edits: Vec<(&str, Edit)>) -> Amend {
    Amend {
        workspace: ws(name),
        expected,
        onto: Some(main_ref()),
        target,
        edits: edits
            .into_iter()
            .map(|(name, edit)| (path(name), edit))
            .collect(),
        message: None,
        committer: None,
        agent: None,
    }
}

/// The changeset `id`, which is known.
async fn read(engine: &MemEngine, id: ChangesetId) -> Changeset {
    engine.changesets(&[id]).await.unwrap().remove(0).unwrap()
}

/// The bytes of the file at `name` in changeset `at`, if a file is there.
async fn file(engine: &MemEngine, at: ChangesetId, name: &str) -> Option<Vec<u8>> {
    match engine.entry(at, &path(name)).await.unwrap() {
        Some(Entry::File { content, .. }) => engine.read_content(content).await.unwrap(),
        _ => None,
    }
}

/// The files at the top of changeset `at`'s tree, by name, with their contents' ids.
async fn top_files(engine: &MemEngine, at: ChangesetId) -> BTreeMap<String, ContentId> {
    let listing = engine.list_dir(at, None, None, 1_000).await.unwrap();
    listing
        .entries
        .into_iter()
        .filter_map(|(name, entry)| match entry {
            Entry::File { content, .. } => Some((name.as_str().to_owned(), content)),
            Entry::Dir { .. } | Entry::Conflict { .. } => None,
        })
        .collect()
}

/// The first-parent chain of `top` down to, not including, `base`, oldest first.
async fn chain(engine: &MemEngine, top: ChangesetId, base: ChangesetId) -> Vec<ChangesetId> {
    let mut ids = Vec::new();
    let mut at = top;
    while at != base {
        ids.push(at);
        at = read(engine, at).await.parents[0];
    }
    ids.reverse();
    ids
}

/// The moves of the workspace `name`, oldest first.
async fn moves(engine: &MemEngine, name: &str) -> Vec<(u64, Move)> {
    engine
        .workspace_moves(&ws(name), 0, 1_000)
        .await
        .unwrap()
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| (entry.version, entry.moved))
        .collect()
}

/// The refusal of an amend, which must be one.
fn amend_refusal(result: Result<Amended, Error>) -> AmendRefusal {
    match refusal(result) {
        Refusal::Amend(why) => *why,
        other => panic!("not a refusal of an amend: {other:?}"),
    }
}

const NINE: &[u8] = b"1\n2\n3\n4\n5\n6\n7\n8\n9\n";

#[test]
fn an_amend_of_the_head_folds_the_edits_in_and_keeps_the_change_id() {
    run(async {
        let (repo, root) = repository(&[("a", b"a\n")]).await;
        let engine = repo.engine.clone().acting_for("carol");
        let (ids, version) = stack(&engine, "w", root, vec![vec![("b", b"b\n")]], 10).await;
        let mut call = amend(
            "w",
            version,
            ids[0],
            vec![("c", put(b"c\n")), ("a", Edit::Delete)],
        );
        call.message = Some("all of it".to_owned());
        let amended = engine.amend(call).await.unwrap();
        assert!(amended.changed());
        assert_eq!(amended.old, ids[0]);
        assert!(amended.rebased.is_empty() && amended.merged.is_empty());
        assert_eq!(amended.workspace.head, Some(amended.new));

        let (old, new) = (
            read(&engine, ids[0]).await,
            read(&engine, amended.new).await,
        );
        assert_eq!(new.change_id, old.change_id);
        assert_eq!(new.parents, old.parents);
        assert_eq!(new.author, old.author);
        assert_eq!(new.author_time, old.author_time);
        assert_eq!(new.message, "all of it");
        assert_eq!(
            new.committer,
            Some(Person {
                name: "carol".to_owned(),
                email: String::new()
            })
        );
        assert_eq!(new.commit_time.unwrap().millis, AMEND_MILLIS);
        assert_eq!(file(&engine, amended.new, "a").await, None);
        assert_eq!(file(&engine, amended.new, "b").await, Some(b"b\n".to_vec()));
        assert_eq!(file(&engine, amended.new, "c").await, Some(b"c\n".to_vec()));

        // One move, from the old head, its cause an amend.
        let log = moves(&engine, "w").await;
        let (last_version, last) = log.last().unwrap();
        assert_eq!(*last_version, amended.workspace.version);
        assert_eq!(last.cause, Cause::Amended);
        assert_eq!(last.before, Some(ids[0]));
        assert_eq!(last.after, Some(amended.new));
        assert_eq!(last.previous, Some(version));
        assert_eq!(last.by.as_deref(), Some("carol"));
        assert_eq!(
            engine.workspace(&ws("w")).await.unwrap(),
            Some(amended.workspace)
        );
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn an_amend_lower_in_the_stack_rebases_those_above_with_their_change_ids() {
    run(async {
        let (repo, root) = repository(&[("a", b"a\n")]).await;
        let engine = &repo.engine;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![
                vec![("b", b"b\n")],
                vec![("c", b"c\n")],
                vec![("d", b"d\n")],
            ],
            10,
        )
        .await;
        let amended = engine
            .amend(amend("w", version, ids[0], vec![("e", put(b"e\n"))]))
            .await
            .unwrap();
        assert_eq!(amended.rebased.len(), 2);
        assert_eq!(
            amended
                .rebased
                .iter()
                .map(|pair| pair.0)
                .collect::<Vec<_>>(),
            ids[1..]
        );
        let top = amended.rebased[1].1;
        assert_eq!(amended.workspace.head, Some(top));
        assert_eq!(
            chain(engine, top, root).await,
            [amended.new, amended.rebased[0].1, top]
        );
        for (old, new) in std::iter::once((ids[0], amended.new)).chain(amended.rebased.clone()) {
            let (old, new) = (read(engine, old).await, read(engine, new).await);
            assert_eq!(new.change_id, old.change_id);
            assert_eq!(new.message, old.message);
            assert_eq!(new.author, old.author);
        }
        assert_eq!(
            top_files(engine, top).await.into_keys().collect::<Vec<_>>(),
            ["a", "b", "c", "d", "e"]
        );
        assert_eq!(file(engine, amended.rebased[0].1, "d").await, None);
        assert_eq!(moves(engine, "w").await.len(), 3);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_file_the_amend_and_one_above_both_change_is_merged_by_the_ladder() {
    run(async {
        let (repo, root) = repository(&[("f", NINE)]).await;
        let engine = &repo.engine;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![
                vec![("f", b"one\n2\n3\n4\n5\n6\n7\n8\n9\n")],
                vec![("g", b"g\n")],
                vec![("f", b"one\n2\n3\n4\n5\n6\n7\n8\nnine\n")],
            ],
            10,
        )
        .await;
        let amended = engine
            .amend(amend(
                "w",
                version,
                ids[0],
                vec![("f", put(b"one\n2\n3\n4\nFIVE\n6\n7\n8\n9\n"))],
            ))
            .await
            .unwrap();
        let top = amended.rebased[1].1;
        assert_eq!(
            amended.merged,
            [AmendMergedFile {
                changeset: top,
                path: path("f"),
                step: None,
            }]
        );
        assert_eq!(
            file(engine, top, "f").await.unwrap(),
            b"one\n2\n3\n4\nFIVE\n6\n7\n8\nnine\n"
        );
        // The changeset between holds the new version's file, as it would have.
        assert_eq!(
            file(engine, amended.rebased[0].1, "f").await.unwrap(),
            b"one\n2\n3\n4\nFIVE\n6\n7\n8\n9\n"
        );
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_file_the_changesets_above_change_and_change_back_takes_the_new_version() {
    run(async {
        let (repo, root) = repository(&[("f", b"a\n")]).await;
        let engine = &repo.engine;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![
                vec![("g", b"g\n")],
                vec![("f", b"b\n")],
                vec![("f", b"a\n")],
            ],
            10,
        )
        .await;
        let amended = engine
            .amend(amend("w", version, ids[0], vec![("f", put(b"c\n"))]))
            .await
            .unwrap();
        // The stack above leaves the file as it found it: the new version's file is taken
        // whole, into the last changeset above that changes it.
        let top = amended.rebased[1].1;
        assert_eq!(
            amended.merged,
            [AmendMergedFile {
                changeset: top,
                path: path("f"),
                step: None,
            }]
        );
        assert_eq!(file(engine, amended.new, "f").await.unwrap(), b"c\n");
        // The changeset between keeps its own file.
        assert_eq!(
            file(engine, amended.rebased[0].1, "f").await.unwrap(),
            b"b\n"
        );
        assert_eq!(file(engine, top, "f").await.unwrap(), b"c\n");
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_file_that_does_not_settle_refuses_the_amend_and_nothing_moves() {
    run(async {
        let (repo, root) = repository(&[("f", NINE)]).await;
        let engine = &repo.engine;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![
                vec![("f", b"one\n2\n3\n4\n5\n6\n7\n8\n9\n")],
                vec![("f", b"one\n2\n3\n4\nfive\n6\n7\n8\n9\n")],
            ],
            10,
        )
        .await;
        let before = repo.dump().await;
        let refused = amend_refusal(
            engine
                .amend(amend(
                    "w",
                    version,
                    ids[0],
                    vec![("f", put(b"one\n2\n3\n4\nFIVE\n6\n7\n8\n9\n"))],
                ))
                .await,
        );
        match refused {
            AmendRefusal::Conflicts { above, conflicts } => {
                assert_eq!(above, ids[1]);
                assert_eq!(conflicts.len(), 1);
                assert_eq!(conflicts[0].path, path("f"));
                assert_eq!(conflicts[0].landed, [ids[1]]);
                assert_ne!(conflicts[0].tried, []);
            }
            other => panic!("not conflicts: {other:?}"),
        }
        // The head, the log, the versions: as they were.
        assert_eq!(repo.dump().await, before);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn of_a_commit_and_an_amend_at_once_one_wins_and_the_other_sees_its_head() {
    run(async {
        let (objects, meta) = (MemObjects::new(), MemMeta::new());
        let setup = Engine::init(Clock::new(), objects.clone(), meta.clone())
            .await
            .unwrap()
            .0;
        setup.put_contents(vec![b"a\n".to_vec()]).await.unwrap();
        let (root_bytes, root) = encoded(&changeset(&[], changes([("a", write(b"a\n"))]), 1));
        setup.put_changesets(vec![root_bytes]).await.unwrap();
        setup
            .make_ref(&main_ref(), root, RefRules::default())
            .await
            .unwrap();
        let (ids, version) = stack(&setup, "w", root, vec![vec![("b", b"b\n")]], 10).await;
        let gated = Gated::new(meta);
        let one = Engine::open(Clock::new(), objects.clone(), gated.clone())
            .await
            .unwrap();
        let other = Engine::open(Clock::new(), objects.clone(), gated.clone())
            .await
            .unwrap();
        let commit = CommitFiles {
            workspace: ws("w"),
            expected: version,
            edits: [(path("c"), put(b"c\n"))].into(),
            message: "c".to_owned(),
            author: None,
            base: None,
            land: None,
            agent: None,
        };
        let (committed, amended) = tokio::join!(
            one.commit_files(commit),
            other.amend(amend("w", version, ids[0], vec![("d", put(b"d\n"))]))
        );
        let (won, lost) = match (committed, amended) {
            (Ok(won), Err(lost)) => (
                Workspace {
                    head: Some(won.head),
                    version: won.version,
                },
                lost,
            ),
            (Err(lost), Ok(won)) => (won.workspace, lost),
            other => panic!("not one winner: {other:?}"),
        };
        match lost {
            Error::Moved { now } => assert_eq!(now, Some(won)),
            other => panic!("not a lost race: {other:?}"),
        }
        assert_eq!(one.workspace(&ws("w")).await.unwrap(), Some(won));
        check_rules(&objects, &gated.inner).await.unwrap();
    });
}

#[test]
fn what_the_ref_holds_is_not_amended() {
    run(async {
        let (repo, root) = repository(&[("a", b"a\n")]).await;
        let engine = &repo.engine;
        let (ids, version) = stack(engine, "w", root, vec![vec![("b", b"b\n")]], 10).await;
        let (others, _) = stack(engine, "x", root, vec![vec![("c", b"c\n")]], 20).await;
        for target in [root, others[0]] {
            assert_eq!(
                amend_refusal(
                    engine
                        .amend(amend("w", version, target, vec![("e", put(b"e\n"))]))
                        .await
                ),
                AmendRefusal::NotInStack { changeset: target }
            );
        }
        // Once landed, the stack's changeset is the ref's.
        let landed = engine
            .land(LandRequest {
                workspace: ws("w"),
                expected: version,
                onto: main_ref(),
                squash: false,
                message: None,
                agent: None,
            })
            .await
            .unwrap();
        assert_eq!(
            amend_refusal(
                engine
                    .amend(amend(
                        "w",
                        landed.workspace.version,
                        ids[0],
                        vec![("e", put(b"e\n"))]
                    ))
                    .await
            ),
            AmendRefusal::NotInStack { changeset: ids[0] }
        );
        // A ref that is not there.
        let mut call = amend("w", landed.workspace.version, ids[0], vec![]);
        call.onto = Some(RefName::new("nowhere").unwrap());
        assert!(matches!(
            engine.amend(call).await,
            Err(Error::RefMoved { now: None })
        ));
    });
}

#[test]
fn an_amend_that_changes_nothing_moves_nothing() {
    run(async {
        let (repo, root) = repository(&[("a", b"a\n")]).await;
        let engine = &repo.engine;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![vec![("b", b"b\n")], vec![("c", b"c\n")]],
            10,
        )
        .await;
        let before = repo.dump().await;
        let same_message = read(engine, ids[0]).await.message;
        for (edits, message) in [
            (vec![], None),
            (vec![("b", put(b"b\n"))], None),
            (vec![("a", put(b"a\n"))], Some(same_message)),
        ] {
            let mut call = amend("w", version, ids[0], edits);
            call.message = message;
            let amended = engine.amend(call).await.unwrap();
            assert!(!amended.changed());
            assert_eq!(amended.new, ids[0]);
            assert_eq!(
                amended.workspace,
                Workspace {
                    head: Some(ids[1]),
                    version
                }
            );
        }
        assert_eq!(repo.dump().await, before);
        // At another version, the race is lost all the same.
        assert!(matches!(
            engine.amend(amend("w", version + 1, ids[0], vec![])).await,
            Err(Error::Moved { .. })
        ));
    });
}

#[test]
fn an_undo_after_an_amend_puts_the_old_head_back_and_says_so() {
    run(async {
        let (repo, root) = repository(&[("a", b"a\n")]).await;
        let engine = &repo.engine;
        let (ids, version) = stack(engine, "w", root, vec![vec![("b", b"b\n")]], 10).await;
        let amended = engine
            .amend(amend("w", version, ids[0], vec![("c", put(b"c\n"))]))
            .await
            .unwrap();
        let undone = engine
            .restore_workspace(&ws("w"), version, amended.workspace.version)
            .await
            .unwrap();
        assert_eq!(undone.head, Some(ids[0]));
        // The log says the amend, then its undo.
        let log = moves(engine, "w").await;
        let causes: Vec<Cause> = log
            .iter()
            .rev()
            .take(2)
            .map(|(_, moved)| moved.cause)
            .collect();
        assert_eq!(causes, [Cause::Undone { version }, Cause::Amended]);
        assert_eq!(log[log.len() - 2].1.before, Some(ids[0]));
        assert_eq!(log[log.len() - 2].1.after, Some(amended.new));
        // A restore of an older version than the one before is a restore.
        let first = log[0].0;
        engine
            .restore_workspace(&ws("w"), first, undone.version)
            .await
            .unwrap();
        let log = moves(engine, "w").await;
        assert_eq!(
            log.last().unwrap().1.cause,
            Cause::Restored { version: first }
        );
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn the_versions_of_a_change_list_its_commit_amends_and_land_in_order() {
    run(async {
        let (repo, root) = repository(&[("a", b"a\n")]).await;
        let engine = repo.engine.clone().acting_for("carol");
        let (ids, version) = stack(&engine, "w", root, vec![vec![("b", b"b\n")]], 10).await;
        let change = change_of(10);
        assert_eq!(
            engine
                .change_versions(change, None, 10)
                .await
                .unwrap()
                .versions,
            []
        );
        let first = engine
            .amend(amend("w", version, ids[0], vec![("c", put(b"c\n"))]))
            .await
            .unwrap();
        repo.clock.set(AMEND_MILLIS + 1);
        let mut call = amend("w", first.workspace.version, first.new, vec![]);
        call.message = Some("better words".to_owned());
        let second = engine.amend(call).await.unwrap();
        // Something else landed meanwhile: the land rebases.
        repo.clock.set(AMEND_MILLIS + 2);
        let main = engine.reference(&main_ref()).await.unwrap().unwrap();
        repo.engine
            .put_contents(vec![b"z\n".to_vec()])
            .await
            .unwrap();
        let (bytes, elsewhere) = encoded(&work(root, vec![("z", write(b"z\n"))], 30));
        engine.put_changesets(vec![bytes]).await.unwrap();
        engine
            .move_ref(&main_ref(), elsewhere, main.version)
            .await
            .unwrap();
        let landed = engine
            .land(LandRequest {
                workspace: ws("w"),
                expected: second.workspace.version,
                onto: main_ref(),
                squash: false,
                message: None,
                agent: None,
            })
            .await
            .unwrap();
        let landed_as = landed.landed[0].1;
        assert_eq!(landed.landed, [(second.new, landed_as)]);

        let page = engine.change_versions(change, None, 10).await.unwrap();
        assert!(!page.more);
        let shown: Vec<_> = page
            .versions
            .iter()
            .map(|version| (version.cause, version.changeset, version.from))
            .collect();
        assert_eq!(
            shown,
            [
                (VersionCause::Commit, ids[0], None),
                (VersionCause::Amend, first.new, Some(ids[0])),
                (VersionCause::Amend, second.new, Some(first.new)),
                (VersionCause::Land, landed_as, Some(second.new)),
            ]
        );
        assert_eq!(page.versions[0].millis, 10);
        assert_eq!(page.versions[0].by, None);
        assert_eq!(page.versions[1].millis, AMEND_MILLIS);
        assert_eq!(page.versions[2].millis, AMEND_MILLIS + 1);
        assert_eq!(page.versions[3].millis, AMEND_MILLIS + 2);
        assert!(
            page.versions[1..]
                .iter()
                .all(|version| version.by.as_deref() == Some("carol"))
        );
        // In pages, each after the last version's revision.
        let one = engine.change_versions(change, None, 2).await.unwrap();
        assert_eq!(one.versions, page.versions[..2]);
        assert!(one.more);
        let two = engine
            .change_versions(change, Some(one.versions[1].revision), 2)
            .await
            .unwrap();
        assert_eq!(two.versions, page.versions[2..]);
        assert!(!two.more);
        // What the changeset landed as, recorded with the land.
        let state = check_rules(&repo.objects, &repo.meta).await.unwrap();
        assert_eq!(state.landed[&second.new], landed_as);
        assert!(matches!(
            engine.change_versions(change, None, 0).await,
            Err(Error::Refused(Refusal::ZeroLimit))
        ));
    });
}

#[test]
fn a_changeset_rebased_by_an_amend_below_records_its_version() {
    run(async {
        let (repo, root) = repository(&[("a", b"a\n")]).await;
        let engine = &repo.engine;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![vec![("b", b"b\n")], vec![("c", b"c\n")]],
            10,
        )
        .await;
        let amended = engine
            .amend(amend("w", version, ids[0], vec![("d", put(b"d\n"))]))
            .await
            .unwrap();
        let page = engine
            .change_versions(change_of(11), None, 10)
            .await
            .unwrap();
        let rebased = amended.rebased[0].1;
        assert_eq!(
            page.versions,
            [
                ChangeVersion {
                    changeset: ids[1],
                    cause: VersionCause::Commit,
                    from: None,
                    millis: 11,
                    by: None,
                    revision: 0,
                },
                ChangeVersion {
                    changeset: rebased,
                    cause: VersionCause::Rebase,
                    from: Some(ids[1]),
                    millis: AMEND_MILLIS,
                    by: None,
                    revision: amended.workspace.version,
                },
            ]
        );
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

/// The rule of one approval of every changeset, of the kind `approval`.
fn one_approval() -> RefRules {
    RefRules {
        approvals: Some(Box::new(Approvals {
            count: 1,
            kind: AttestationKind::new("approval").unwrap(),
            paths: Vec::new(),
            approvers: Vec::new(),
            refuse_self: false,
            by: Vec::new(),
            counting: urd_engine::Counting::PerIdentity,
        })),
        ..RefRules::default()
    }
}

#[test]
fn an_amend_of_the_message_keeps_the_approvals_and_one_of_the_contents_does_not() {
    run(async {
        let (repo, root) = repository(&[("a", b"a\n")]).await;
        let main = repo.engine.reference(&main_ref()).await.unwrap().unwrap();
        repo.engine
            .clone()
            .acting_for("root")
            .set_ref_rules(&main_ref(), one_approval(), main.version)
            .await
            .unwrap();
        let carol = repo.engine.clone().acting_for("carol");
        let (ids, version) = stack(&carol, "w", root, vec![vec![("b", b"b\n")]], 10).await;
        repo.engine
            .clone()
            .acting_for("bob")
            .attest(
                ids[0],
                About::Change,
                &AttestationKind::new("approval").unwrap(),
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let mut call = amend("w", version, ids[0], vec![]);
        call.message = Some("clearer".to_owned());
        let worded = carol.amend(call).await.unwrap();
        assert!(worded.changed());
        // Amended again, with other contents: the approval is gone.
        let changed = carol
            .amend(amend(
                "w",
                worded.workspace.version,
                worded.new,
                vec![("b", put(b"bb\n"))],
            ))
            .await
            .unwrap();
        let landing = |expected| LandRequest {
            workspace: ws("w"),
            expected,
            onto: main_ref(),
            squash: false,
            message: None,
            agent: None,
        };
        match carol.land(landing(changed.workspace.version)).await {
            Err(Error::Refused(Refusal::Land(why))) => match *why {
                LandRefusal::Unapproved { changesets, .. } => {
                    assert_eq!(
                        changesets
                            .iter()
                            .map(|one| (one.id, one.approvals))
                            .collect::<Vec<_>>(),
                        [(changed.new, 0)]
                    );
                }
                other => panic!("not unapproved: {other:?}"),
            },
            other => panic!("not refused: {other:?}"),
        }
        // Back to the version with new words alone: the same changes, so the approval holds,
        // and it lands.
        let back = carol
            .restore_workspace(
                &ws("w"),
                worded.workspace.version,
                changed.workspace.version,
            )
            .await
            .unwrap();
        let landed = carol.land(landing(back.version)).await.unwrap();
        assert_eq!(landed.landed, [(worded.new, worded.new)]);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn an_amend_needs_to_write_every_path_it_changes_and_rebases() {
    run(async {
        let repo = Repo::new().await;
        let secret =
            Region::new(RegionId::new("secret").unwrap(), path("secret")).writing(["grace"]);
        repo.engine.set_region(&secret).await.unwrap();
        repo.engine
            .put_contents(vec![b"a\n".to_vec()])
            .await
            .unwrap();
        let (root_bytes, root) = encoded(&changeset(&[], changes([("a", write(b"a\n"))]), 1));
        repo.engine.put_changesets(vec![root_bytes]).await.unwrap();
        repo.engine
            .make_ref(&main_ref(), root, RefRules::default())
            .await
            .unwrap();
        let bob = repo.engine.clone().checked_for("bob");
        let (ids, version) = stack(&bob, "w", root, vec![vec![("b", b"b\n")]], 10).await;
        match refusal(
            bob.amend(amend("w", version, ids[0], vec![("secret/x", put(b"x\n"))]))
                .await,
        ) {
            Refusal::Changeset { why, .. } => assert!(matches!(
                *why,
                ChangesetRefusal::NotWriter { ref path, .. } if path.as_str() == "secret/x"
            )),
            other => panic!("not a refusal of a path: {other:?}"),
        }
        // A changeset above that grace wrote into the region: bob can't rebase it.
        let grace = repo.engine.clone().checked_for("grace");
        let regions = grace.regions().await.unwrap();
        grace
            .put_contents_in(
                &regions.namespace_of(&path("secret/k")),
                vec![b"k\n".to_vec()],
            )
            .await
            .unwrap();
        let (bytes, above) = encoded(&work(ids[0], vec![("secret/k", write(b"k\n"))], 20));
        let moved = grace
            .create_changesets(&ws("w"), vec![bytes], version)
            .await
            .unwrap();
        assert_eq!(moved.head, above);
        match refusal(
            bob.amend(amend("w", moved.version, ids[0], vec![("c", put(b"c\n"))]))
                .await,
        ) {
            Refusal::Changeset { id, why, .. } => {
                assert_eq!(id, above);
                assert!(matches!(*why, ChangesetRefusal::NotWriter { .. }));
            }
            other => panic!("not a refusal of a path: {other:?}"),
        }
        // grace writes both, and amends.
        let amended = grace
            .amend(amend("w", moved.version, ids[0], vec![("c", put(b"c\n"))]))
            .await
            .unwrap();
        assert_eq!(amended.rebased[0].0, above);
    });
}

/// The files of the model: a flat pool, so that no path is a directory of another.
const POOL: [&str; 6] = ["f0", "f1", "f2", "f3", "f4", "f5"];

/// A stack, as the model draws it: for each changeset, the files it writes, each with a
/// number that names its unique contents, or none for a deletion.
type Drawn = Vec<BTreeMap<usize, Option<u32>>>;

/// An amend, as the model draws it: the depth of its changeset, counted from the stack's
/// oldest and cut to its length, and its edits.
type DrawnAmend = (usize, BTreeMap<usize, Option<u32>>);

fn drawn_files() -> impl Strategy<Value = BTreeMap<usize, Option<u32>>> {
    prop::collection::btree_map(
        0..POOL.len(),
        prop::option::weighted(0.8, 0..1_000_u32),
        1..3,
    )
}

/// The bytes of the contents numbered `n`, drawn at step `step`: unique to both.
fn drawn_bytes(step: usize, n: u32) -> Vec<u8> {
    format!("{step}:{n}\n").into_bytes()
}

/// The tree a model holds: each file of the pool there, with its bytes.
type Model = BTreeMap<usize, Vec<u8>>;

/// The model `tree` after `files`, drawn at `step`, as far as it can: a deletion of a file
/// that is not there is left out. What the changeset writes, as edits the engine takes.
fn applied(tree: &mut Model, files: &BTreeMap<usize, Option<u32>>, step: usize) -> Model {
    let mut written = BTreeMap::new();
    for (&file, &what) in files {
        match what {
            Some(n) => {
                let bytes = drawn_bytes(step, n);
                tree.insert(file, bytes.clone());
                written.insert(file, bytes);
            }
            None => {
                tree.remove(&file);
            }
        }
    }
    written
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// Random stacks, amended at random depths with random edits: the stack's trees are
    /// those of applying the edits in order, every change id is kept, the workspace moves
    /// once for each amend; and an edit of a file a changeset above changes too, which no
    /// merge settles (each file one line) unless the stack leaves that file as it found
    /// it, refuses the amend with nothing moved.
    #[test]
    fn amends_give_the_trees_of_the_edits_applied_in_order(
        drawn in prop::collection::vec(drawn_files(), 1..=10),
        amends in prop::collection::vec((0..10_usize, drawn_files()), 1..=4),
    ) {
        run(model(drawn, amends));
    }
}

/// The smallest case the model test once failed on: a second amend of a file that the
/// merge of the first wrote into a changeset above, which the model refused.
#[test]
fn an_amend_again_of_a_file_the_merge_before_wrote_above_settles() {
    let drawn: Drawn = [
        &[(0, None)][..],
        &[(1, None)],
        &[(1, None)],
        &[(0, None)],
        &[(0, Some(0))],
        &[(0, None)],
        &[(1, None)],
    ]
    .iter()
    .map(|files| files.iter().copied().collect())
    .collect();
    let amends = vec![
        (7, BTreeMap::from([(0, Some(0))])),
        (7, BTreeMap::from([(0, Some(0))])),
    ];
    run(model(drawn, amends));
}

/// The smallest case the model test once failed on: an amend deletes a file its changeset
/// added on a parent that has none, so that the changeset no longer changes the file; an
/// amend lower in the stack then settles the file into the last changeset that still
/// changes it, below that one, which the model put in that one.
#[test]
fn a_merge_lands_below_a_changeset_an_amend_took_the_file_out_of() {
    let drawn: Drawn = [
        &[(2, Some(687))][..],
        &[(2, Some(559))],
        &[(0, Some(401)), (3, Some(966))],
        &[(5, None)],
        &[(2, Some(987))],
        &[(0, None), (2, Some(754))],
        &[(0, Some(259)), (4, Some(790))],
        &[(4, Some(830))],
        &[(4, Some(866))],
        &[(5, None)],
    ]
    .iter()
    .map(|files| files.iter().copied().collect())
    .collect();
    let amends = vec![
        (6, BTreeMap::from([(0, None)])),
        (9, BTreeMap::from([(3, Some(181))])),
        (1, BTreeMap::from([(0, Some(606))])),
    ];
    run(model(drawn, amends));
}

/// The files of the model after the changesets that did `does`, in order.
fn folded(does: &[BTreeMap<usize, Option<Vec<u8>>>]) -> Model {
    let mut tree = Model::new();
    for (&file, what) in does.iter().flatten() {
        match what {
            Some(bytes) => {
                tree.insert(file, bytes.clone());
            }
            None => {
                tree.remove(&file);
            }
        }
    }
    tree
}

/// The model test: see [`amends_give_the_trees_of_the_edits_applied_in_order`].
async fn model(drawn: Drawn, amends: Vec<DrawnAmend>) {
    let (repo, root) = repository(&[]).await;
    let engine = &repo.engine;
    let (mut does, created) = stacked(engine, root, &drawn).await;
    let mut version = created.version;
    let mut head = created.head;
    let change_ids: Vec<_> = (0..drawn.len())
        .map(|step| Some(change_of(100 + i64::try_from(step).unwrap())))
        .collect();

    for (n, (depth, edits)) in amends.into_iter().enumerate() {
        let depth = depth % does.len();
        let ids = chain(engine, head, root).await;
        // The tree of the changeset amended, as the model has it.
        let at = folded(&does[..=depth]);
        let step = 1_000 + n;
        let mut call_edits = Vec::new();
        let mut edited = BTreeMap::new();
        for (&file, &what) in &edits {
            match what {
                Some(k) => {
                    let bytes = drawn_bytes(step, k);
                    call_edits.push((POOL[file], put(&bytes)));
                    edited.insert(file, Some(bytes));
                }
                None if at.contains_key(&file) => {
                    call_edits.push((POOL[file], Edit::Delete));
                    edited.insert(file, None);
                }
                None => {}
            }
        }
        // A file the edit changes and a changeset above changes too: no merge settles it,
        // each file being one line, unique; but for one the stack's top has as the
        // changeset amended has it, which the stack does not change in the end (none on
        // both, or the same file, which the merge of an amend before wrote above): the
        // edit's file is taken whole, into the last changeset above that changes it. A
        // deletion there still conflicts, as one side deleting a file the other changes
        // does.
        let top = folded(&does);
        let mut conflicts = false;
        let mut settled = Vec::new();
        for (&file, what) in &edited {
            let Some(last) = (depth + 1..does.len())
                .rev()
                .find(|&k| does[k].contains_key(&file))
            else {
                continue;
            };
            match what {
                Some(bytes) if at.get(&file) == top.get(&file) => {
                    settled.push((last, file, bytes.clone()));
                }
                _ => conflicts = true,
            }
        }
        let before = repo.dump().await;
        let result = engine
            .amend(amend("w", version, ids[depth], call_edits))
            .await;
        if conflicts {
            assert!(
                matches!(&result, Err(Error::Refused(Refusal::Amend(why)))
                    if matches!(**why, AmendRefusal::Conflicts { .. })),
                "{result:?}"
            );
            assert_eq!(repo.dump().await, before);
            continue;
        }
        let amended = result.unwrap();
        if edited.is_empty() {
            assert!(!amended.changed());
            continue;
        }
        recorded(&mut does, depth, edited, settled);
        let log = moves(engine, "w").await;
        assert_eq!(log.last().unwrap().1.previous, Some(version));
        assert_eq!(log.last().unwrap().1.cause, Cause::Amended);
        version = amended.workspace.version;
        head = amended.workspace.head.unwrap();
        // Each changeset's tree is that of the model, and keeps its change id.
        let ids = chain(engine, head, root).await;
        assert_eq!(ids.len(), does.len());
        for (index, id) in ids.iter().enumerate() {
            let expected: BTreeMap<String, ContentId> = folded(&does[..=index])
                .iter()
                .map(|(&file, bytes)| (POOL[file].to_owned(), ContentId::of(bytes)))
                .collect();
            assert_eq!(top_files(engine, *id).await, expected, "changeset {index}");
            assert_eq!(read(engine, *id).await.change_id, change_ids[index]);
        }
    }
    check_rules(&repo.objects, &repo.meta).await.unwrap();
}

/// Records in `does` an amend of the changeset at `depth`: each edit of `edited`, but one that
/// leaves its file as the changeset's parent has it (a file the changeset added, deleted
/// again) takes the file out of what the changeset changes, as the new version an amend
/// makes holds no change there; and each file `settled` into the last changeset above that
/// changes it.
fn recorded(
    does: &mut [BTreeMap<usize, Option<Vec<u8>>>],
    depth: usize,
    edited: BTreeMap<usize, Option<Vec<u8>>>,
    settled: Vec<(usize, usize, Vec<u8>)>,
) {
    let parent = folded(&does[..depth]);
    for (file, what) in edited {
        if parent.get(&file) == what.as_ref() {
            does[depth].remove(&file);
        } else {
            does[depth].insert(file, what);
        }
    }
    for (last, file, bytes) in settled {
        does[last].insert(file, Some(bytes));
    }
}

/// Makes the stack `drawn` draws on `root`, in a new workspace `w`: what each changeset does
/// to the files, written or deleted when there, and the workspace after.
async fn stacked(
    engine: &MemEngine,
    root: ChangesetId,
    drawn: &Drawn,
) -> (Vec<BTreeMap<usize, Option<Vec<u8>>>>, Created) {
    let mut does: Vec<BTreeMap<usize, Option<Vec<u8>>>> = Vec::new();
    let mut tree = Model::new();
    let info = engine
        .make_workspace(&ws("w"), Some(root), None)
        .await
        .unwrap();
    let mut batch = Vec::new();
    let mut parent = root;
    for (step, files) in drawn.iter().enumerate() {
        let before = tree.clone();
        let written = applied(&mut tree, files, step);
        engine
            .put_contents(written.values().cloned().collect())
            .await
            .unwrap();
        let mut one = BTreeMap::new();
        let mut changes = Vec::new();
        for (&file, what) in files {
            match what {
                Some(_) => {
                    one.insert(file, Some(written[&file].clone()));
                    changes.push((POOL[file], write(&written[&file])));
                }
                None if before.contains_key(&file) => {
                    one.insert(file, None);
                    changes.push((POOL[file], FileChange::Delete));
                }
                None => {}
            }
        }
        does.push(one);
        let (bytes, id) = encoded(&work(parent, changes, 100 + i64::try_from(step).unwrap()));
        batch.push(bytes);
        parent = id;
    }
    let created = engine
        .create_changesets(&ws("w"), batch, info.version)
        .await
        .unwrap();
    (does, created)
}

#[test]
fn an_amend_by_an_agent_takes_its_provenance_and_one_without_keeps_the_changesets() {
    run(async {
        let (repo, root) = repository(&[("a", b"a\n")]).await;
        let engine = repo.engine.clone().acting_for("carol");
        let (ids, version) = stack(
            &engine,
            "w",
            root,
            vec![vec![("b", b"b\n")], vec![("c", b"c\n")]],
            10,
        )
        .await;
        let helper = Agent {
            model: AgentModel::new("acme,large,2.1").unwrap(),
            id: Some(AgentId::new("7f3a").unwrap()),
            program: None,
        };
        // The lower one, amended by an agent: its new version names it; the one above,
        // rebased, keeps its own (none).
        let mut call = amend("w", version, ids[0], vec![("b", put(b"b2\n"))]);
        call.agent = Some(Box::new(helper.clone()));
        let amended = engine.amend(call).await.unwrap();
        let new = read(&engine, amended.new).await;
        assert_eq!(new.provenance, Some(helper.provenance()));
        let above = read(&engine, amended.workspace.head.unwrap()).await;
        assert_eq!(above.provenance, None);

        // Amended again by the person, with no agent: the agent's provenance stays.
        let call = amend(
            "w",
            amended.workspace.version,
            amended.new,
            vec![("b", put(b"b3\n"))],
        );
        let again = engine.amend(call).await.unwrap();
        let newer = read(&engine, again.new).await;
        assert_eq!(newer.provenance, Some(helper.provenance()));
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}
