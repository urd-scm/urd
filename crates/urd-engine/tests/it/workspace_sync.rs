//! The rebase of a workspace's stack onto a newer base: each changeset made again on the
//! one below, its change id kept; a file both sides changed merged as a land merges it, and
//! what does not settle kept as a conflict in the changeset that changed the file, the
//! changesets above carrying on from it; one move of the workspace, which an undo puts
//! back; and each conflict answered with its context: the three files, the hunks, and the
//! changesets of the other side that touched the path.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::expect_used,
    reason = "tests, which panic on a failure"
)]

use crate::common;

use std::collections::BTreeMap;

use common::{EPOCH_MILLIS, MemEngine, Repo, changes, changeset, encoded, path, refusal, run, ws};
use proptest::prelude::*;
use urd_engine::state::Cause;
use urd_engine::{
    AttachSubject, AttachmentKind, AttachmentName, ConflictKind, Error, LandRefusal, LandRequest,
    RefName, RefRules, Refusal, RepoApi, SyncOnto, SyncRefusal, SyncRequest, Synced, VersionCause,
    WorkspaceName,
};
use urd_store::{ObjectBackend as _, ObjectBackendExt};
use urd_types::changeset::{Changeset, FileChange, FileKind};
use urd_types::conflict::{Conflict, Kind};
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::object::Object;
use urd_types::tree::{Entry, File};

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// When the syncs of these tests happen.
const SYNC_MILLIS: i64 = EPOCH_MILLIS + 86_400_000;

const NINE: &[u8] = b"1\n2\n3\n4\n5\n6\n7\n8\n9\n";

/// `NINE` with its fifth line `line`.
fn fifth(line: &str) -> Vec<u8> {
    (1..=9)
        .map(|n| {
            if n == 5 {
                format!("{line}\n")
            } else {
                format!("{n}\n")
            }
        })
        .collect::<String>()
        .into_bytes()
}

/// The files a changeset writes, by name, or removes, for none.
type Layer<'a> = Vec<(&'a str, Option<&'a [u8]>)>;

/// The file of `bytes`, regular.
fn file_of(bytes: &[u8]) -> File {
    File {
        content: ContentId::of(bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
    }
}

/// The change that writes `bytes`, or removes the file for none.
fn change(bytes: Option<&[u8]>) -> FileChange {
    bytes.map_or(FileChange::Delete, common::write)
}

/// The change id of the changeset made at `millis`.
fn change_of(millis: i64) -> ChangeId {
    let mut id = [0; 16];
    id[..8].copy_from_slice(&millis.to_be_bytes());
    ChangeId::from_bytes(id)
}

/// A changeset on `parent` of `files`, at `millis`, with a change id and a message of its
/// own.
fn work(parent: ChangesetId, files: Vec<(&str, FileChange)>, millis: i64) -> Changeset {
    let mut made = changeset(&[parent], changes(files), millis);
    made.message = format!("work at {millis}");
    made.change_id = Some(change_of(millis));
    made
}

/// A repository whose `main` is at a first changeset of `files`, on the default workspace.
async fn repository(files: &[(&str, &[u8])]) -> (Repo, ChangesetId) {
    let repo = Repo::new().await;
    repo.engine
        .put_contents(files.iter().map(|(_, bytes)| bytes.to_vec()).collect())
        .await
        .unwrap();
    let root = changeset(
        &[],
        changes(
            files
                .iter()
                .map(|(name, bytes)| (*name, common::write(bytes))),
        ),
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
    repo.clock.set(SYNC_MILLIS);
    (repo, root_id)
}

/// Puts the contents of `files`, the removals left out.
async fn put_files(engine: &MemEngine, files: &[(&str, Option<&[u8]>)]) {
    let contents = files
        .iter()
        .filter_map(|(_, bytes)| bytes.map(<[u8]>::to_vec))
        .collect();
    engine.put_contents(contents).await.unwrap();
}

/// Makes the workspace `name` at `base`, with a stack of one changeset for each of
/// `stack`: the ids of its changesets, and its version.
async fn stack(
    engine: &MemEngine,
    name: &str,
    base: ChangesetId,
    stack: Vec<Layer<'_>>,
    millis: i64,
) -> (Vec<ChangesetId>, u64) {
    let info = engine
        .make_workspace(&ws(name), Some(base), None)
        .await
        .unwrap();
    let mut parent = base;
    let mut ids = Vec::new();
    let mut batch = Vec::new();
    for (n, files) in stack.into_iter().enumerate() {
        put_files(engine, &files).await;
        let files = files
            .into_iter()
            .map(|(name, bytes)| (name, change(bytes)))
            .collect();
        let (bytes, id) = encoded(&work(parent, files, millis + i64::try_from(n).unwrap()));
        batch.push(bytes);
        ids.push(id);
        parent = id;
    }
    if batch.is_empty() {
        return (ids, info.version);
    }
    let created = engine
        .create_changesets(&ws(name), batch, info.version)
        .await
        .unwrap();
    (ids, created.version)
}

/// Moves `main` forward by a changeset of `files` on its head, at `millis`, made on the
/// workspace `other`: its id.
async fn advance(
    engine: &MemEngine,
    files: Vec<(&str, Option<&[u8]>)>,
    millis: i64,
) -> ChangesetId {
    let now = engine.reference(&main_ref()).await.unwrap().unwrap();
    let other = ws("other");
    let version = match engine.workspace(&other).await.unwrap() {
        Some(info) => info.version,
        None => {
            engine
                .make_workspace(&other, Some(now.head), None)
                .await
                .unwrap()
                .version
        }
    };
    put_files(engine, &files).await;
    let files = files
        .into_iter()
        .map(|(name, bytes)| (name, change(bytes)))
        .collect();
    let (bytes, id) = encoded(&work(now.head, files, millis));
    engine
        .create_changesets(&other, vec![bytes], version)
        .await
        .unwrap();
    engine.move_ref(&main_ref(), id, now.version).await.unwrap();
    id
}

/// The sync of the workspace `name` at `expected` onto `main`.
fn onto_main(name: &str, expected: u64) -> SyncRequest {
    SyncRequest {
        workspace: ws(name),
        expected,
        onto: SyncOnto::Ref(main_ref()),
        committer: None,
    }
}

/// The changeset `id`, which is known.
async fn read(engine: &MemEngine, id: ChangesetId) -> Changeset {
    engine.changesets(&[id]).await.unwrap().remove(0).unwrap()
}

/// What is at `name` in changeset `at`'s tree.
async fn entry(engine: &MemEngine, at: ChangesetId, name: &str) -> Option<Entry> {
    engine.entry(at, &path(name)).await.unwrap()
}

/// The bytes of the file at `name` in changeset `at`, if a file is there.
async fn file(engine: &MemEngine, at: ChangesetId, name: &str) -> Option<Vec<u8>> {
    match entry(engine, at, name).await {
        Some(Entry::File { content, .. }) => engine.read_content(content).await.unwrap(),
        _ => None,
    }
}

/// The conflict object at `name` in changeset `at`'s tree, which must be one.
async fn conflict_at(repo: &Repo, at: ChangesetId, name: &str) -> Conflict {
    match entry(&repo.engine, at, name).await {
        Some(Entry::Conflict { conflict }) => {
            repo.objects.get_object(conflict).await.unwrap().unwrap()
        }
        other => panic!("no conflict at {name}: {other:?}"),
    }
}

/// The refusal of a sync, which must be one.
fn sync_refusal(result: Result<Synced, Error>) -> SyncRefusal {
    match refusal(result) {
        Refusal::Sync(why) => *why,
        other => panic!("not a refusal of a sync: {other:?}"),
    }
}

#[test]
fn a_sync_rebases_the_stack_onto_the_ref_and_keeps_its_change_ids() {
    run(async {
        let (repo, root) = repository(&[("a", b"a\n")]).await;
        let engine = repo.engine.clone().acting_for("carol");
        let (ids, version) = stack(
            &engine,
            "w",
            root,
            vec![vec![("b", Some(b"b\n"))], vec![("c", Some(b"c\n"))]],
            10,
        )
        .await;
        let landed = advance(&engine, vec![("d", Some(b"d\n"))], 20).await;

        let synced = engine.sync(onto_main("w", version)).await.unwrap();
        assert_eq!(synced.before, Some(ids[1]));
        assert_eq!(synced.base, Some(root));
        assert_eq!(synced.onto, landed);
        assert!(synced.conflicts.is_empty() && synced.merged.is_empty());
        let olds: Vec<_> = synced.rebased.iter().map(|&(old, _)| old).collect();
        assert_eq!(olds, ids);
        let (first, top) = (synced.rebased[0].1, synced.rebased[1].1);
        assert_eq!(synced.workspace.head, Some(top));

        let (made, old) = (read(&engine, first).await, read(&engine, ids[0]).await);
        assert_eq!(made.parents, vec![landed]);
        assert_eq!(made.change_id, old.change_id);
        assert_eq!(made.message, old.message);
        assert_eq!(made.author, old.author);
        assert_eq!(made.commit_time.unwrap().millis, SYNC_MILLIS);
        assert_eq!(read(&engine, top).await.parents, vec![first]);
        assert_eq!(
            read(&engine, top).await.change_id,
            read(&engine, ids[1]).await.change_id
        );
        for (name, bytes) in [("a", b"a\n"), ("b", b"b\n"), ("c", b"c\n"), ("d", b"d\n")] {
            assert_eq!(
                file(&engine, top, name).await,
                Some(bytes.to_vec()),
                "{name}"
            );
        }

        // One move, its cause a sync, with the head before.
        let log = engine
            .workspace_moves(&ws("w"), 0, 100)
            .await
            .unwrap()
            .unwrap();
        let last = log.entries.last().unwrap();
        assert_eq!(last.version, synced.workspace.version);
        assert_eq!(last.moved.cause, Cause::Synced);
        assert_eq!(last.moved.before, Some(ids[1]));
        assert_eq!(last.moved.after, Some(top));
        assert_eq!(last.moved.previous, Some(version));
        assert_eq!(last.moved.by.as_deref(), Some("carol"));

        // Each changeset rebased is a version of its change.
        let versions = engine
            .change_versions(change_of(10), None, 100)
            .await
            .unwrap()
            .versions;
        let rebase = versions.last().unwrap();
        assert_eq!(rebase.changeset, first);
        assert_eq!(rebase.cause, VersionCause::Rebase);
        assert_eq!(rebase.from, Some(ids[0]));

        // An undo puts the old head back.
        let undone = engine
            .restore_workspace(&ws("w"), version, synced.workspace.version)
            .await
            .unwrap();
        assert_eq!(undone.head, Some(ids[1]));
    });
}

#[test]
fn a_sync_with_nothing_new_writes_nothing_and_an_empty_stack_moves_to_the_base() {
    run(async {
        let (repo, root) = repository(&[("a", b"a\n")]).await;
        let engine = repo.engine.clone();
        let (ids, version) = stack(&engine, "w", root, vec![vec![("b", Some(b"b\n"))]], 10).await;
        let synced = engine.sync(onto_main("w", version)).await.unwrap();
        assert_eq!(synced.before, Some(ids[0]));
        assert_eq!(synced.onto, root);
        assert_eq!(synced.rebased, Vec::new());
        assert_eq!(synced.workspace.head, Some(ids[0]));
        assert_eq!(synced.workspace.version, version);
        let log = engine
            .workspace_moves(&ws("w"), 0, 100)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(log.entries.last().unwrap().version, version);

        // A workspace of no changesets of its own moves to the new base.
        let (_, empty) = stack(&engine, "e", root, Vec::new(), 10).await;
        let landed = advance(&engine, vec![("d", Some(b"d\n"))], 20).await;
        let synced = engine.sync(onto_main("e", empty)).await.unwrap();
        assert_eq!(synced.before, Some(root));
        assert_eq!(synced.rebased, Vec::new());
        assert_eq!(synced.workspace.head, Some(landed));
        assert_ne!(synced.workspace.version, empty);
        let log = engine
            .workspace_moves(&ws("e"), 0, 100)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(log.entries.last().unwrap().moved.cause, Cause::Synced);

        // Onto a changeset rather than a ref.
        let (ids, version) = stack(&engine, "c", root, vec![vec![("b", Some(b"b\n"))]], 30).await;
        let synced = engine
            .sync(SyncRequest {
                workspace: ws("c"),
                expected: version,
                onto: SyncOnto::Changeset(landed),
                committer: None,
            })
            .await
            .unwrap();
        assert_eq!(synced.rebased.len(), 1);
        assert_eq!(synced.rebased[0].0, ids[0]);
        assert_eq!(
            read(&engine, synced.rebased[0].1).await.parents,
            vec![landed]
        );
    });
}

#[test]
fn a_file_both_sides_changed_is_merged_as_a_land_merges_it() {
    run(async {
        let (repo, root) = repository(&[("f", NINE)]).await;
        let engine = repo.engine.clone();
        let ours = fifth("5 ours");
        let (ids, version) = stack(
            &engine,
            "w",
            root,
            vec![
                vec![("f", Some(&fifth("five")[..]))],
                vec![("f", Some(&ours[..]))],
            ],
            10,
        )
        .await;
        let mut theirs = NINE.to_vec();
        theirs.extend_from_slice(b"10\n");
        advance(&engine, vec![("f", Some(&theirs[..]))], 20).await;

        let synced = engine.sync(onto_main("w", version)).await.unwrap();
        assert_eq!(synced.conflicts, Vec::new());
        let top = synced.workspace.head.unwrap();
        let mut merged = ours.clone();
        merged.extend_from_slice(b"10\n");
        assert_eq!(file(&engine, top, "f").await, Some(merged));
        // In the last changeset that changes it.
        assert_eq!(synced.merged.len(), 1);
        assert_eq!(synced.merged[0].changeset, top);
        assert_eq!(synced.merged[0].path, path("f"));
        assert_eq!(synced.rebased[1].0, ids[1]);
    });
}

#[test]
fn what_does_not_settle_stays_as_a_conflict_with_its_context() {
    run(async {
        let (repo, root) = repository(&[("f", NINE), ("h", b"h\n")]).await;
        let engine = repo.engine.clone().acting_for("carol");
        let ours = fifth("5 ours");
        let theirs = fifth("5 theirs");
        let (ids, version) = stack(
            &engine,
            "w",
            root,
            vec![vec![("f", Some(&ours[..]))], vec![("g", Some(b"g\n"))]],
            10,
        )
        .await;
        let changed = advance(&engine, vec![("f", Some(&theirs[..]))], 20).await;
        // Another changeset of the other side, which does not touch the path.
        let landed = advance(&engine, vec![("h", Some(b"h2\n"))], 21).await;
        // The `plan` attachment of the change of the other side.
        engine.put_contents(vec![b"why\n".to_vec()]).await.unwrap();
        engine
            .set_attachment(
                &AttachSubject::Change(change_of(20)),
                &AttachmentKind::new(AttachmentKind::PLAN).unwrap(),
                &AttachmentName::new("design.md").unwrap(),
                ContentId::of(b"why\n"),
                None,
            )
            .await
            .unwrap();

        let synced = engine.sync(onto_main("w", version)).await.unwrap();
        assert_eq!(synced.onto, landed);
        let (first, top) = (synced.rebased[0].1, synced.rebased[1].1);
        assert_eq!(synced.workspace.head, Some(top));
        assert_eq!(synced.conflicts.len(), 1);
        let found = &synced.conflicts[0];
        assert_eq!(found.changeset, first);
        assert_eq!(found.about.path, path("f"));
        assert_eq!(found.about.kind, ConflictKind::BothChanged);
        assert_eq!(found.about.landed, vec![changed]);

        // The conflict, in the tree of the changeset that changed the file and above it.
        let conflict = conflict_at(&repo, first, "f").await;
        assert_eq!(conflict.id(), found.conflict);
        assert_eq!(conflict.kind, Kind::BothChanged);
        assert_eq!(conflict.base, Some(file_of(NINE)));
        assert_eq!(conflict.ours(), Some(file_of(&ours)));
        assert_eq!(conflict.theirs(), Some(file_of(&theirs)));
        assert_eq!(conflict_at(&repo, top, "f").await, conflict);
        assert_eq!(file(&engine, top, "g").await, Some(b"g\n".to_vec()));
        assert_eq!(file(&engine, top, "h").await, Some(b"h2\n".to_vec()));
        let made = read(&engine, first).await;
        assert_eq!(made.change_id, read(&engine, ids[0]).await.change_id);

        // Its context: the files, the hunk, and why the other side changed.
        let context = found.about.context.as_deref().unwrap();
        assert_eq!(context.base, Some(file_of(NINE)));
        assert_eq!(context.ours, Some(file_of(&ours)));
        assert_eq!(context.theirs, Some(file_of(&theirs)));
        assert_eq!(context.hunks.len(), 1);
        assert!(!context.more_hunks);
        let hunk = &context.hunks[0];
        assert_eq!(
            (hunk.base.clone(), hunk.ours.clone(), hunk.theirs.clone()),
            (4..5, 4..5, 4..5)
        );
        assert_eq!(hunk.ours_text, b"5 ours\n");
        assert_eq!(hunk.theirs_text, b"5 theirs\n");
        assert!(!hunk.cut);
        assert_eq!(context.why.len(), 1);
        let why = &context.why[0];
        assert_eq!(why.id, changed);
        assert_eq!(why.change, Some(change_of(20)));
        assert_eq!(why.message, "work at 20");
        assert_eq!(why.author, read(&engine, changed).await.author);
        assert_eq!(why.plans, vec![AttachmentName::new("design.md").unwrap()]);

        // No ref takes the workspace's stack until it is resolved.
        let landing = engine
            .land(LandRequest {
                workspace: ws("w"),
                expected: synced.workspace.version,
                onto: main_ref(),
                squash: false,
                message: None,
                agent: None,
            })
            .await;
        assert_eq!(
            refusal(landing),
            Refusal::Land(Box::new(LandRefusal::Conflicted {
                changeset: top,
                paths: vec![path("f")],
            }))
        );
    });
}

#[test]
fn a_land_and_an_amend_answer_a_conflict_with_the_same_context() {
    run(async {
        let (repo, root) = repository(&[("f", NINE)]).await;
        let engine = repo.engine.clone();
        let ours = fifth("5 ours");
        let theirs = fifth("5 theirs");
        let (ids, version) = stack(
            &engine,
            "w",
            root,
            vec![vec![("g", Some(b"g\n"))], vec![("f", Some(&ours[..]))]],
            10,
        )
        .await;
        let changed = advance(&engine, vec![("f", Some(&theirs[..]))], 20).await;
        let landing = engine
            .land(LandRequest {
                workspace: ws("w"),
                expected: version,
                onto: main_ref(),
                squash: false,
                message: None,
                agent: None,
            })
            .await;
        let Refusal::Land(why) = refusal(landing) else {
            panic!("not a refusal of a land");
        };
        let LandRefusal::Conflicts(conflicts) = *why else {
            panic!("not conflicts: {why:?}");
        };
        assert_eq!(conflicts.len(), 1);
        let context = conflicts[0].context.as_deref().unwrap();
        assert_eq!(
            (context.base, context.ours, context.theirs),
            (
                Some(file_of(NINE)),
                Some(file_of(&ours)),
                Some(file_of(&theirs))
            )
        );
        assert_eq!(context.hunks.len(), 1);
        assert_eq!(context.hunks[0].ours_text, b"5 ours\n");
        assert_eq!(context.hunks[0].theirs_text, b"5 theirs\n");
        let whys: Vec<_> = context.why.iter().map(|why| why.id).collect();
        assert_eq!(whys, vec![changed]);

        // An amend below whose new version the changeset above does not settle on: the
        // other side is the new version.
        let amending = engine
            .amend(urd_engine::Amend {
                workspace: ws("w"),
                expected: version,
                onto: Some(main_ref()),
                target: ids[0],
                edits: [(
                    path("f"),
                    urd_engine::Edit::Put {
                        contents: urd_engine::Contents::Bytes(theirs.clone()),
                        kind: FileKind::Regular,
                    },
                )]
                .into(),
                message: None,
                committer: None,
                agent: None,
            })
            .await;
        let Refusal::Amend(why) = refusal(amending) else {
            panic!("not a refusal of an amend");
        };
        let urd_engine::AmendRefusal::Conflicts { conflicts, .. } = *why else {
            panic!("not conflicts: {why:?}");
        };
        let context = conflicts[0].context.as_deref().unwrap();
        assert_eq!(
            (context.base, context.ours, context.theirs),
            (
                Some(file_of(NINE)),
                Some(file_of(&ours)),
                Some(file_of(&theirs))
            )
        );
        assert_eq!(context.hunks.len(), 1);
        assert_eq!(context.why.len(), 1);
        assert_eq!(context.why[0].change, Some(change_of(10)));
    });
}

#[test]
fn a_second_sync_merges_a_conflict_again() {
    run(async {
        let (repo, root) = repository(&[("f", NINE)]).await;
        let engine = repo.engine.clone();
        let ours = fifth("5 ours");
        let (_, version) = stack(&engine, "w", root, vec![vec![("f", Some(&ours[..]))]], 10).await;
        advance(&engine, vec![("f", Some(&fifth("5 theirs")[..]))], 20).await;
        let synced = engine.sync(onto_main("w", version)).await.unwrap();
        assert_eq!(synced.conflicts.len(), 1);

        // The other side changes the file again: the conflict keeps its base and our side.
        let again = fifth("5 again");
        advance(&engine, vec![("f", Some(&again[..]))], 30).await;
        let synced = engine
            .sync(onto_main("w", synced.workspace.version))
            .await
            .unwrap();
        assert_eq!(synced.conflicts.len(), 1);
        let conflict = conflict_at(&repo, synced.workspace.head.unwrap(), "f").await;
        assert_eq!(conflict.base, Some(file_of(NINE)));
        assert_eq!(conflict.ours(), Some(file_of(&ours)));
        assert_eq!(conflict.theirs(), Some(file_of(&again)));

        // Then makes it as ours: the merge settles it, and the conflict is gone.
        advance(&engine, vec![("f", Some(&ours[..]))], 40).await;
        let synced = engine
            .sync(onto_main("w", synced.workspace.version))
            .await
            .unwrap();
        assert_eq!(synced.conflicts, Vec::new());
        let head = synced.workspace.head.unwrap();
        assert_eq!(file(&engine, head, "f").await, Some(ours));
    });
}

#[test]
fn a_sync_refuses_a_clash_a_conflict_cant_hold_a_conflicted_base_and_a_moved_workspace() {
    run(async {
        let (repo, root) = repository(&[("a", b"a\n")]).await;
        let engine = repo.engine.clone();
        let (_, version) = stack(&engine, "w", root, vec![vec![("n", Some(b"n\n"))]], 10).await;
        let (ids, other) = stack(
            &engine,
            "x",
            root,
            vec![vec![("a", Some(b"x\n"))], vec![("b", Some(b"b\n"))]],
            15,
        )
        .await;
        advance(
            &engine,
            vec![("n/inner", Some(b"i\n")), ("a", Some(b"main\n"))],
            20,
        )
        .await;

        // A file of the stack where the other side made a directory.
        match sync_refusal(engine.sync(onto_main("w", version)).await) {
            SyncRefusal::Clashes { conflicts } => {
                assert_eq!(conflicts.len(), 1);
                assert_eq!(conflicts[0].path, path("n"));
                assert_eq!(conflicts[0].kind, ConflictKind::Nested);
            }
            other => panic!("not a clash: {other:?}"),
        }
        assert!(matches!(
            engine.sync(onto_main("w", version + 1)).await,
            Err(Error::Moved { .. })
        ));
        assert!(matches!(
            engine
                .sync(SyncRequest {
                    onto: SyncOnto::Ref(RefName::new("nowhere").unwrap()),
                    ..onto_main("w", version)
                })
                .await,
            Err(Error::RefMoved { now: None })
        ));

        // A workspace whose stack holds a conflict is no base to sync onto.
        let synced = engine.sync(onto_main("x", other)).await.unwrap();
        let conflicted = synced.workspace.head.unwrap();
        assert_eq!(synced.conflicts[0].changeset, synced.rebased[0].1);
        assert_eq!(synced.rebased[0].0, ids[0]);
        assert_eq!(
            refusal(
                engine
                    .sync(SyncRequest {
                        onto: SyncOnto::Changeset(conflicted),
                        ..onto_main("w", version)
                    })
                    .await
            ),
            Refusal::Conflicted {
                changeset: conflicted,
                paths: vec![path("a")],
            }
        );
    });
}

#[test]
fn a_conflict_object_is_read_with_the_rights_of_its_path() {
    run(async {
        let (repo, root) = repository(&[("a", b"a\n")]).await;
        let id = urd_store::RegionId::new("hr").unwrap();
        let mut region = urd_engine::Region::new(id.clone(), path("people"));
        region.readers.insert("ada".to_owned());
        repo.engine.set_region(&region).await.unwrap();
        let engine = repo.engine.clone();
        let ns = urd_store::Namespace::Region(id.clone());
        let (ours, theirs) = (b"ours\n".to_vec(), b"theirs\n".to_vec());
        engine
            .put_contents_in(&ns, vec![ours.clone(), theirs.clone()])
            .await
            .unwrap();
        let info = engine
            .make_workspace(&ws("w"), Some(root), None)
            .await
            .unwrap();
        let (bytes, _) = encoded(&work(root, vec![("people/f", common::write(&ours))], 10));
        let version = engine
            .create_changesets(&ws("w"), vec![bytes], info.version)
            .await
            .unwrap()
            .version;
        let (bytes, landed) = encoded(&work(root, vec![("people/f", common::write(&theirs))], 20));
        let default = WorkspaceName::default_workspace();
        let at = engine.workspace(&default).await.unwrap().unwrap().version;
        engine
            .create_changesets(&default, vec![bytes], at)
            .await
            .unwrap();
        let main = engine.reference(&main_ref()).await.unwrap().unwrap();
        engine
            .move_ref(&main_ref(), landed, main.version)
            .await
            .unwrap();

        let synced = engine.sync(onto_main("w", version)).await.unwrap();
        assert_eq!(synced.conflicts.len(), 1);
        let conflict = synced.conflicts[0].conflict;
        // In the region's namespace, which its readers read, and no other.
        let ada = repo.engine.clone().checked_for("ada");
        let read = ada.read_conflict_in(&ns, conflict).await.unwrap().unwrap();
        assert_eq!(read.id(), conflict);
        assert_eq!((read.base, read.kind), (None, Kind::AddedTwice));
        assert_eq!(
            engine
                .read_conflict_in(&urd_store::Namespace::Public, conflict)
                .await
                .unwrap(),
            None
        );
        let bob = repo.engine.clone().checked_for("bob");
        assert_eq!(
            refusal(bob.read_conflict_in(&ns, conflict).await),
            Refusal::NotReader { region: id }
        );
    });
}

/// Why the other side changed each conflict the tree of `at` holds, by path, as the
/// repository answers it: the ids of its changesets.
async fn whys(engine: &MemEngine, at: ChangesetId) -> Vec<(String, Vec<ChangesetId>)> {
    engine
        .conflicts(at)
        .await
        .unwrap()
        .into_iter()
        .map(|held| {
            let ids = held.why.iter().map(|other| other.id).collect();
            (held.path.as_str().to_owned(), ids)
        })
        .collect()
}

/// The amend of `target`, in the workspace `w` at `version`, that writes `fixed` at `name`.
fn fixing(version: u64, target: ChangesetId, name: &str) -> urd_engine::Amend {
    urd_engine::Amend {
        workspace: ws("w"),
        expected: version,
        onto: Some(main_ref()),
        target,
        edits: [(
            path(name),
            urd_engine::Edit::Put {
                contents: urd_engine::Contents::Bytes(b"fixed\n".to_vec()),
                kind: FileKind::Regular,
            },
        )]
        .into(),
        message: None,
        committer: None,
        agent: None,
    }
}

#[test]
fn a_sync_keeps_why_with_each_conflict_until_an_amend_resolves_it() {
    run(async {
        let (repo, root) = repository(&[("f", NINE), ("k", NINE)]).await;
        let engine = repo.engine.clone();
        let (ours, theirs) = (fifth("5 ours"), fifth("5 theirs"));
        let (_, version) = stack(
            &engine,
            "w",
            root,
            vec![vec![("f", Some(&ours[..]))], vec![("k", Some(&ours[..]))]],
            10,
        )
        .await;
        let on_f = advance(&engine, vec![("f", Some(&theirs[..]))], 20).await;
        let on_k = advance(&engine, vec![("k", Some(&theirs[..]))], 21).await;
        let synced = engine.sync(onto_main("w", version)).await.unwrap();
        let (first, top) = (synced.rebased[0].1, synced.rebased[1].1);
        assert_eq!(synced.conflicts.len(), 2);

        // Kept with the changesets that hold the conflicts, and answered as the sync
        // answered it: by another engine over the same stores too.
        let (f, k) = ("f".to_owned(), "k".to_owned());
        assert_eq!(whys(&engine, first).await, [(f.clone(), vec![on_f])]);
        assert_eq!(
            whys(&engine, top).await,
            [(f.clone(), vec![on_f]), (k.clone(), vec![on_k])]
        );
        let other =
            urd_engine::Engine::open(repo.clock.clone(), repo.objects.clone(), repo.meta.clone())
                .await
                .unwrap();
        let kept = other.conflicts(top).await.unwrap();
        for (one, answered) in kept.iter().zip(&synced.conflicts) {
            assert_eq!(one.conflict, answered.conflict);
            assert_eq!(one.why, answered.about.context.as_deref().unwrap().why);
        }
        assert_eq!(kept[0].why[0].message, "work at 20");

        // A changeset made on them carries it on.
        engine.put_contents(vec![b"g\n".to_vec()]).await.unwrap();
        let (bytes, above) = encoded(&work(top, vec![("g", common::write(b"g\n"))], 30));
        let version = engine
            .create_changesets(&ws("w"), vec![bytes], synced.workspace.version)
            .await
            .unwrap()
            .version;
        assert_eq!(whys(&engine, above).await, whys(&engine, top).await);

        // An amend that resolves one drops its why with it; the other keeps its own, in the
        // changesets rebased above too.
        let amended = engine.amend(fixing(version, first, "f")).await.unwrap();
        assert_eq!(whys(&engine, amended.new).await, []);
        let (carrier, now) = (amended.rebased[0].1, amended.workspace.head.unwrap());
        assert_eq!(whys(&engine, carrier).await, [(k.clone(), vec![on_k])]);
        assert_eq!(whys(&engine, now).await, [(k, vec![on_k])]);

        // The last one resolved: none is left.
        let version = amended.workspace.version;
        let amended = engine.amend(fixing(version, carrier, "k")).await.unwrap();
        assert_eq!(whys(&engine, amended.workspace.head.unwrap()).await, []);
    });
}

/// A repository whose workspace `w` changed `f` as `main` did otherwise, ready to sync: and
/// the sync's request.
async fn ready_to_hold() -> (Repo, SyncRequest) {
    let (repo, root) = repository(&[("f", NINE)]).await;
    let engine = repo.engine.clone();
    let (ours, theirs) = (fifth("5 ours"), fifth("5 theirs"));
    let (_, version) = stack(&engine, "w", root, vec![vec![("f", Some(&ours[..]))]], 10).await;
    advance(&engine, vec![("f", Some(&theirs[..]))], 20).await;
    (repo, onto_main("w", version))
}

#[test]
fn a_record_of_conflicts_without_why_reads_as_no_why() {
    run(async {
        let (repo, request) = ready_to_hold().await;
        let synced = repo.engine.sync(request).await.unwrap();
        let top = synced.workspace.head.unwrap();
        let key = [b"conflicted/1/".as_slice(), top.hash().as_bytes()].concat();
        let with_why = repo.objects.record(&key).await.unwrap().unwrap();

        // The record of a changeset made before syncs kept why: the paths alone. A record is
        // set once: the same sync, in a repository where the changeset it makes has that
        // record already, keeps it.
        let old = urd_types::cbor::encode(&urd_types::cbor::Value::Map(vec![(
            0,
            urd_types::cbor::Value::Array(vec![urd_types::cbor::Value::Text("f".to_owned())]),
        )]))
        .unwrap();
        assert_ne!(with_why, old);
        let (before, request) = ready_to_hold().await;
        before
            .objects
            .set_record(key.clone(), old.clone())
            .await
            .unwrap();
        let again = before.engine.sync(request).await.unwrap();
        assert_eq!(again.workspace.head, Some(top));
        assert_eq!(before.objects.record(&key).await.unwrap(), Some(old));
        let held = before.engine.conflicts(top).await.unwrap();
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].path, path("f"));
        assert_eq!(held[0].conflict, synced.conflicts[0].conflict);
        assert_eq!(held[0].why, []);
        // Its answer said why all the same.
        assert_eq!(
            again.conflicts[0]
                .about
                .context
                .as_deref()
                .unwrap()
                .why
                .len(),
            1
        );
    });
}

/// A file of the model: its contents, one line, or none.
type Model = Option<u8>;

/// The bytes of a file of the model.
fn bytes_of(line: u8) -> Vec<u8> {
    format!("line {line}\n").into_bytes()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// After a sync, a path neither side changed is as it was, one side changed is as that
    /// side made it, both changed the same way is that file, and both changed otherwise is
    /// a conflict that names the base and both sides; the stack keeps its change ids.
    #[test]
    fn a_sync_merges_each_path_as_both_sides_say(
        base in proptest::collection::vec(proptest::option::of(0u8..4), 4),
        stack_changes in proptest::collection::vec(
            proptest::collection::btree_map(0usize..4, proptest::option::of(0u8..4), 1..3),
            1..4,
        ),
        landed in proptest::collection::btree_map(0usize..4, proptest::option::of(4u8..8), 1..4),
    ) {
        run(async move {
            let names = ["p0", "p1", "p2", "p3"];
            let start: Vec<(&str, Vec<u8>)> = base
                .iter()
                .enumerate()
                .filter_map(|(n, line)| line.map(|line| (names[n], bytes_of(line))))
                .collect();
            let files: Vec<(&str, &[u8])> = start
                .iter()
                .map(|(name, bytes)| (*name, &bytes[..]))
                .collect();
            let (repo, root) = repository(&files).await;
            let engine = repo.engine.clone();
            // Each changeset of the stack, its changes valid on the one below.
            let mut now: Vec<Model> = base.clone();
            let mut layers: Vec<Vec<(usize, Model)>> = Vec::new();
            for layer in &stack_changes {
                let valid: Vec<(usize, Model)> = layer
                    .iter()
                    .filter(|&(&n, model)| model.is_some() || now[n].is_some())
                    .filter(|&(&n, model)| *model != now[n])
                    .map(|(&n, model)| (n, *model))
                    .collect();
                if valid.is_empty() {
                    continue;
                }
                for &(n, model) in &valid {
                    now[n] = model;
                }
                layers.push(valid);
            }
            let ours = now;
            let mut theirs = base.clone();
            let mut moved = Vec::new();
            for (&n, &model) in &landed {
                if model.is_some() || theirs[n].is_some() {
                    theirs[n] = model;
                    moved.push((n, model));
                }
            }
            let bodies: Vec<Vec<(usize, Option<Vec<u8>>)>> = layers
                .iter()
                .map(|layer| layer.iter().map(|&(n, m)| (n, m.map(bytes_of))).collect())
                .collect();
            let stacked: Vec<Layer<'_>> = bodies
                .iter()
                .map(|layer| {
                    layer
                        .iter()
                        .map(|(n, bytes)| (names[*n], bytes.as_deref()))
                        .collect()
                })
                .collect();
            let (ids, version) = stack(&engine, "w", root, stacked, 10).await;
            let moved_bodies: Vec<(usize, Option<Vec<u8>>)> =
                moved.iter().map(|&(n, m)| (n, m.map(bytes_of))).collect();
            if !moved_bodies.is_empty() {
                advance(
                    &engine,
                    moved_bodies
                        .iter()
                        .map(|(n, bytes)| (names[*n], bytes.as_deref()))
                        .collect(),
                    100,
                )
                .await;
            }

            let synced = engine.sync(onto_main("w", version)).await.unwrap();
            let Some(head) = synced.workspace.head else {
                panic!("no head");
            };
            let conflicted: BTreeMap<_, _> = synced
                .conflicts
                .iter()
                .map(|found| (found.about.path.clone(), found.conflict))
                .collect();
            for (n, name) in names.iter().enumerate() {
                let (b, o, t) = (base[n], ours[n], theirs[n]);
                let expected = if o == b {
                    Some(t)
                } else if t == b || o == t {
                    Some(o)
                } else {
                    None
                };
                if let Some(model) = expected {
                    assert!(!conflicted.contains_key(&path(name)), "{name}");
                    assert_eq!(file(&engine, head, name).await, model.map(bytes_of), "{name}");
                } else {
                    let conflict = conflict_at(&repo, head, name).await;
                    assert_eq!(conflicted.get(&path(name)), Some(&conflict.id()));
                    let of = |model: Model| model.map(|line| file_of(&bytes_of(line)));
                    assert_eq!(conflict.base, of(b), "{name}");
                    assert_eq!(conflict.ours(), of(o), "{name}");
                    assert_eq!(conflict.theirs(), of(t), "{name}");
                }
            }
            // The stack keeps its change ids, in its order.
            if moved_bodies.is_empty() {
                assert_eq!(synced.rebased, Vec::new());
            } else {
                let olds: Vec<_> = synced.rebased.iter().map(|&(old, _)| old).collect();
                assert_eq!(olds, ids);
                for &(old, new) in &synced.rebased {
                    assert_eq!(
                        read(&engine, new).await.change_id,
                        read(&engine, old).await.change_id
                    );
                }
            }
        });
    }
}
