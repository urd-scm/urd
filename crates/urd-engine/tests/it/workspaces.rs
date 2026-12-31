//! Workspaces: made by a user at a changeset, listed (all, or one owner's, in pages), read
//! with their logs, put back to a version of their logs, and deleted; each refusal with its
//! exact error. The moves of a name read after a version, oldest first, across its deletions
//! and makings again; each move told once, after its transaction, to what the engine was
//! given to tell, by every way a workspace moves. Then random sequences of commits, undos and
//! restores against a model: the head and the log always match it, an undo of an undo gives
//! the head back, and the moves told are the log's.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use common::rules::check_rules;
use common::{EPOCH_MILLIS, MemEngine, Repo, changeset, default_ws, encoded, run, ws};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};
use urd_engine::state::{Cause, Move};
use urd_engine::{
    Error, LandRequest, LogEntry, MAX_PAGE, MovesPage, RefName, RefRules, Refusal, RepoApi,
    Workspace, WorkspaceInfo, WorkspaceName,
};
use urd_types::id::ChangesetId;

/// The moves an engine told, in the order it told them, by workspace.
type Told = Arc<Mutex<Vec<(WorkspaceName, LogEntry)>>>;

/// `engine`, telling each move of a workspace to the list it gives back.
fn telling(engine: MemEngine) -> (MemEngine, Told) {
    let told = Told::default();
    let kept = Arc::clone(&told);
    let engine = engine.on_workspace_move(move |name: &WorkspaceName, entry: &LogEntry| {
        kept.lock().unwrap().push((name.clone(), entry.clone()));
    });
    (engine, told)
}

/// Every move of the name `name` after `after`, oldest first, read in pages of `limit`.
async fn moves_after(
    engine: &MemEngine,
    name: &WorkspaceName,
    after: u64,
    limit: usize,
) -> Vec<LogEntry> {
    let mut entries = Vec::new();
    let mut after = after;
    loop {
        let page = engine
            .workspace_moves(name, after, limit)
            .await
            .unwrap()
            .unwrap();
        assert!(page.entries.len() <= limit);
        entries.extend(page.entries.iter().cloned());
        match page.entries.last() {
            Some(last) if page.more => after = last.version,
            _ => {
                assert!(!page.more, "more, with no entry");
                return entries;
            }
        }
    }
}

/// A line of `count` changesets on `on`, made known; their ids, oldest first.
async fn line(engine: &MemEngine, on: Option<ChangesetId>, count: usize) -> Vec<ChangesetId> {
    let mut ids = Vec::new();
    let mut parent = on;
    for n in 0..count {
        let made = changeset(
            &parent.into_iter().collect::<Vec<_>>(),
            BTreeMap::new(),
            EPOCH_MILLIS + i64::try_from(n).unwrap(),
        );
        let (bytes, id) = encoded(&made);
        engine.put_changesets(vec![bytes]).await.unwrap();
        ids.push(id);
        parent = Some(id);
    }
    ids
}

/// Commits one empty changeset on the head of `name`, at `version`, as `engine` acts.
async fn commit(
    engine: &MemEngine,
    name: &WorkspaceName,
    head: Option<ChangesetId>,
    version: u64,
) -> (ChangesetId, u64) {
    let made = changeset(
        &head.into_iter().collect::<Vec<_>>(),
        BTreeMap::new(),
        EPOCH_MILLIS,
    );
    let mut made = made;
    made.message = format!("on {version}");
    let (bytes, id) = encoded(&made);
    let created = engine
        .create_changesets(name, vec![bytes], version)
        .await
        .unwrap();
    assert_eq!(created.head, id);
    (id, created.version)
}

/// The whole log of `name`, newest first.
async fn whole_log(engine: &MemEngine, name: &WorkspaceName) -> Vec<LogEntry> {
    let mut entries = Vec::new();
    let mut before = None;
    loop {
        let page = engine.workspace_log(name, before, 3).await.unwrap();
        entries.extend(page.entries.iter().cloned());
        if !page.more {
            return entries;
        }
        before = page.entries.last().map(|entry| entry.version);
    }
}

/// The lost race in `result`: the workspace as it is, if it is there.
fn lost<T: std::fmt::Debug>(result: Result<T, Error>) -> Option<Workspace> {
    match result {
        Err(Error::Moved { now }) => now,
        other => panic!("not a lost race: {other:?}"),
    }
}

fn refusal<T: std::fmt::Debug>(result: Result<T, Error>) -> Refusal {
    match result {
        Err(Error::Refused(refusal)) => refusal,
        other => panic!("not a refusal: {other:?}"),
    }
}

#[test]
fn a_workspace_is_made_by_its_owner_at_a_changeset_with_its_log() {
    run(async {
        let repo = Repo::new().await;
        let ids = line(&repo.engine, None, 2).await;
        let ada = repo.engine.clone().acting_for("ada");
        assert_eq!(ada.actor(), Some("ada"));
        assert_eq!(ada.caller().await.unwrap(), Some("ada".to_owned()));
        assert_eq!(repo.engine.caller().await.unwrap(), None);

        repo.clock.set(EPOCH_MILLIS + 5);
        let made = ada
            .make_workspace(&ws("work"), Some(ids[1]), None)
            .await
            .unwrap();
        assert_eq!(
            made,
            WorkspaceInfo {
                head: Some(ids[1]),
                version: made.version,
                owner: Some("ada".to_owned()),
                base: Some(ids[1]),
                made: Some(EPOCH_MILLIS + 5),
                moved: Some(EPOCH_MILLIS + 5),
                onto: None,
                bubble: made.bubble,
                expires: None,
                bytes: None,
            }
        );
        assert_eq!(
            ada.workspace_info(&ws("work")).await.unwrap(),
            Some(made.clone())
        );
        assert_eq!(
            repo.engine.workspace(&ws("work")).await.unwrap(),
            Some(made.workspace())
        );
        let log = whole_log(&repo.engine, &ws("work")).await;
        assert_eq!(
            log,
            [LogEntry {
                version: made.version,
                moved: Move {
                    before: None,
                    after: Some(ids[1]),
                    millis: EPOCH_MILLIS + 5,
                    cause: Cause::Made,
                    by: Some("ada".to_owned()),
                    previous: None,
                },
            }]
        );

        // Made again, by anyone: refused, naming the owner; nothing changes.
        let bob = repo.engine.clone().acting_for("bob");
        assert_eq!(
            refusal(bob.make_workspace(&ws("work"), None, None).await),
            Refusal::WorkspaceExists {
                name: ws("work"),
                owner: Some("ada".to_owned()),
            }
        );
        assert_eq!(
            refusal(bob.make_workspace(&default_ws(), None, None).await),
            Refusal::WorkspaceExists {
                name: default_ws(),
                owner: None,
            }
        );
        // At a changeset no one made: refused.
        let stranger = ChangesetId::from_hash(urd_types::Hash::from_bytes([7; 32]));
        assert_eq!(
            refusal(ada.make_workspace(&ws("other"), Some(stranger), None).await),
            Refusal::UnknownChangeset(stranger)
        );
        // With no history, and by an engine that acts for no one: no owner.
        let empty = repo
            .engine
            .make_workspace(&ws("empty"), None, None)
            .await
            .unwrap();
        assert_eq!((empty.head, empty.owner), (None, None));
        // An owner too long to note.
        let too_long = repo.engine.clone().acting_for("x".repeat(256));
        assert_eq!(
            refusal(too_long.make_workspace(&ws("long"), None, None).await),
            Refusal::OwnerTooLong { len: 256, max: 255 }
        );
        assert_eq!(repo.engine.workspace_info(&ws("long")).await.unwrap(), None);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_creation_that_makes_a_workspace_gives_it_its_actor_and_the_base_it_grew_on() {
    run(async {
        let repo = Repo::new().await;
        let ids = line(&repo.engine, None, 1).await;
        let ada = repo.engine.clone().acting_for("ada");
        let (head, version) = commit(&ada, &ws("grown"), Some(ids[0]), 0).await;
        let info = ada.workspace_info(&ws("grown")).await.unwrap().unwrap();
        assert_eq!(info.head, Some(head));
        assert_eq!(info.version, version);
        assert_eq!(info.owner.as_deref(), Some("ada"));
        assert_eq!(info.base, Some(ids[0]));
        let log = whole_log(&ada, &ws("grown")).await;
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].moved.cause, Cause::Created);
        assert_eq!(log[0].moved.by.as_deref(), Some("ada"));
        assert_eq!(log[0].moved.previous, None);

        // A commit by another keeps the owner, the base and the time of making.
        let bob = repo.engine.clone().acting_for("bob");
        let (next, version) = commit(&bob, &ws("grown"), Some(head), version).await;
        let after = bob.workspace_info(&ws("grown")).await.unwrap().unwrap();
        assert_eq!(after.head, Some(next));
        assert_eq!(after.version, version);
        assert_eq!(
            (after.owner, after.base, after.made),
            (info.owner, info.base, info.made)
        );
        let log = whole_log(&ada, &ws("grown")).await;
        assert_eq!(log[0].moved.by.as_deref(), Some("bob"));
        assert_eq!(log[0].moved.previous, Some(info.version));
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn workspaces_are_listed_in_pages_all_or_one_owners() {
    run(async {
        let repo = Repo::new().await;
        let ada = repo.engine.clone().acting_for("ada");
        let ad = repo.engine.clone().acting_for("ad");
        for name in ["a1", "a2", "a3"] {
            ada.make_workspace(&ws(name), None, None).await.unwrap();
        }
        // An owner whose name starts another's: kept apart.
        ad.make_workspace(&ws("b1"), None, None).await.unwrap();

        let names = |page: &urd_engine::WorkspacesPage| -> Vec<String> {
            page.workspaces
                .iter()
                .map(|(name, _)| name.as_str().to_owned())
                .collect()
        };
        let all = repo.engine.workspaces(None, None, MAX_PAGE).await.unwrap();
        assert_eq!(names(&all), ["a1", "a2", "a3", "b1", "default"]);
        assert!(!all.more);
        let first = repo.engine.workspaces(None, None, 2).await.unwrap();
        assert_eq!(
            (names(&first), first.more),
            (vec!["a1".to_owned(), "a2".to_owned()], true)
        );
        let next = repo
            .engine
            .workspaces(None, Some(&ws("a2")), 2)
            .await
            .unwrap();
        assert_eq!(
            (names(&next), next.more),
            (vec!["a3".to_owned(), "b1".to_owned()], true)
        );

        let adas = repo.engine.workspaces(Some("ada"), None, 2).await.unwrap();
        assert_eq!(
            (names(&adas), adas.more),
            (vec!["a1".to_owned(), "a2".to_owned()], true)
        );
        let rest = repo
            .engine
            .workspaces(Some("ada"), Some(&ws("a2")), 2)
            .await
            .unwrap();
        assert_eq!((names(&rest), rest.more), (vec!["a3".to_owned()], false));
        let of_ad = repo.engine.workspaces(Some("ad"), None, 10).await.unwrap();
        assert_eq!(names(&of_ad), ["b1"]);
        assert_eq!(of_ad.workspaces[0].1.owner.as_deref(), Some("ad"));
        let none = repo
            .engine
            .workspaces(Some("nobody"), None, 10)
            .await
            .unwrap();
        assert_eq!(none.workspaces, []);
        assert_eq!(
            refusal(repo.engine.workspaces(None, None, 0).await),
            Refusal::ZeroLimit
        );

        // A deleted workspace is listed no more, under its owner neither.
        let a2 = ada.workspace_info(&ws("a2")).await.unwrap().unwrap();
        ada.delete_workspace(&ws("a2"), a2.version).await.unwrap();
        let adas = repo.engine.workspaces(Some("ada"), None, 10).await.unwrap();
        assert_eq!(names(&adas), ["a1", "a3"]);
        let all = repo.engine.workspaces(None, None, 10).await.unwrap();
        assert_eq!(names(&all), ["a1", "a3", "b1", "default"]);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_restore_puts_the_head_back_as_a_new_version_on_the_version_read() {
    run(async {
        let repo = Repo::new().await;
        let ada = repo.engine.clone().acting_for("ada");
        let made = ada.make_workspace(&ws("w"), None, None).await.unwrap();
        let (one, v1) = commit(&ada, &ws("w"), None, made.version).await;
        let (two, v2) = commit(&ada, &ws("w"), Some(one), v1).await;

        let back = ada.restore_workspace(&ws("w"), v1, v2).await.unwrap();
        assert_eq!(back.head, Some(one));
        assert!(back.version > v2);
        let log = whole_log(&ada, &ws("w")).await;
        assert_eq!(log.len(), 4);
        assert_eq!(
            log[0],
            LogEntry {
                version: back.version,
                moved: Move {
                    before: Some(two),
                    after: Some(one),
                    millis: log[0].moved.millis,
                    // The version the last move came from: an undo of it.
                    cause: Cause::Undone { version: v1 },
                    by: Some("ada".to_owned()),
                    previous: Some(v2),
                },
            }
        );
        // Pages of the log, newest first.
        let page = ada.workspace_log(&ws("w"), None, 2).await.unwrap();
        assert_eq!(page.entries.len(), 2);
        assert!(page.more);
        let page = ada.workspace_log(&ws("w"), Some(v1), 2).await.unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].version, made.version);
        assert!(!page.more);

        // On a version no longer current: the lost race, with the workspace as it is.
        assert_eq!(
            lost(ada.restore_workspace(&ws("w"), made.version, v2).await),
            Some(Workspace {
                head: Some(one),
                version: back.version,
            })
        );
        // To a version the log does not hold.
        assert_eq!(
            refusal(
                ada.restore_workspace(&ws("w"), v2 + 1000, back.version)
                    .await
            ),
            Refusal::NoSuchVersion {
                name: ws("w"),
                version: v2 + 1000,
            }
        );
        assert_eq!(
            refusal(ada.workspace_log(&ws("w"), Some(v2 + 1000), 2).await),
            Refusal::NoSuchVersion {
                name: ws("w"),
                version: v2 + 1000,
            }
        );
        // Of a workspace that is not there.
        assert_eq!(lost(ada.workspace_log(&ws("nowhere"), None, 2).await), None);
        assert_eq!(
            lost(ada.restore_workspace(&ws("nowhere"), 1, 1).await),
            None
        );
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_deleted_workspace_keeps_its_changesets_and_its_name_starts_a_new_life() {
    run(async {
        let repo = Repo::new().await;
        let ada = repo.engine.clone().acting_for("ada");
        let made = ada.make_workspace(&ws("w"), None, None).await.unwrap();
        let (one, v1) = commit(&ada, &ws("w"), None, made.version).await;

        // On a version no longer current: the lost race.
        assert_eq!(
            lost(ada.delete_workspace(&ws("w"), made.version).await),
            Some(Workspace {
                head: Some(one),
                version: v1,
            })
        );
        ada.delete_workspace(&ws("w"), v1).await.unwrap();
        assert_eq!(ada.workspace_info(&ws("w")).await.unwrap(), None);
        ada.root_tree(one).await.unwrap();
        assert_eq!(lost(ada.workspace_log(&ws("w"), None, 10).await), None);
        assert_eq!(lost(ada.delete_workspace(&ws("w"), v1).await), None);
        check_rules(&repo.objects, &repo.meta).await.unwrap();

        // Made again: a new life, whose log starts at its making.
        let again = ada.make_workspace(&ws("w"), Some(one), None).await.unwrap();
        let log = whole_log(&ada, &ws("w")).await;
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].version, again.version);
        assert_eq!(log[0].moved.cause, Cause::Made);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn the_moves_of_a_name_are_read_after_a_version_oldest_first_across_its_lives() {
    run(async {
        let repo = Repo::new().await;
        let ada = repo.engine.clone().acting_for("ada");
        let made = ada.make_workspace(&ws("w"), None, None).await.unwrap();
        let (one, v1) = commit(&ada, &ws("w"), None, made.version).await;
        let (_, v2) = commit(&ada, &ws("w"), Some(one), v1).await;
        // Another workspace moves between: its moves are not those of `w`.
        let other = ada.make_workspace(&ws("other"), None, None).await.unwrap();
        let restored = ada.restore_workspace(&ws("w"), v1, v2).await.unwrap();
        ada.delete_workspace(&ws("w"), restored.version)
            .await
            .unwrap();
        let again = ada.make_workspace(&ws("w"), Some(one), None).await.unwrap();
        let all = moves_after(&ada, &ws("w"), 0, MAX_PAGE).await;
        let versions: Vec<u64> = all.iter().map(|entry| entry.version).collect();
        let deleted = versions[4];
        assert_eq!(
            versions,
            [
                made.version,
                v1,
                v2,
                restored.version,
                deleted,
                again.version
            ]
        );
        assert!(deleted > restored.version && deleted < again.version);
        let causes: Vec<Cause> = all.iter().map(|entry| entry.moved.cause).collect();
        assert_eq!(
            causes,
            [
                Cause::Made,
                Cause::Created,
                Cause::Created,
                Cause::Undone { version: v1 },
                Cause::Deleted,
                Cause::Made,
            ]
        );
        // The log of the workspace as it is ends at its making again; what is read by
        // version holds every life of the name, as its log keeps it.
        let mut newest = whole_log(&ada, &ws("w")).await;
        newest.reverse();
        assert_eq!(newest, all[5..]);
        // In pages, from any version, the same moves.
        for limit in 1..=4 {
            assert_eq!(moves_after(&ada, &ws("w"), 0, limit).await, all);
        }
        for (place, entry) in all.iter().enumerate() {
            assert_eq!(
                moves_after(&ada, &ws("w"), entry.version, 2).await,
                all[place + 1..]
            );
        }
        // After a version that is not of the log: what comes after it, all the same.
        assert_eq!(moves_after(&ada, &ws("w"), v2 + 1, 10).await, all[3..]);
        // After the last: none, and no more.
        let page = ada
            .workspace_moves(&ws("w"), again.version, 10)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(page, MovesPage::default());
        // A name with no log; a page of 0; a page past the bound, cut to it.
        assert_eq!(moves_after(&ada, &ws("never"), 0, 10).await, []);
        assert_eq!(
            refusal(ada.workspace_moves(&ws("w"), 0, 0).await),
            Refusal::ZeroLimit
        );
        let page = ada
            .workspace_moves(&ws("other"), 0, usize::MAX)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].version, other.version);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn each_move_of_a_workspace_is_told_once_after_its_transaction_by_every_way_it_moves() {
    run(async {
        let repo = Repo::new().await;
        let (engine, told) = telling(repo.engine.clone());
        // Clones tell too, as those acting for a caller do.
        let ada = engine.clone().acting_for("ada");
        let root = line(&engine, None, 1).await[0];
        let main = RefName::new("main").unwrap();
        engine
            .make_ref(&main, root, RefRules::default())
            .await
            .unwrap();
        assert!(told.lock().unwrap().is_empty(), "a ref is no workspace");
        let made = ada
            .make_workspace(&ws("w"), Some(root), None)
            .await
            .unwrap();
        let (one, v1) = commit(&ada, &ws("w"), Some(root), made.version).await;
        let (_, v2) = commit(&ada, &ws("w"), Some(one), v1).await;
        let restored = ada.restore_workspace(&ws("w"), v1, v2).await.unwrap();
        // A move that loses its race tells nothing.
        let _ = ada.restore_workspace(&ws("w"), made.version, v1).await;
        let _ = ada.delete_workspace(&ws("w"), v2).await;
        let _ = ada.make_workspace(&ws("w"), None, None).await;
        let landed = ada
            .land(LandRequest {
                workspace: ws("w"),
                expected: restored.version,
                onto: main.clone(),
                squash: false,
                message: None,
                agent: None,
            })
            .await
            .unwrap();
        ada.delete_workspace(&ws("w"), landed.workspace.version)
            .await
            .unwrap();
        // A creation that makes its workspace.
        let (_, created) = commit(&ada, &ws("new"), Some(root), 0).await;
        let told = told.lock().unwrap().clone();
        let mut logs: BTreeMap<WorkspaceName, Vec<LogEntry>> = BTreeMap::new();
        for (name, entry) in &told {
            logs.entry(name.clone()).or_default().push(entry.clone());
        }
        assert_eq!(logs.len(), 2, "{told:?}");
        for (name, entries) in &logs {
            assert_eq!(entries, &moves_after(&engine, name, 0, MAX_PAGE).await);
        }
        let causes: Vec<Cause> = logs[&ws("w")]
            .iter()
            .map(|entry| entry.moved.cause)
            .collect();
        assert_eq!(
            causes,
            [
                Cause::Made,
                Cause::Created,
                Cause::Created,
                Cause::Undone { version: v1 },
                Cause::Landed,
                Cause::Deleted,
            ]
        );
        assert_eq!(logs[&ws("w")][4].version, landed.workspace.version);
        assert_eq!(logs[&ws("new")].len(), 1);
        assert_eq!(logs[&ws("new")][0].version, created);
        assert_eq!(logs[&ws("new")][0].moved.by.as_deref(), Some("ada"));
        // An engine told nothing tells no one, and moves all the same.
        let (_, quiet) = telling(repo.engine.clone());
        repo.engine
            .make_workspace(&ws("q"), None, None)
            .await
            .unwrap();
        assert!(quiet.lock().unwrap().is_empty());
    });
}

// ---------------------------------------------------------------------------------------
// The model.

#[derive(Clone, Debug)]
enum Op {
    /// A commit on the head, at the current version or a stale one.
    Commit { stale: bool },
    /// An undo: a restore of the version before the last.
    Undo,
    /// A restore of the version at this place in the log, counted from the oldest.
    Restore(usize),
    /// A restore on a stale version.
    StaleRestore(usize),
    /// A page of the log.
    Page { before: Option<usize>, limit: usize },
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        5 => prop::bool::weighted(0.1).prop_map(|stale| Op::Commit { stale }),
        4 => Just(Op::Undo),
        3 => (0..32_usize).prop_map(Op::Restore),
        1 => (0..32_usize).prop_map(Op::StaleRestore),
        2 => (prop::option::of(0..32_usize), 1..5_usize)
            .prop_map(|(before, limit)| Op::Page { before, limit }),
    ]
}

/// What the model knows of the workspace: each version of its log, oldest first, with its
/// head before and after and its cause.
#[derive(Default)]
struct Model {
    log: Vec<(u64, Option<ChangesetId>, Option<ChangesetId>, Cause)>,
}

impl Model {
    fn head(&self) -> Option<ChangesetId> {
        self.log.last().and_then(|entry| entry.2)
    }

    fn version(&self) -> u64 {
        self.log.last().map_or(0, |entry| entry.0)
    }

    fn push(&mut self, version: u64, after: Option<ChangesetId>, cause: Cause) {
        let before = self.head();
        self.log.push((version, before, after, cause));
    }

    /// The cause of a restore of `target`: an undo where it is the version the last move
    /// came from.
    fn restore(&self, target: u64) -> Cause {
        match self.log.len().checked_sub(2).map(|place| self.log[place].0) {
            Some(previous) if previous == target => Cause::Undone { version: target },
            _ => Cause::Restored { version: target },
        }
    }
}

/// Checks that the workspace and its whole log are the model's.
async fn same(engine: &MemEngine, name: &WorkspaceName, model: &Model) {
    let info = engine.workspace_info(name).await.unwrap().unwrap();
    assert_eq!((info.head, info.version), (model.head(), model.version()));
    let found: Vec<_> = whole_log(engine, name)
        .await
        .into_iter()
        .map(|entry| {
            (
                entry.version,
                entry.moved.before,
                entry.moved.after,
                entry.moved.cause,
            )
        })
        .collect();
    let expected: Vec<_> = model.log.iter().rev().copied().collect();
    assert_eq!(found, expected);
}

#[allow(clippy::too_many_lines, reason = "one arm per operation, in order")]
async fn check(ops: Vec<Op>) {
    let repo = Repo::new().await;
    let (engine, told) = telling(repo.engine.clone());
    let engine = engine.acting_for("ada");
    let name = ws("w");
    let mut model = Model::default();
    let made = engine.make_workspace(&name, None, None).await.unwrap();
    model.push(made.version, None, Cause::Made);
    // The head before the last undo, while undos follow each other: the next undo gives it
    // back.
    let mut undone: Option<Option<ChangesetId>> = None;
    for op in ops {
        let was_undo = matches!(op, Op::Undo);
        match op {
            Op::Commit { stale } => {
                let version = if stale && model.log.len() > 1 {
                    model.log[model.log.len() - 2].0
                } else {
                    model.version()
                };
                let parent = model.head();
                let mut made = changeset(
                    &parent.into_iter().collect::<Vec<_>>(),
                    BTreeMap::new(),
                    EPOCH_MILLIS,
                );
                made.message = format!("{}", model.log.len());
                let (bytes, id) = encoded(&made);
                let found = engine.create_changesets(&name, vec![bytes], version).await;
                if version == model.version() {
                    let created = found.unwrap();
                    model.push(created.version, Some(id), Cause::Created);
                } else {
                    assert_eq!(
                        lost(found),
                        Some(Workspace {
                            head: model.head(),
                            version: model.version(),
                        })
                    );
                }
            }
            Op::Undo => {
                let page = engine.workspace_log(&name, None, 2).await.unwrap();
                let before = model.head();
                if let [newest, previous, ..] = page.entries.as_slice() {
                    assert_eq!(newest.version, model.version());
                    let target = previous.version;
                    let info = engine
                        .restore_workspace(&name, target, model.version())
                        .await
                        .unwrap();
                    let at = model.log.iter().find(|entry| entry.0 == target).unwrap().2;
                    assert_eq!(info.head, at);
                    assert_eq!(model.restore(target), Cause::Undone { version: target });
                    model.push(info.version, at, model.restore(target));
                    if let Some(back) = undone.take() {
                        assert_eq!(model.head(), back, "an undo of an undo gives the head back");
                    } else {
                        undone = Some(before);
                    }
                } else {
                    assert_eq!(model.log.len(), 1);
                }
            }
            Op::Restore(place) => {
                let (target, at) = {
                    let entry = &model.log[place % model.log.len()];
                    (entry.0, entry.2)
                };
                let info = engine
                    .restore_workspace(&name, target, model.version())
                    .await
                    .unwrap();
                assert_eq!(info.head, at);
                model.push(info.version, at, model.restore(target));
            }
            Op::StaleRestore(place) => {
                if model.log.len() > 1 {
                    let target = model.log[place % model.log.len()].0;
                    let stale = model.log[model.log.len() - 2].0;
                    let found = engine.restore_workspace(&name, target, stale).await;
                    assert_eq!(
                        lost(found),
                        Some(Workspace {
                            head: model.head(),
                            version: model.version(),
                        })
                    );
                }
            }
            Op::Page { before, limit } => {
                let before = before.map(|place| model.log[place % model.log.len()].0);
                let page = engine.workspace_log(&name, before, limit).await.unwrap();
                let older: Vec<u64> = model
                    .log
                    .iter()
                    .rev()
                    .map(|entry| entry.0)
                    .filter(|version| before.is_none_or(|before| *version < before))
                    .collect();
                let found: Vec<u64> = page.entries.iter().map(|entry| entry.version).collect();
                assert_eq!(found, older.iter().copied().take(limit).collect::<Vec<_>>());
                assert_eq!(page.more, older.len() > limit);
            }
        }
        if !was_undo {
            undone = None;
        }
        same(&engine, &name, &model).await;
    }
    // Each version of the log was told once, in order, and nothing else.
    let told: Vec<(u64, Cause)> = told
        .lock()
        .unwrap()
        .iter()
        .map(|(told, entry)| {
            assert_eq!(told, &name);
            (entry.version, entry.moved.cause)
        })
        .collect();
    let logged: Vec<(u64, Cause)> = model.log.iter().map(|entry| (entry.0, entry.3)).collect();
    assert_eq!(told, logged);
    check_rules(&repo.objects, &repo.meta).await.unwrap();
}

#[test]
fn commits_undos_and_restores_match_the_model() {
    let mut runner = TestRunner::new(Config {
        cases: 64,
        ..Config::default()
    });
    runner
        .run(&prop::collection::vec(op(), 1..40), |ops| {
            run(check(ops));
            Ok(())
        })
        .unwrap();
}
