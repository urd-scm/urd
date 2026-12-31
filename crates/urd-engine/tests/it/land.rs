//! Landing a workspace's stack onto a ref: taken as it is onto a ref that did not move,
//! rebased onto one that did, refused where the two sides touched the same paths, a merge,
//! a snapshot, a path the caller no longer writes or a bound passed; squashed on request;
//! answered the same when sent twice; and many at once, each landed once.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::{BTreeMap, BTreeSet};

use common::rules::check_rules;
use common::{
    EPOCH_MILLIS, Repo, changes, changeset, content, copy, default_ws, encoded, path, put_all,
    refusal, run, write, ws,
};
use urd_derive::{GraphRecord, RootTree, derive};
use urd_engine::state::{RefLogEntry, decode_landed, landed_key};
use urd_engine::{
    ChangesetRefusal, Conflict, ConflictKind, Error, LandLimits, LandRefusal, LandRequest, Landed,
    Moves, RefName, RefRules, Refusal, Region, RepoApi, WorkspaceName,
};
use urd_meta::{MetaBackend, Txn, Write};
use urd_store::{Namespace, ObjectBackend, RegionId};
use urd_types::changeset::{Changeset, FileChange, FileChanges, Person, Timestamp};
use urd_types::id::{ChangeId, ChangesetId};
use urd_types::object::ObjectType;
use urd_types::tree::Entry;

use crate::common::MemEngine;

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// The server's identity in these tests.
fn server() -> Person {
    Person {
        name: "Land Server".to_owned(),
        email: "land@example.com".to_owned(),
    }
}

/// When the lands of these tests happen.
const LAND_MILLIS: i64 = EPOCH_MILLIS + 86_400_000;

/// A repository whose `main` is at a first changeset of `a`, `b`, `README` and `dir/x`, the
/// engine committing as [`server`].
async fn repository() -> (Repo, ChangesetId) {
    let mut repo = Repo::new().await;
    repo.engine = repo.engine.clone().with_committer(server());
    put_all(&repo.engine, &(0..100).map(content).collect::<Vec<_>>()).await;
    let root = changeset(
        &[],
        changes([
            ("a", write(&content(1))),
            ("b", write(&content(2))),
            ("README", write(&content(3))),
            ("dir/x", write(&content(4))),
        ]),
        EPOCH_MILLIS,
    );
    let (bytes, root_id) = encoded(&root);
    let version = repo
        .engine
        .workspace(&default_ws())
        .await
        .unwrap()
        .unwrap()
        .version;
    repo.engine
        .create_changesets(&default_ws(), vec![bytes], version)
        .await
        .unwrap();
    repo.engine
        .make_ref(&main_ref(), root_id, RefRules::default())
        .await
        .unwrap();
    repo.clock.set(LAND_MILLIS);
    (repo, root_id)
}

/// A changeset on `parent` of `files`, at `millis`, with a change id of its own and a
/// message that says `millis`.
fn work(parent: ChangesetId, files: Vec<(&str, FileChange)>, millis: i64) -> Changeset {
    let mut made = changeset(&[parent], changes(files), millis);
    made.message = format!("work at {millis}");
    let mut id = [0; 16];
    id[..8].copy_from_slice(&millis.to_be_bytes());
    made.change_id = Some(ChangeId::from_bytes(id));
    made
}

/// Makes the workspace `name` at `base`, and creates `stack` on it, each changeset given its
/// parent from the one before: their ids, and the workspace's version.
async fn stack<A: RepoApi>(
    api: &A,
    name: &str,
    base: ChangesetId,
    stack: Vec<Vec<(&str, FileChange)>>,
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

/// Moves `main` forward by a changeset of `files` made elsewhere: what landed meanwhile.
async fn advance(engine: &MemEngine, files: Vec<(&str, FileChange)>, millis: i64) -> ChangesetId {
    let now = engine.reference(&main_ref()).await.unwrap().unwrap();
    let (bytes, id) = encoded(&work(now.head, files, millis));
    engine.put_changesets(vec![bytes]).await.unwrap();
    engine.move_ref(&main_ref(), id, now.version).await.unwrap();
    id
}

fn request(name: &str, expected: u64) -> LandRequest {
    LandRequest {
        workspace: ws(name),
        expected,
        onto: main_ref(),
        squash: false,
        message: None,
        agent: None,
    }
}

/// The refusal of a land, which must be one of a land.
fn land_refusal(result: Result<Landed, Error>) -> LandRefusal {
    match refusal(result) {
        Refusal::Land(why) => common::without_context(*why),
        other => panic!("not a refusal of a land: {other:?}"),
    }
}

/// The entry at `path` in the tree of `at`.
async fn entry(engine: &MemEngine, at: ChangesetId, file: &str) -> Option<Entry> {
    engine.entry(at, &path(file)).await.unwrap()
}

/// Whether the tree of `at` has a file of contents `n` at `file`.
async fn holds(engine: &MemEngine, at: ChangesetId, file: &str, n: u64) -> bool {
    match entry(engine, at, file).await {
        Some(Entry::File { content: found, .. }) => {
            found == urd_types::id::ContentId::of(&content(n))
        }
        _ => false,
    }
}

/// The patch id of changeset `id`, which is inline.
async fn patch_id(engine: &MemEngine, id: ChangesetId) -> urd_types::id::PatchId {
    let changeset = engine.changesets(&[id]).await.unwrap().remove(0).unwrap();
    changeset.patch_id(|_| None).unwrap()
}

#[test]
fn a_land_onto_a_ref_that_did_not_move_takes_the_stack_as_it_is() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![
                vec![("a", write(&content(10)))],
                vec![("new/file", write(&content(11)))],
            ],
            EPOCH_MILLIS + 10,
        )
        .await;
        let before = engine.reference(&main_ref()).await.unwrap().unwrap();
        let landed = engine.land(request("w", version)).await.unwrap();
        assert_eq!(landed.before, before);
        assert_eq!(landed.landed, vec![(ids[0], ids[0]), (ids[1], ids[1])]);
        assert!(!landed.squashed && !landed.up_to_date());
        assert_eq!(landed.tip(), Some(ids[1]));
        assert_eq!(landed.after.head, ids[1]);
        assert!(landed.after.version > before.version);
        let now = engine.reference(&main_ref()).await.unwrap().unwrap();
        assert_eq!(now, landed.after);
        let info = engine.workspace_info(&ws("w")).await.unwrap().unwrap();
        assert_eq!(info.head, Some(ids[1]));
        assert_eq!(info.base, Some(ids[1]), "its stack is in the ref now");
        assert_eq!(info.workspace(), landed.workspace);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one land, then each part of what it made checked"
)]
fn a_land_onto_a_ref_moved_by_disjoint_work_rebases_the_stack() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![
                vec![("a", write(&content(10)))],
                vec![
                    ("a", write(&content(12))),
                    ("new/file", write(&content(11))),
                ],
            ],
            EPOCH_MILLIS + 10,
        )
        .await;
        let upstream = advance(engine, vec![("b", write(&content(20)))], EPOCH_MILLIS + 20).await;
        let before = engine.reference(&main_ref()).await.unwrap().unwrap();
        let landed = engine.land(request("w", version)).await.unwrap();
        assert_eq!(landed.before, before);
        assert_eq!(landed.landed.len(), 2);
        let originals: Vec<_> = landed
            .landed
            .iter()
            .map(|(original, _)| *original)
            .collect();
        assert_eq!(originals, ids);
        let mut parent = upstream;
        for (original, made) in &landed.landed {
            assert_ne!(original, made, "rebased, so another changeset");
            let old = engine
                .changesets(&[*original])
                .await
                .unwrap()
                .remove(0)
                .unwrap();
            let new = engine
                .changesets(&[*made])
                .await
                .unwrap()
                .remove(0)
                .unwrap();
            assert_eq!(new.parents, vec![parent]);
            assert_eq!(new.author, old.author);
            assert_eq!(new.author_time, old.author_time);
            assert_eq!(new.message, old.message);
            assert_eq!(new.change_id, old.change_id);
            assert_eq!(new.provenance, old.provenance);
            assert_eq!(new.extra, old.extra);
            assert_eq!(new.committer, Some(server()));
            assert_eq!(
                new.commit_time,
                Some(Timestamp {
                    millis: LAND_MILLIS,
                    offset_minutes: 0
                })
            );
            assert_eq!(new.signature, None);
            assert_eq!(
                patch_id(engine, *made).await,
                patch_id(engine, *original).await
            );
            parent = *made;
        }
        let tip = landed.tip().unwrap();
        assert_eq!(landed.after.head, tip);
        assert!(holds(engine, tip, "a", 12).await);
        assert!(
            holds(engine, tip, "b", 20).await,
            "what landed before stays"
        );
        assert!(holds(engine, tip, "new/file", 11).await);
        assert!(holds(engine, tip, "README", 3).await);
        let info = engine.workspace_info(&ws("w")).await.unwrap().unwrap();
        assert_eq!((info.head, info.base), (Some(tip), Some(tip)));
        assert_eq!(info.version, landed.workspace.version);
        // The log of the ref says who landed what, and each changeset has its record.
        let state = check_rules(&repo.objects, &repo.meta).await.unwrap();
        let (revision, last) = state.ref_logs["main"].last().unwrap();
        assert_eq!(*revision, landed.after.version);
        let RefLogEntry::Land(land) = last else {
            panic!("not a land: {last:?}");
        };
        assert_eq!((land.before, land.after), (upstream, tip));
        assert_eq!(land.previous, before.version);
        assert_eq!(land.lands.len(), 1);
        assert_eq!(land.lands[0].workspace, ws("w"));
        assert_eq!(land.lands[0].version, version);
        assert_eq!(land.lands[0].pairs, landed.landed);
        assert!(!land.lands[0].squashed);
        for (original, made) in &landed.landed {
            let key = landed_key(*original);
            let read = repo.meta.get(&key).await.unwrap().value.unwrap();
            assert_eq!(decode_landed(&key, &read.value), Ok(*made));
        }
        // The workspace's log says it landed.
        let log = engine.workspace_log(&ws("w"), None, 10).await.unwrap();
        let newest = &log.entries[0];
        assert_eq!(newest.version, landed.workspace.version);
        assert_eq!(newest.moved.after, Some(tip));
        assert_eq!(newest.moved.before, Some(ids[1]));
        assert_eq!(newest.moved.previous, Some(version));
        assert_eq!(newest.moved.cause, urd_engine::state::Cause::Landed);
    });
}

#[test]
fn overlapping_paths_are_refused_with_their_kinds_and_nothing_moves() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let (_, version) = stack(
            engine,
            "w",
            root,
            vec![
                vec![("a", write(&content(10))), ("b", write(&content(11)))],
                vec![
                    ("README.md", write(&content(12))),
                    ("dir2", write(&content(13))),
                    ("e/f", write(&content(14))),
                    ("ok", write(&content(15))),
                    ("readme", write(&content(16))),
                    ("con.txt", write(&content(17))),
                ],
            ],
            EPOCH_MILLIS + 10,
        )
        .await;
        let both = advance(engine, vec![("a", write(&content(20)))], EPOCH_MILLIS + 20).await;
        let deleted = advance(engine, vec![("b", FileChange::Delete)], EPOCH_MILLIS + 21).await;
        let nested = advance(
            engine,
            vec![("dir2/y", write(&content(22))), ("e", write(&content(23)))],
            EPOCH_MILLIS + 22,
        )
        .await;
        let case = advance(
            engine,
            vec![("Readme.md", write(&content(24)))],
            EPOCH_MILLIS + 23,
        )
        .await;
        let before = engine.reference(&main_ref()).await.unwrap().unwrap();
        let LandRefusal::Conflicts(conflicts) =
            land_refusal(engine.land(request("w", version)).await)
        else {
            panic!("not conflicts");
        };
        let conflict = |file: &str, kind, landed: Vec<ChangesetId>| Conflict {
            path: path(file),
            kind,
            landed,
            tried: Vec::new(),
            context: None,
        };
        assert_eq!(
            conflicts,
            vec![
                conflict(
                    "README.md",
                    ConflictKind::Case {
                        other: path("Readme.md")
                    },
                    vec![case]
                ),
                conflict("a", ConflictKind::BothChanged, vec![both]),
                conflict("b", ConflictKind::DeleteChange, vec![deleted]),
                conflict("con.txt", ConflictKind::Reserved, vec![]),
                conflict("dir2", ConflictKind::Nested, vec![nested]),
                conflict("e/f", ConflictKind::Nested, vec![nested]),
                conflict(
                    "readme",
                    ConflictKind::Case {
                        other: path("README")
                    },
                    vec![]
                ),
            ]
        );
        assert_eq!(
            engine.reference(&main_ref()).await.unwrap().unwrap(),
            before
        );
        assert_eq!(
            engine.workspace(&ws("w")).await.unwrap().unwrap().version,
            version
        );
        let state = check_rules(&repo.objects, &repo.meta).await.unwrap();
        assert!(state.landed.is_empty());
    });
}

#[test]
fn a_stack_with_a_merge_is_refused() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let (side, _) = stack(
            engine,
            "side",
            root,
            vec![vec![("s", write(&content(30)))]],
            5,
        )
        .await;
        let (ids, version) =
            stack(engine, "w", root, vec![vec![("w", write(&content(31)))]], 6).await;
        let merge = changeset(&[ids[0], side[0]], changes([("m", write(&content(32)))]), 7);
        let (bytes, merge_id) = encoded(&merge);
        let created = engine
            .create_changesets(&ws("w"), vec![bytes], version)
            .await
            .unwrap();
        assert_eq!(
            land_refusal(engine.land(request("w", created.version)).await),
            LandRefusal::StackHasMerge { id: merge_id }
        );
    });
}

#[test]
fn a_snapshot_in_the_stack_is_refused() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        // No creation makes a snapshot known: it is made known by hand, as a later version
        // of the repository may.
        let mut snapshot = changeset(&[root], changes([("s", write(&content(40)))]), 9);
        snapshot.snapshot = true;
        let (bytes, id) = encoded(&snapshot);
        repo.objects
            .put(ObjectType::Changeset, id.hash(), bytes)
            .await
            .unwrap();
        derive::<RootTree, _>(&repo.objects, id).await.unwrap();
        derive::<GraphRecord, _>(&repo.objects, id).await.unwrap();
        repo.meta
            .txn(Txn::new(
                Vec::new(),
                vec![Write::Put(urd_engine::state::index_key(id), Vec::new())],
            ))
            .await
            .unwrap();
        let info = engine
            .make_workspace(&ws("snap"), Some(id), None)
            .await
            .unwrap();
        assert_eq!(
            land_refusal(engine.land(request("snap", info.version)).await),
            LandRefusal::Snapshot { id }
        );
    });
}

#[test]
fn a_path_the_caller_no_longer_writes_is_refused_by_the_regions_at_land_time() {
    run(async {
        let (repo, root) = repository().await;
        let owner = &repo.engine;
        let region = |writers: &[&str]| {
            Region::new(RegionId::new("ops").unwrap(), path("ops")).writing(writers.to_vec())
        };
        owner.set_region(&region(&["ada", "bob"])).await.unwrap();
        let ada = owner.clone().checked_for("ada");
        let ns = Namespace::Region(RegionId::new("ops").unwrap());
        ada.put_contents_in(&ns, vec![content(50)]).await.unwrap();
        let (ids, version) = stack(
            &ada,
            "ada-w",
            root,
            vec![vec![("ops/deploy", write(&content(50)))]],
            11,
        )
        .await;
        owner.set_region(&region(&["bob"])).await.unwrap();
        let not_writer = Refusal::Changeset {
            index: 0,
            id: ids[0],
            why: Box::new(ChangesetRefusal::NotWriter {
                path: path("ops/deploy"),
                region: RegionId::new("ops").unwrap(),
            }),
        };
        // Landed as it is, onto a ref that did not move.
        assert_eq!(
            refusal(ada.land(request("ada-w", version)).await),
            not_writer
        );
        // Rebased.
        advance(owner, vec![("b", write(&content(51)))], 12).await;
        assert_eq!(
            refusal(ada.land(request("ada-w", version)).await),
            not_writer
        );
        let landed = repo
            .meta
            .scan(
                urd_meta::KeyRange::prefix(urd_engine::state::LANDED_PREFIX),
                10,
            )
            .await
            .unwrap();
        assert_eq!(landed.value.len(), 0, "no land record");
        // A writer lands it.
        owner.set_region(&region(&["ada", "bob"])).await.unwrap();
        let landed = ada.land(request("ada-w", version)).await.unwrap();
        assert_eq!(landed.landed.len(), 1);
    });
}

#[test]
fn a_land_is_bounded_in_the_size_of_a_file_and_in_files() {
    run(async {
        let (repo, root) = repository().await;
        let engine = repo.engine.clone().with_land_limits(LandLimits {
            max_file_bytes: 12,
            max_files: 3,
            ..LandLimits::default()
        });
        let large = b"thirteen bytes".to_vec();
        engine.put_contents(vec![large.clone()]).await.unwrap();
        let (ids, version) = stack(
            &engine,
            "large",
            root,
            vec![vec![("big", write(&large))]],
            13,
        )
        .await;
        assert_eq!(
            land_refusal(engine.land(request("large", version)).await),
            LandRefusal::FileTooLarge {
                id: ids[0],
                path: path("big"),
                size: 14,
                max: 12,
            }
        );
        let (_, version) = stack(
            &engine,
            "many",
            root,
            vec![
                vec![("f1", write(&content(1))), ("f2", write(&content(2)))],
                vec![("f3", write(&content(3))), ("f4", write(&content(4)))],
            ],
            14,
        )
        .await;
        assert_eq!(
            land_refusal(engine.land(request("many", version)).await),
            LandRefusal::TooManyFiles { count: 4, max: 3 }
        );
    });
}

#[test]
fn a_squashed_stack_lands_as_one_changeset_of_its_net_changes() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![
                vec![("a", write(&content(10))), ("tmp", write(&content(11)))],
                vec![("tmp", FileChange::Delete), ("b", write(&content(12)))],
                vec![("c/d", write(&content(13)))],
            ],
            EPOCH_MILLIS + 10,
        )
        .await;
        let upstream = advance(engine, vec![("z", write(&content(20)))], EPOCH_MILLIS + 20).await;
        let landed = engine
            .land(LandRequest {
                squash: true,
                ..request("w", version)
            })
            .await
            .unwrap();
        assert!(landed.squashed);
        let tip = landed.tip().unwrap();
        assert_eq!(
            landed.landed,
            ids.iter().map(|id| (*id, tip)).collect::<Vec<_>>()
        );
        let first = engine
            .changesets(&[ids[0]])
            .await
            .unwrap()
            .remove(0)
            .unwrap();
        let squashed = engine.changesets(&[tip]).await.unwrap().remove(0).unwrap();
        assert_eq!(squashed.parents, vec![upstream]);
        assert_eq!(squashed.author, first.author);
        assert_eq!(squashed.author_time, first.author_time);
        assert_eq!(squashed.change_id, first.change_id);
        assert_eq!(squashed.committer, Some(server()));
        assert_eq!(
            squashed.message,
            format!(
                "work at {}\n\nwork at {}\n\nwork at {}",
                EPOCH_MILLIS + 10,
                EPOCH_MILLIS + 11,
                EPOCH_MILLIS + 12
            )
        );
        assert_eq!(
            squashed.file_changes,
            FileChanges::Inline(changes([
                ("a", write(&content(10))),
                ("b", write(&content(12))),
                ("c/d", write(&content(13))),
            ]))
        );
        assert!(holds(engine, tip, "z", 20).await);
        // With a message of its own.
        let (_, version) = stack(
            engine,
            "w2",
            tip,
            vec![vec![("q", write(&content(14)))]],
            EPOCH_MILLIS + 30,
        )
        .await;
        let landed = engine
            .land(LandRequest {
                squash: true,
                message: Some("one change".to_owned()),
                ..request("w2", version)
            })
            .await
            .unwrap();
        let squashed = engine
            .changesets(&[landed.tip().unwrap()])
            .await
            .unwrap()
            .remove(0)
            .unwrap();
        assert_eq!(squashed.message, "one change");
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_land_sent_twice_answers_the_same() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let (_, version) = stack(
            engine,
            "w",
            root,
            vec![vec![("a", write(&content(10)))]],
            10,
        )
        .await;
        advance(engine, vec![("b", write(&content(20)))], 20).await;
        let first = engine.land(request("w", version)).await.unwrap();
        // Other lands after it change nothing of its answer.
        let (_, other) = stack(
            engine,
            "o",
            root,
            vec![vec![("o", write(&content(21)))]],
            30,
        )
        .await;
        engine.land(request("o", other)).await.unwrap();
        repo.clock.set(LAND_MILLIS + 1000);
        assert_eq!(engine.land(request("w", version)).await.unwrap(), first);
        // A version that this land did not move from is a lost race.
        match engine.land(request("w", version + 1)).await {
            Err(Error::Moved { now }) => assert_eq!(now, Some(first.workspace)),
            other => panic!("not moved: {other:?}"),
        }
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn an_empty_stack_is_up_to_date_and_moves_nothing() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let info = engine
            .make_workspace(&ws("w"), Some(root), None)
            .await
            .unwrap();
        let landed = engine.land(request("w", info.version)).await.unwrap();
        let now = engine.reference(&main_ref()).await.unwrap().unwrap();
        assert!(landed.up_to_date());
        assert_eq!((landed.before, landed.after), (now.clone(), now));
        assert_eq!(landed.workspace, info.workspace());
        // Behind the ref: up to date too.
        advance(engine, vec![("b", write(&content(20)))], 20).await;
        let landed = engine.land(request("w", info.version)).await.unwrap();
        assert!(landed.up_to_date());
        assert_eq!(
            engine.workspace(&ws("w")).await.unwrap(),
            Some(info.workspace())
        );
    });
}

#[test]
fn a_land_names_a_workspace_at_the_version_read_and_a_ref_that_is_there() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let (_, version) = stack(
            engine,
            "w",
            root,
            vec![vec![("a", write(&content(10)))]],
            10,
        )
        .await;
        match engine.land(request("w", version - 1)).await {
            Err(Error::Moved { now }) => {
                assert_eq!(now.map(|now| now.version), Some(version));
            }
            other => panic!("not moved: {other:?}"),
        }
        match engine
            .land(LandRequest {
                onto: RefName::new("nowhere").unwrap(),
                ..request("w", version)
            })
            .await
        {
            Err(Error::RefMoved { now: None }) => {}
            other => panic!("not a missing ref: {other:?}"),
        }
        match engine.land(request("nobody", 1)).await {
            Err(Error::Moved { now: None }) => {}
            other => panic!("not a missing workspace: {other:?}"),
        }
    });
}

#[test]
fn a_changeset_that_landed_already_does_not_land_again() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![vec![("a", write(&content(10)))]],
            10,
        )
        .await;
        advance(engine, vec![("b", write(&content(20)))], 20).await;
        let landed = engine.land(request("w", version)).await.unwrap();
        // The same changeset, from another workspace, after the ref moved back.
        let info = engine
            .make_workspace(&ws("again"), Some(ids[0]), None)
            .await
            .unwrap();
        let now = engine.reference(&main_ref()).await.unwrap().unwrap();
        assert_eq!(now.rules.moves, Moves::Forward);
        let back = RefName::new("back").unwrap();
        engine
            .make_ref(
                &back,
                root,
                RefRules {
                    moves: Moves::Anywhere,
                    ..RefRules::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            land_refusal(
                engine
                    .land(LandRequest {
                        onto: back,
                        ..request("again", info.version)
                    })
                    .await
            ),
            LandRefusal::AlreadyLanded {
                id: ids[0],
                landed: landed.landed[0].1,
            }
        );
    });
}

#[test]
fn a_copy_is_re_pointed_at_the_same_path_in_the_new_parent() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![vec![("a-copy", copy(&content(1), "a", root))]],
            10,
        )
        .await;
        let upstream = advance(engine, vec![("b", write(&content(20)))], 20).await;
        let landed = engine.land(request("w", version)).await.unwrap();
        let made = engine
            .changesets(&[landed.tip().unwrap()])
            .await
            .unwrap()
            .remove(0)
            .unwrap();
        assert_eq!(made.parents, vec![upstream]);
        assert_eq!(
            made.file_changes,
            FileChanges::Inline(changes([("a-copy", copy(&content(1), "a", upstream))]))
        );
        assert_ne!(landed.landed[0], (ids[0], ids[0]));
        // A copy whose source the ref removed is a conflict.
        let (_, version) = stack(
            engine,
            "w2",
            landed.tip().unwrap(),
            vec![vec![(
                "b-copy",
                copy(&content(20), "b", landed.tip().unwrap()),
            )]],
            30,
        )
        .await;
        let removed = advance(engine, vec![("b", FileChange::Delete)], 40).await;
        assert_eq!(
            land_refusal(engine.land(request("w2", version)).await),
            LandRefusal::Conflicts(vec![Conflict {
                path: path("b"),
                kind: ConflictKind::DeleteChange,
                landed: vec![removed],
                tried: Vec::new(),
                context: None,
            }])
        );
    });
}

/// A copy names the changeset it was copied from, which a rebase changes; the patch id
/// writes that source by its parent's place, so the landed copy keeps it.
#[test]
fn a_clean_rebase_of_a_changeset_with_a_copy_keeps_its_patch_id() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let (ids, version) = stack(
            engine,
            "w",
            root,
            vec![vec![("a-copy", copy(&content(1), "a", root))]],
            10,
        )
        .await;
        advance(engine, vec![("b", write(&content(20)))], 20).await;
        let landed = engine.land(request("w", version)).await.unwrap();
        assert_eq!(
            patch_id(engine, landed.tip().unwrap()).await,
            patch_id(engine, ids[0]).await
        );
    });
}

/// Lands one stack of one file per task, `tasks` tasks at once on a runtime of four
/// threads, each on its own workspace: the answers, by task.
fn land_at_once(
    repo: &Repo,
    root: ChangesetId,
    files: &[String],
) -> Vec<(Vec<ChangesetId>, Result<Landed, Error>)> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_time()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut prepared = Vec::new();
        for (n, file) in files.iter().enumerate() {
            let name = format!("w{n}");
            let number = u64::try_from(n).unwrap();
            let (ids, version) = stack(
                &repo.engine,
                &name,
                root,
                vec![vec![(file.as_str(), write(&content(number)))]],
                1000 + i64::try_from(n).unwrap(),
            )
            .await;
            prepared.push((name, ids, version));
        }
        let mut tasks = Vec::new();
        for (name, ids, version) in prepared {
            let engine = repo.engine.clone();
            tasks.push(tokio::spawn(async move {
                (ids, engine.land(request(&name, version)).await)
            }));
        }
        let mut answers = Vec::new();
        for task in tasks {
            answers.push(task.await.unwrap());
        }
        answers
    })
}

#[test]
fn lands_at_once_of_disjoint_stacks_all_land_each_once() {
    let (repo, root) = run(repository());
    let files: Vec<String> = (0..12).map(|n| format!("many/f{n}")).collect();
    let answers = land_at_once(&repo, root, &files);
    run(async {
        let head = repo
            .engine
            .reference(&main_ref())
            .await
            .unwrap()
            .unwrap()
            .head;
        for (n, (ids, answer)) in answers.iter().enumerate() {
            let landed = answer.as_ref().unwrap();
            assert_eq!(landed.landed.len(), 1);
            assert_eq!(landed.landed[0].0, ids[0]);
            assert!(holds(&repo.engine, head, &files[n], u64::try_from(n).unwrap()).await);
        }
        let state = check_rules(&repo.objects, &repo.meta).await.unwrap();
        let landed: BTreeSet<ChangesetId> = state.landed.keys().copied().collect();
        let sent: BTreeSet<ChangesetId> = answers.iter().map(|(ids, _)| ids[0]).collect();
        assert_eq!(landed, sent);
    });
}

#[test]
fn lands_at_once_of_overlapping_stacks_miss_exactly_those_refused() {
    let (repo, root) = run(repository());
    // Two tasks on each file.
    let files: Vec<String> = (0..12).map(|n| format!("pairs/f{}", n / 2)).collect();
    let answers = land_at_once(&repo, root, &files);
    run(async {
        let head = repo
            .engine
            .reference(&main_ref())
            .await
            .unwrap()
            .unwrap()
            .head;
        let mut won = BTreeMap::new();
        for (n, (ids, answer)) in answers.iter().enumerate() {
            match answer {
                Ok(landed) => {
                    assert_eq!(landed.landed[0].0, ids[0]);
                    assert!(
                        won.insert(files[n].clone(), n).is_none(),
                        "both of a pair landed"
                    );
                }
                Err(Error::Refused(Refusal::Land(why))) => match &**why {
                    LandRefusal::Conflicts(conflicts) => {
                        assert_eq!(conflicts.len(), 1);
                        assert_eq!(conflicts[0].path, path(&files[n]));
                        assert_eq!(conflicts[0].kind, ConflictKind::BothChanged);
                    }
                    other => panic!("refused otherwise: {other:?}"),
                },
                Err(error) => panic!("failed: {error}"),
            }
        }
        assert_eq!(won.len(), 6, "one of each pair landed");
        for (file, n) in &won {
            assert!(holds(&repo.engine, head, file, u64::try_from(*n).unwrap()).await);
        }
        let state = check_rules(&repo.objects, &repo.meta).await.unwrap();
        assert_eq!(state.landed.len(), 6);
    });
}

#[test]
fn a_batch_lands_its_members_in_one_transaction_and_refuses_one_alone() {
    run(async {
        let (repo, root) = repository().await;
        let engine = &repo.engine;
        let (_, v1) = stack(
            engine,
            "w1",
            root,
            vec![vec![("one", write(&content(1)))]],
            1,
        )
        .await;
        let (_, v2) = stack(
            engine,
            "w2",
            root,
            vec![vec![("one", write(&content(2)))]],
            2,
        )
        .await;
        let (_, v3) = stack(
            engine,
            "w3",
            root,
            vec![vec![("three", write(&content(3)))]],
            3,
        )
        .await;
        let (_, v4) = stack(
            engine,
            "w4",
            root,
            vec![vec![("four", write(&content(4)))]],
            4,
        )
        .await;
        let before = engine.reference(&main_ref()).await.unwrap().unwrap();
        let member = |name: &str, version| {
            urd_engine::LandMember::new(
                engine.clone().acting_for(name.to_owned()),
                request(name, version),
            )
        };
        let answers = engine
            .land_batch(
                &main_ref(),
                vec![
                    member("w1", v1),
                    // Conflicts with the member before it.
                    member("w2", v2),
                    // Stale.
                    member("w3", v3 - 1),
                    member("w4", v4),
                ],
            )
            .await;
        let answers: Vec<_> = answers
            .into_iter()
            .map(|outcome| outcome.answer().unwrap())
            .collect();
        let [first, second, third, fourth] = <[_; 4]>::try_from(answers).unwrap();
        let first = first.unwrap();
        let fourth = fourth.unwrap();
        assert!(matches!(
            second,
            Err(Error::Refused(Refusal::Land(why))) if matches!(&*why, LandRefusal::Conflicts(c) if c[0].path == path("one"))
        ));
        assert!(matches!(third, Err(Error::Moved { .. })));
        assert_eq!(first.before, before);
        assert_eq!(first.after, fourth.after, "one transaction");
        assert_eq!(first.after.head, fourth.tip().unwrap());
        assert_eq!(
            engine
                .changesets(&[fourth.tip().unwrap()])
                .await
                .unwrap()
                .remove(0)
                .unwrap()
                .parents,
            vec![first.tip().unwrap()]
        );
        let state = check_rules(&repo.objects, &repo.meta).await.unwrap();
        let (_, last) = state.ref_logs["main"].last().unwrap();
        let RefLogEntry::Land(land) = last else {
            panic!("not a land");
        };
        let who: Vec<_> = land.lands.iter().map(|one| one.workspace.clone()).collect();
        assert_eq!(who, vec![ws("w1"), ws("w4")]);
        assert_eq!(land.lands[0].by.as_deref(), Some("w1"));
        assert_eq!(state.ref_logs["main"].len(), 2, "made, then one land");
    });
}

#[test]
fn the_state_of_a_land_decodes_only_as_it_is_written() {
    use urd_engine::state::{LandEntry, RefLand, RefMove, StateProblem};
    let id = |n: u8| ChangesetId::from_hash(urd_types::Hash::from_bytes([n; 32]));
    let land = RefLand {
        before: id(1),
        after: id(3),
        millis: 5,
        previous: 7,
        lands: vec![LandEntry {
            by: Some("ada".to_owned()),
            workspace: WorkspaceName::new("w").unwrap(),
            version: 6,
            pairs: vec![(id(2), id(3))],
            squashed: true,
            merged: Vec::new(),
            agent: None,
        }],
    };
    let bytes = land.encode();
    let mut expected = vec![0xa6, 0x00, 0x58, 0x20];
    expected.extend([1; 32]);
    expected.extend([0x01, 0x58, 0x20]);
    expected.extend([3; 32]);
    expected.extend([0x02, 0x05, 0x03, 0x02, 0x04, 0x07, 0x05, 0x81, 0xa5]);
    expected.extend([0x00, 0x63, b'a', b'd', b'a', 0x01, 0x61, b'w', 0x02, 0x06]);
    expected.extend([0x03, 0x81, 0x82, 0x58, 0x20]);
    expected.extend([2; 32]);
    expected.extend([0x58, 0x20]);
    expected.extend([3; 32]);
    expected.extend([0x04, 0xf5]);
    assert_eq!(bytes, expected);
    assert_eq!(
        RefLogEntry::decode(b"k", &bytes),
        Ok(RefLogEntry::Land(land.clone()))
    );
    // A move is read as a move.
    let moved = RefMove {
        before: Some(id(1)),
        after: id(2),
        millis: 3,
        cause: urd_engine::state::RefCause::Moved,
    };
    assert_eq!(
        RefLogEntry::decode(b"k", &moved.encode()),
        Ok(RefLogEntry::Move(moved))
    );
    // `false` is never written.
    let mut unsquashed = land.clone();
    unsquashed.lands[0].squashed = false;
    let written = unsquashed.encode();
    assert_eq!(written.len(), bytes.len() - 2);
    assert_eq!(written[written.len() - 33], 0x20);
    let wrong = [&bytes[..bytes.len() - 1], &[0xf4]].concat();
    assert_eq!(
        RefLogEntry::decode(b"k", &wrong).map(drop),
        Err(urd_engine::state::StateError {
            key: b"k".to_vec(),
            problem: StateProblem::NotCanonical,
        })
    );
    // No land is no entry.
    let mut none = land;
    none.lands.clear();
    assert!(RefLogEntry::decode(b"k", &none.encode()).is_err());
    // The key of a record of a land.
    assert_eq!(landed_key(id(9)), [&b"landed/"[..], &[9; 32]].concat());
}

#[test]
fn the_entry_of_a_land_by_an_agent_names_it_after_the_rest_and_strictly() {
    use urd_engine::state::{LandEntry, RefLand};
    use urd_types::agent::{Agent, AgentId, AgentProgram, Model};
    let id = |n: u8| ChangesetId::from_hash(urd_types::Hash::from_bytes([n; 32]));
    let entry = |agent| RefLand {
        before: id(1),
        after: id(3),
        millis: 5,
        previous: 7,
        lands: vec![LandEntry {
            by: Some("ada".to_owned()),
            workspace: WorkspaceName::new("w").unwrap(),
            version: 6,
            pairs: vec![(id(2), id(3))],
            squashed: false,
            merged: Vec::new(),
            agent,
        }],
    };
    let person = entry(None).encode();
    let full = entry(Some(Agent {
        model: Model::new("acme,large,2.1").unwrap(),
        id: Some(AgentId::new("run-7").unwrap()),
        program: Some(AgentProgram::new("acme-cli/3.1").unwrap()),
    }));
    let bytes = full.encode();
    // The entry of the land, a map of four fields then five: the agent last.
    let starts = |bytes: &[u8], head: u8| {
        bytes
            .windows(6)
            .any(|window| window == [head, 0x00, 0x63, b'a', b'd', b'a'])
    };
    assert!(starts(&person, 0xa4), "{person:02x?}");
    assert!(starts(&bytes, 0xa5), "{bytes:02x?}");
    let mut tail = vec![0x06, 0xa3, 0x00, 0x6e];
    tail.extend(b"acme,large,2.1");
    tail.extend([0x01, 0x65]);
    tail.extend(b"run-7");
    tail.extend([0x02, 0x6c]);
    tail.extend(b"acme-cli/3.1");
    assert!(bytes.ends_with(&tail), "{bytes:02x?}");
    assert_eq!(
        RefLogEntry::decode(b"k", &bytes),
        Ok(RefLogEntry::Land(full.clone()))
    );
    // The model alone.
    let alone = entry(Some(Agent::of(Model::new("example,base,1.0").unwrap())));
    let mut tail = vec![0x06, 0xa1, 0x00, 0x70];
    tail.extend(b"example,base,1.0");
    assert!(alone.encode().ends_with(&tail));
    assert_eq!(
        RefLogEntry::decode(b"k", &alone.encode()),
        Ok(RefLogEntry::Land(alone))
    );
    // A model that breaks its form, or fields out of order, are refused.
    let bad = [&bytes[..bytes.len() - tail_len(&full)], &{
        let mut bad = vec![0x06, 0xa1, 0x00, 0x6a];
        bad.extend(b"acme,large");
        bad
    }]
    .concat();
    assert!(RefLogEntry::decode(b"k", &bad).is_err());
    let swapped = [&bytes[..bytes.len() - tail_len(&full)], &{
        let mut swapped = vec![0x06, 0xa2, 0x01, 0x65];
        swapped.extend(b"run-7");
        swapped.extend([0x00, 0x6e]);
        swapped.extend(b"acme,large,2.1");
        swapped
    }]
    .concat();
    assert!(RefLogEntry::decode(b"k", &swapped).is_err());
}

/// The length of the agent's field at the end of the encoded `land`, with its key.
fn tail_len(land: &urd_engine::state::RefLand) -> usize {
    let mut without = land.clone();
    without.lands[0].agent = None;
    // The map's head is one byte either way: the lengths differ by the field alone.
    land.encode().len() - without.encode().len()
}
