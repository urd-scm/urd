//! Creating changesets: what a creation writes, the rule of the version and the retry, and
//! each refusal, made by hand with its exact error.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;

use common::stores::Swapped;
use common::{
    Clock, EPOCH_MILLIS, MemEngine, Repo, build_changes, changes, changeset, content, copy,
    default_ws, encoded, path, put_all, refusal, refused, run, tree_refused, write, ws,
};
use urd_derive::{GraphRecord, Refusal as TreeRefusal, RootTree, derive};
use urd_engine::state::{
    Cause, Move, WorkspaceRecord, encode_workspace, index_key, log_prefix, workspace_key,
};
use urd_engine::{
    ChangesetRefusal, Created, Damage, Engine, Error, MAX_BATCH, Refusal, RepoApi, Workspace,
    WorkspaceName,
};
use urd_meta::{MemMeta, append_key};
use urd_store::{MemObjects, ObjectBackend, ObjectBackendExt, Stored};
use urd_types::Hash;
use urd_types::changeset::{
    Changeset, FileChange, FileChangeList, FileChanges, FileKind, check_file_changes,
};
use urd_types::frame::MAX_PAYLOAD_LEN;
use urd_types::id::{ChangesetId, ContentId, FileChangeListId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::RepoPath;
use urd_types::shard::ReadError;

/// Puts the contents `bytes` through the engine.
async fn put(engine: &MemEngine, bytes: &[&[u8]]) {
    let contents = bytes.iter().map(|b| b.to_vec()).collect();
    engine.put_contents(contents).await.unwrap();
}

/// Creates `batch` on `workspace`, expecting `expected`.
async fn create(
    engine: &MemEngine,
    workspace: &WorkspaceName,
    batch: &[&Changeset],
    expected: u64,
) -> Result<Created, Error> {
    let batch = batch.iter().map(|c| c.to_bytes()).collect();
    engine.create_changesets(workspace, batch, expected).await
}

fn id_of(changeset: &Changeset) -> ChangesetId {
    encoded(changeset).1
}

/// The lost race in `result`: the workspace it gives.
fn moved(result: Result<Created, Error>) -> Option<Workspace> {
    match result {
        Err(Error::Moved { now }) => now,
        other => panic!("not a lost race: {other:?}"),
    }
}

/// A repository whose default workspace is at a changeset that writes `files`.
async fn with_files(files: &[(&str, &[u8])]) -> (Repo, ChangesetId, Created) {
    let repo = Repo::new().await;
    put(
        &repo.engine,
        &files.iter().map(|(_, b)| *b).collect::<Vec<_>>(),
    )
    .await;
    let base = changeset(&[], changes(files.iter().map(|(p, b)| (*p, write(b)))), 1);
    let created = create(&repo.engine, &default_ws(), &[&base], 1)
        .await
        .unwrap();
    (repo, id_of(&base), created)
}

#[test]
fn a_creation_stores_and_indexes_its_changeset_and_moves_the_head_with_its_log() {
    run(async {
        let repo = Repo::new().await;
        put(&repo.engine, &[b"hello\n"]).await;
        let first = changeset(&[], changes([("a/b", write(b"hello\n"))]), 1);
        let id = id_of(&first);
        let created = create(&repo.engine, &default_ws(), &[&first], 1)
            .await
            .unwrap();
        assert_eq!(created.head, id);
        assert_eq!(
            repo.engine.workspace(&default_ws()).await.unwrap(),
            Some(Workspace {
                head: Some(id),
                version: created.version
            })
        );

        let made = Move {
            before: None,
            after: None,
            millis: EPOCH_MILLIS,
            cause: Cause::Made,
            by: None,
            previous: None,
        };
        let moved = Move {
            before: None,
            after: Some(id),
            millis: EPOCH_MILLIS,
            cause: Cause::Created,
            by: None,
            previous: Some(1),
        };
        let record = WorkspaceRecord {
            head: Some(id),
            moved: Some(EPOCH_MILLIS),
            ..WorkspaceRecord::default()
        };
        let state: Vec<_> = repo.dump().await;
        let values: Vec<_> = state
            .iter()
            .map(|(k, v, _)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(
            values,
            [
                (b"engine/format".to_vec(), b"1".to_vec()),
                (b"engine/known".to_vec(), Vec::new()),
                (index_key(id), Vec::new()),
                (workspace_key(&default_ws()), encode_workspace(&record)),
                (append_key(b"wslog/default/", 1), made.encode()),
                (
                    append_key(b"wslog/default/", created.version),
                    moved.encode()
                ),
            ]
        );
        // The head and its log entry are written by one transaction, after the index entry
        // and the generation of the changesets known, written together.
        assert_eq!(state[1].2, state[2].2);
        assert!(state[2].2 < created.version);
        assert_eq!(state[3].2, created.version);
        assert_eq!(state[5].2, created.version);

        assert_eq!(
            repo.engine.changesets(&[id]).await.unwrap(),
            [Some(first.clone())]
        );
        assert_eq!(
            repo.objects.get_object::<Changeset>(id).await.unwrap(),
            Some(first)
        );
    });
}

#[test]
fn a_batch_moves_the_head_once_to_its_last_changeset() {
    run(async {
        let repo = Repo::new().await;
        put(&repo.engine, &[b"1", b"2", b"3"]).await;
        let a = changeset(&[], changes([("f", write(b"1"))]), 1);
        let b = changeset(&[id_of(&a)], changes([("f", write(b"2"))]), 2);
        let c = changeset(&[id_of(&b)], changes([("g", write(b"3"))]), 3);
        let created = create(&repo.engine, &default_ws(), &[&a, &b, &c], 1)
            .await
            .unwrap();
        assert_eq!(created.head, id_of(&c));
        let state = repo.dump().await;
        let keys: Vec<_> = state.iter().map(|(k, _, _)| k.clone()).collect();
        let mut indexed = vec![
            index_key(id_of(&a)),
            index_key(id_of(&b)),
            index_key(id_of(&c)),
        ];
        indexed.sort();
        let mut expected = vec![b"engine/format".to_vec(), b"engine/known".to_vec()];
        expected.extend(indexed);
        expected.extend([
            workspace_key(&default_ws()),
            append_key(b"wslog/default/", 1),
            append_key(b"wslog/default/", created.version),
        ]);
        assert_eq!(keys, expected);
        assert_eq!(
            state[7].1,
            Move {
                before: None,
                after: Some(id_of(&c)),
                millis: EPOCH_MILLIS,
                cause: Cause::Created,
                by: None,
                previous: Some(1),
            }
            .encode()
        );
    });
}

#[test]
fn the_next_creation_logs_the_head_it_moved_from_and_the_clock() {
    run(async {
        let (repo, base, created) = with_files(&[("f", b"1")]).await;
        put(&repo.engine, &[b"2"]).await;
        repo.clock.set(EPOCH_MILLIS + 5);
        let next = changeset(&[base], changes([("f", write(b"2"))]), 2);
        let again = create(&repo.engine, &default_ws(), &[&next], created.version)
            .await
            .unwrap();
        assert!(again.version > created.version);
        let state = repo.dump().await;
        let (key, value, version) = state.last().unwrap();
        assert_eq!(*key, append_key(b"wslog/default/", again.version));
        assert_eq!(*version, again.version);
        assert_eq!(
            *value,
            Move {
                before: Some(base),
                after: Some(id_of(&next)),
                millis: EPOCH_MILLIS + 5,
                cause: Cause::Created,
                by: None,
                previous: Some(created.version),
            }
            .encode()
        );
    });
}

#[test]
fn a_creation_sent_again_succeeds_with_the_same_head_and_writes_nothing() {
    run(async {
        let (repo, base, created) = with_files(&[("f", b"1")]).await;
        let before = repo.dump().await;
        let first = changeset(&[], changes([("f", write(b"1"))]), 1);
        assert_eq!(id_of(&first), base);
        // With the version it was sent with: the answer was lost.
        assert_eq!(
            create(&repo.engine, &default_ws(), &[&first], 1)
                .await
                .unwrap(),
            created
        );
        // With the version it got: the head is already the last of the batch.
        assert_eq!(
            create(&repo.engine, &default_ws(), &[&first], created.version)
                .await
                .unwrap(),
            created
        );
        assert_eq!(repo.dump().await, before);
    });
}

#[test]
fn a_retry_succeeds_only_if_the_head_is_the_last_of_the_batch() {
    run(async {
        let repo = Repo::new().await;
        put(&repo.engine, &[b"1", b"2"]).await;
        let a = changeset(&[], changes([("f", write(b"1"))]), 1);
        let b = changeset(&[id_of(&a)], changes([("f", write(b"2"))]), 2);
        let first = create(&repo.engine, &default_ws(), &[&a], 1).await.unwrap();
        // The head is the first of the batch, not its last.
        assert_eq!(
            moved(create(&repo.engine, &default_ws(), &[&a, &b], 1).await),
            Some(Workspace {
                head: Some(id_of(&a)),
                version: first.version,
            })
        );
        let created = create(&repo.engine, &default_ws(), &[&a, &b], first.version)
            .await
            .unwrap();
        let now = Some(Workspace {
            head: Some(id_of(&b)),
            version: created.version,
        });
        // `a` is known, and is not the head.
        assert_eq!(
            moved(create(&repo.engine, &default_ws(), &[&a], 1).await),
            now
        );
        assert_eq!(
            create(&repo.engine, &default_ws(), &[&a, &b], 1)
                .await
                .unwrap(),
            created
        );
        assert_eq!(
            create(&repo.engine, &default_ws(), &[&b], 1).await.unwrap(),
            created
        );
    });
}

#[test]
fn a_lost_race_gives_the_workspace_as_it_is_and_moves_nothing() {
    run(async {
        let (repo, base, created) = with_files(&[("f", b"1")]).await;
        put(&repo.engine, &[b"2"]).await;
        let next = changeset(&[base], changes([("f", write(b"2"))]), 2);
        let before = repo.dump().await;
        for stale in [1, created.version + 1, 0] {
            let error = create(&repo.engine, &default_ws(), &[&next], stale)
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "the workspace is not at the version expected: it is at version {}, at {base}",
                    created.version
                )
            );
            assert_eq!(
                moved(Err(error)),
                Some(Workspace {
                    head: Some(base),
                    version: created.version
                })
            );
        }
        // The changeset is known all the same; only its index entry was added.
        let after = repo.dump().await;
        assert_eq!(after.len(), before.len() + 1);
        assert!(after.iter().any(|(k, _, _)| *k == index_key(id_of(&next))));
        assert_eq!(
            repo.engine.changesets(&[id_of(&next)]).await.unwrap(),
            [Some(next)]
        );
    });
}

#[test]
fn a_lost_race_with_no_head_and_with_no_workspace() {
    run(async {
        let repo = Repo::new().await;
        let first = changeset(&[], BTreeMap::new(), 1);
        let error = create(&repo.engine, &default_ws(), &[&first], 2)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "the workspace is not at the version expected: it is at version 1, with no head"
        );
        assert_eq!(
            moved(Err(error)),
            Some(Workspace {
                head: None,
                version: 1
            })
        );

        let error = create(&repo.engine, &ws("other"), &[&first], 1)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "the workspace is not at the version expected: there is no such workspace"
        );
        assert_eq!(moved(Err(error)), None);
        assert_eq!(repo.engine.workspace(&ws("other")).await.unwrap(), None);
    });
}

#[test]
fn a_creation_that_expects_version_0_makes_the_workspace() {
    run(async {
        let (repo, base, _) = with_files(&[("f", b"1")]).await;
        put(&repo.engine, &[b"2"]).await;
        let side = changeset(&[base], changes([("g", write(b"2"))]), 2);
        let other = ws("other");
        let created = create(&repo.engine, &other, &[&side], 0).await.unwrap();
        assert_eq!(created.head, id_of(&side));
        assert_eq!(
            repo.engine.workspace(&other).await.unwrap(),
            Some(Workspace {
                head: Some(id_of(&side)),
                version: created.version
            })
        );
        let state = repo.dump().await;
        let log: Vec<_> = state
            .iter()
            .filter(|(k, _, _)| k.starts_with(&log_prefix(&other)))
            .collect();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].0, append_key(b"wslog/other/", created.version));
        assert_eq!(
            log[0].1,
            Move {
                before: None,
                after: Some(id_of(&side)),
                millis: EPOCH_MILLIS,
                cause: Cause::Created,
                by: None,
                previous: None,
            }
            .encode()
        );
        // Sent again, it succeeds with the same answer; another batch loses the race.
        assert_eq!(
            create(&repo.engine, &other, &[&side], 0).await.unwrap(),
            created
        );
        let first = changeset(&[], changes([("f", write(b"1"))]), 1);
        assert_eq!(
            moved(create(&repo.engine, &other, &[&first], 0).await),
            Some(Workspace {
                head: Some(id_of(&side)),
                version: created.version
            })
        );
    });
}

#[test]
fn the_new_head_need_not_descend_from_the_old_one() {
    run(async {
        let (repo, base, created) = with_files(&[("f", b"1")]).await;
        put(&repo.engine, &[b"2"]).await;
        // An amended changeset: no parent, as the one it replaces.
        let amended = changeset(&[], changes([("f", write(b"2"))]), 9);
        let again = create(&repo.engine, &default_ws(), &[&amended], created.version)
            .await
            .unwrap();
        assert_eq!(again.head, id_of(&amended));
        let state = repo.dump().await;
        assert_eq!(
            state.last().unwrap().1,
            Move {
                before: Some(base),
                after: Some(id_of(&amended)),
                millis: EPOCH_MILLIS,
                cause: Cause::Created,
                by: None,
                previous: Some(created.version),
            }
            .encode()
        );
    });
}

#[test]
fn an_empty_batch_and_a_batch_too_long_are_refused() {
    run(async {
        let repo = Repo::new().await;
        assert_eq!(
            refusal(
                repo.engine
                    .create_changesets(&default_ws(), Vec::new(), 1)
                    .await
            ),
            Refusal::EmptyBatch
        );
        let too_long = vec![b"not even a changeset".to_vec(); MAX_BATCH + 1];
        assert_eq!(
            refusal(
                repo.engine
                    .create_changesets(&default_ws(), too_long, 1)
                    .await
            ),
            Refusal::TooManyItems {
                count: 1025,
                max: 1024
            }
        );
        assert_eq!(MAX_BATCH, 1024);
    });
}

#[test]
fn a_batch_of_1024_changesets_is_taken() {
    run(async {
        let repo = Repo::new().await;
        let mut batch = Vec::new();
        let mut parent = None;
        for n in 0..MAX_BATCH {
            let next = changeset(
                &parent.into_iter().collect::<Vec<_>>(),
                BTreeMap::new(),
                i64::try_from(n).unwrap(),
            );
            parent = Some(id_of(&next));
            batch.push(next.to_bytes());
        }
        let created = repo
            .engine
            .create_changesets(&default_ws(), batch, 1)
            .await
            .unwrap();
        assert_eq!(Some(created.head), parent);
    });
}

#[test]
fn a_changeset_longer_than_an_object_is_refused_by_its_place_and_id() {
    run(async {
        let repo = Repo::new().await;
        let first = changeset(&[], BTreeMap::new(), 1);
        let long = vec![0; MAX_PAYLOAD_LEN as usize + 1];
        let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&long));
        let batch = vec![first.to_bytes(), long];
        assert_eq!(
            refusal(repo.engine.create_changesets(&default_ws(), batch, 1).await),
            refused(
                1,
                id,
                ChangesetRefusal::TooLong {
                    len: MAX_PAYLOAD_LEN as usize + 1
                }
            )
        );
    });
}

#[test]
fn bytes_that_do_not_decode_are_refused_with_the_reason() {
    run(async {
        let repo = Repo::new().await;
        let bytes = b"nonsense".to_vec();
        let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
        let error = Changeset::from_bytes(&bytes).unwrap_err();
        let result = repo
            .engine
            .create_changesets(&default_ws(), vec![bytes], 1)
            .await;
        assert_eq!(
            refusal(result),
            refused(0, id, ChangesetRefusal::Undecodable(error))
        );
    });
}

#[test]
fn a_parent_unknown_or_stored_but_not_known_is_refused() {
    run(async {
        let repo = Repo::new().await;
        let stranger = ChangesetId::from_hash(Hash::from_bytes([9; 32]));
        let orphan = changeset(&[stranger], BTreeMap::new(), 1);
        let result = create(&repo.engine, &default_ws(), &[&orphan], 1).await;
        assert_eq!(
            refusal(result),
            refused(0, id_of(&orphan), ChangesetRefusal::UnknownParent(stranger))
        );

        // A parent whose object is stored, with no tree nor graph record: not known.
        let stored = changeset(&[], BTreeMap::new(), 2);
        let (bytes, stored_id) = encoded(&stored);
        repo.objects
            .put(ObjectType::Changeset, stored_id.hash(), bytes)
            .await
            .unwrap();
        let child = changeset(&[stored_id], BTreeMap::new(), 3);
        let result = create(&repo.engine, &default_ws(), &[&child], 1).await;
        let refusal = refusal(result);
        assert_eq!(
            refusal,
            refused(0, id_of(&child), ChangesetRefusal::UnknownParent(stored_id))
        );
        assert_eq!(
            refusal.to_string(),
            format!(
                "changeset 0 of the batch, {}: its parent {stored_id} is not known",
                id_of(&child)
            )
        );
    });
}

#[test]
fn a_parent_known_without_its_index_entry_is_given_it_with_its_child() {
    run(async {
        let repo = Repo::new().await;
        // Stored and derived, and not indexed: what a crash between the two leaves.
        let parent = changeset(&[], BTreeMap::new(), 1);
        let (bytes, parent_id) = encoded(&parent);
        repo.objects
            .put(ObjectType::Changeset, parent_id.hash(), bytes)
            .await
            .unwrap();
        derive::<RootTree, _>(&repo.objects, parent_id)
            .await
            .unwrap();
        derive::<GraphRecord, _>(&repo.objects, parent_id)
            .await
            .unwrap();
        let indexed = |dump: &[(Vec<u8>, Vec<u8>, u64)], id: ChangesetId| {
            dump.iter().any(|(key, _, _)| *key == index_key(id))
        };
        assert!(!indexed(&repo.dump().await, parent_id));

        let child = changeset(&[parent_id], BTreeMap::new(), 2);
        create(&repo.engine, &default_ws(), &[&child], 1)
            .await
            .unwrap();
        let dump = repo.dump().await;
        assert!(indexed(&dump, parent_id), "the parent has no index entry");
        assert!(indexed(&dump, id_of(&child)));
    });
}

#[test]
fn a_parent_earlier_in_the_batch_is_known_but_a_later_one_is_not() {
    run(async {
        let repo = Repo::new().await;
        let a = changeset(&[], BTreeMap::new(), 1);
        let b = changeset(&[id_of(&a)], BTreeMap::new(), 2);
        let result = create(&repo.engine, &default_ws(), &[&b, &a], 1).await;
        assert_eq!(
            refusal(result),
            refused(0, id_of(&b), ChangesetRefusal::UnknownParent(id_of(&a)))
        );
        create(&repo.engine, &default_ws(), &[&a, &b], 1)
            .await
            .unwrap();
    });
}

#[test]
fn a_snapshot_is_refused_after_its_parents() {
    run(async {
        let repo = Repo::new().await;
        let mut snapshot = changeset(&[], BTreeMap::new(), 1);
        snapshot.snapshot = true;
        let result = create(&repo.engine, &default_ws(), &[&snapshot], 1).await;
        assert_eq!(
            refusal(result),
            refused(0, id_of(&snapshot), ChangesetRefusal::Snapshot)
        );
        let stranger = ChangesetId::from_hash(Hash::from_bytes([9; 32]));
        snapshot.parents = vec![stranger];
        let result = create(&repo.engine, &default_ws(), &[&snapshot], 1).await;
        assert_eq!(
            refusal(result),
            refused(
                0,
                id_of(&snapshot),
                ChangesetRefusal::UnknownParent(stranger)
            )
        );
    });
}

/// `n` changes, enough to be sharded from 2,000, writing the contents numbered from 0.
fn many(n: u64) -> (BTreeMap<RepoPath, FileChange>, Vec<Vec<u8>>) {
    let contents: Vec<_> = (0..n).map(content).collect();
    let changes = contents
        .iter()
        .enumerate()
        .map(|(i, bytes)| (path(&format!("dir{}/f{i:05}", i % 7)), write(bytes)))
        .collect();
    (changes, contents)
}

/// The nodes of a sharded list, by id.
type Nodes = Vec<(FileChangeListId, Vec<u8>)>;

/// A changeset of `n` changes, sharded, with its nodes, the top one last.
fn sharded(n: u64) -> (Changeset, Nodes, Vec<Vec<u8>>) {
    let (changes, contents) = many(n);
    let (file_changes, nodes) = build_changes(&[], &changes);
    assert!(matches!(file_changes, FileChanges::Sharded(_)));
    let mut sharded = changeset(&[], BTreeMap::new(), 1);
    sharded.file_changes = file_changes;
    let nodes = nodes
        .into_iter()
        .map(|node| (FileChangeListId::from_hash(node.hash), node.bytes))
        .collect();
    (sharded, nodes, contents)
}

#[test]
fn a_sharded_list_is_taken_whole() {
    run(async {
        let repo = Repo::new().await;
        let (big, nodes, contents) = sharded(3000);
        assert!(nodes.len() > 2, "{} nodes", nodes.len());
        put_all(&repo.engine, &contents).await;
        let ids = repo
            .engine
            .put_change_lists(nodes.iter().map(|(_, b)| b.clone()).collect())
            .await
            .unwrap();
        assert_eq!(ids, nodes.iter().map(|(id, _)| *id).collect::<Vec<_>>());
        let created = create(&repo.engine, &default_ws(), &[&big], 1)
            .await
            .unwrap();
        assert_eq!(created.head, id_of(&big));
        assert_eq!(
            repo.engine
                .entry(created.head, &path("dir3/f00003"))
                .await
                .unwrap(),
            Some(urd_types::tree::Entry::File {
                content: ContentId::of(&content(3)),
                size: content(3).len() as u64,
                kind: FileKind::Regular
            })
        );
    });
}

#[test]
fn a_sharded_list_with_a_missing_node_is_refused_with_the_node() {
    run(async {
        let repo = Repo::new().await;
        let (big, nodes, contents) = sharded(3000);
        put_all(&repo.engine, &contents).await;
        let FileChanges::Sharded(top) = big.file_changes else {
            unreachable!()
        };
        assert_eq!(nodes.last().unwrap().0, top);

        // The top node missing.
        let result = create(&repo.engine, &default_ws(), &[&big], 1).await;
        assert_eq!(
            refusal(result),
            refused(0, id_of(&big), ChangesetRefusal::MissingNode(top))
        );

        // A node below it missing: the second one.
        let (missing, _) = &nodes[1];
        let others = nodes
            .iter()
            .filter(|(id, _)| id != missing)
            .map(|(_, b)| b.clone())
            .collect();
        repo.engine.put_change_lists(others).await.unwrap();
        let result = create(&repo.engine, &default_ws(), &[&big], 1).await;
        let refusal = refusal(result);
        assert_eq!(
            refusal,
            refused(0, id_of(&big), ChangesetRefusal::MissingNode(*missing))
        );
        assert_eq!(
            refusal.to_string(),
            format!(
                "changeset 0 of the batch, {}: node {missing} of its list of file changes is \
                 missing",
                id_of(&big)
            )
        );
        assert_eq!(
            repo.engine
                .workspace(&default_ws())
                .await
                .unwrap()
                .unwrap()
                .head,
            None
        );
    });
}

#[test]
fn a_sharded_list_out_of_its_layout_is_refused_with_the_reader_s_error() {
    run(async {
        let repo = Repo::new().await;
        put(&repo.engine, &[b"1"]).await;
        // One change fits inline: a list of one node is not the layout of a build.
        let changes = changes([("f", write(b"1"))]);
        let leaf = FileChangeList::Changes(changes).to_bytes();
        let top = repo
            .engine
            .put_change_lists(vec![leaf.clone()])
            .await
            .unwrap()[0];
        let mut small = changeset(&[], BTreeMap::new(), 1);
        small.file_changes = FileChanges::Sharded(top);
        let expected =
            check_file_changes(&[], top, |hash| (hash == top.hash()).then(|| leaf.clone()))
                .unwrap_err();
        let result = create(&repo.engine, &default_ws(), &[&small], 1).await;
        assert_eq!(
            refusal(result),
            refused(0, id_of(&small), ChangesetRefusal::ChangeList(expected))
        );
    });
}

#[test]
fn a_node_of_a_list_that_the_store_gives_wrong_is_damage_not_a_refusal() {
    run(async {
        let objects = Swapped::new(MemObjects::new());
        let (engine, _) = Engine::init(Clock::new(), objects.clone(), MemMeta::new())
            .await
            .unwrap();
        let (big, nodes, contents) = sharded(3000);
        put_all(&engine, &contents).await;
        engine
            .put_change_lists(nodes.iter().map(|(_, b)| b.clone()).collect())
            .await
            .unwrap();
        let FileChanges::Sharded(top) = big.file_changes else {
            unreachable!()
        };
        // Each node was checked when it was put: the store giving another node's bytes is
        // the store's fault, not the caller's.
        let (second, _) = &nodes[1];
        objects.swap(
            second.hash(),
            Stored {
                ty: ObjectType::FileChangeList,
                bytes: nodes[0].1.clone(),
            },
        );
        let result = engine
            .create_changesets(&default_ws(), vec![big.to_bytes()], 1)
            .await;
        match result {
            Err(Error::Damaged(damage)) => match *damage {
                Damage::ChangeList {
                    top: found,
                    error: ReadError::WrongHash(hash),
                } => {
                    assert_eq!(found, top);
                    assert_eq!(hash, second.hash());
                }
                other => panic!("other damage: {other:?}"),
            },
            other => panic!("not damage: {other:?}"),
        }
    });
}

#[test]
fn missing_contents_are_refused_with_the_first_path_that_names_them() {
    run(async {
        let repo = Repo::new().await;
        put(&repo.engine, &[b"there"]).await;
        let lost = b"not there";
        let first = changeset(
            &[],
            changes([
                ("a", write(b"there")),
                ("b", write(lost)),
                ("c", write(b"also not there")),
            ]),
            1,
        );
        let result = create(&repo.engine, &default_ws(), &[&first], 1).await;
        let refusal = refusal(result);
        assert_eq!(
            refusal,
            refused(
                0,
                id_of(&first),
                ChangesetRefusal::MissingContent {
                    path: path("b"),
                    content: ContentId::of(lost)
                }
            )
        );
        assert_eq!(
            refusal.to_string(),
            format!(
                "changeset 0 of the batch, {}: `b` names contents {}, which are missing",
                id_of(&first),
                ContentId::of(lost)
            )
        );
    });
}

#[test]
fn a_wrong_size_is_refused_with_both_sizes() {
    run(async {
        let repo = Repo::new().await;
        put(&repo.engine, &[b"12345"]).await;
        for stated in [4, 6, 0, u64::MAX] {
            let wrong = FileChange::Change {
                content: ContentId::of(b"12345"),
                size: stated,
                kind: FileKind::Regular,
                copy_from: None,
            };
            let first = changeset(&[], changes([("a", write(b"12345")), ("b", wrong)]), 1);
            let result = create(&repo.engine, &default_ws(), &[&first], 1).await;
            assert_eq!(
                refusal(result),
                refused(
                    0,
                    id_of(&first),
                    ChangesetRefusal::WrongSize {
                        path: path("b"),
                        content: ContentId::of(b"12345"),
                        stated,
                        actual: 5
                    }
                )
            );
        }
    });
}

#[test]
fn a_copy_must_come_from_a_file_of_the_parent_it_names() {
    run(async {
        let (repo, base, created) = with_files(&[("dir/f", b"1"), ("g", b"2")]).await;
        let id_of_copy =
            |from: &str| changeset(&[base], changes([("h", copy(b"1", from, base))]), 2);

        let good = id_of_copy("dir/f");
        create(&repo.engine, &default_ws(), &[&good], created.version)
            .await
            .unwrap();

        for from in ["dir", "nothing", "dir/f/below", "g/below"] {
            let bad = id_of_copy(from);
            let result = create(&repo.engine, &default_ws(), &[&bad], created.version).await;
            assert_eq!(
                refusal(result),
                refused(
                    0,
                    id_of(&bad),
                    ChangesetRefusal::CopySource {
                        path: path("h"),
                        from: path(from),
                        parent: base
                    }
                ),
                "{from}"
            );
        }
    });
}

#[test]
fn a_copy_from_a_parent_earlier_in_the_batch_is_checked_in_its_tree() {
    run(async {
        let repo = Repo::new().await;
        put(&repo.engine, &[b"1"]).await;
        let a = changeset(&[], changes([("f", write(b"1"))]), 1);
        let b = changeset(
            &[id_of(&a)],
            changes([("g", copy(b"1", "f", id_of(&a)))]),
            2,
        );
        create(&repo.engine, &default_ws(), &[&a, &b], 1)
            .await
            .unwrap();
        let c = changeset(
            &[id_of(&a)],
            changes([("h", copy(b"1", "g", id_of(&a)))]),
            3,
        );
        let result = create(&repo.engine, &default_ws(), &[&c], 0).await;
        assert_eq!(
            refusal(result),
            refused(
                0,
                id_of(&c),
                ChangesetRefusal::CopySource {
                    path: path("h"),
                    from: path("g"),
                    parent: id_of(&a)
                }
            )
        );
    });
}

#[test]
fn the_checks_of_a_path_run_in_order_of_paths() {
    run(async {
        let (repo, base, created) = with_files(&[("f", b"1")]).await;
        // `a` is copied from nothing, `b` names missing contents: `a` comes first.
        let first = changeset(
            &[base],
            changes([("a", copy(b"1", "nothing", base)), ("b", write(b"lost"))]),
            2,
        );
        let result = create(&repo.engine, &default_ws(), &[&first], created.version).await;
        assert_eq!(
            refusal(result),
            refused(
                0,
                id_of(&first),
                ChangesetRefusal::CopySource {
                    path: path("a"),
                    from: path("nothing"),
                    parent: base
                }
            )
        );
    });
}

#[test]
fn changes_that_do_not_apply_to_the_first_parent_are_refused() {
    run(async {
        let (repo, base, created) = with_files(&[("dir/f", b"1"), ("g", b"2")]).await;
        let cases = [
            (
                "nothing",
                FileChange::Delete,
                TreeRefusal::DeleteMissing {
                    path: path("nothing"),
                },
            ),
            (
                "dir",
                FileChange::Delete,
                TreeRefusal::DeleteDirectory { path: path("dir") },
            ),
            (
                "g/below",
                write(b"1"),
                TreeRefusal::BelowFile {
                    path: path("g/below"),
                    file: path("g"),
                },
            ),
        ];
        for (at, change, why) in cases {
            let bad = changeset(&[base], changes([(at, change)]), 2);
            let result = create(&repo.engine, &default_ws(), &[&bad], created.version).await;
            assert_eq!(refusal(result), tree_refused(0, id_of(&bad), why), "{at}");
        }
        assert_eq!(
            repo.engine.workspace(&default_ws()).await.unwrap(),
            Some(Workspace {
                head: Some(base),
                version: created.version
            })
        );
    });
}

#[test]
fn a_refusal_names_the_changeset_of_the_batch_and_keeps_the_ones_before_known() {
    run(async {
        let repo = Repo::new().await;
        put(&repo.engine, &[b"1"]).await;
        let a = changeset(&[], changes([("f", write(b"1"))]), 1);
        let b = changeset(&[id_of(&a)], changes([("g", write(b"lost"))]), 2);
        let before = repo.engine.workspace(&default_ws()).await.unwrap();
        let result = create(&repo.engine, &default_ws(), &[&a, &b], 1).await;
        assert_eq!(
            refusal(result),
            refused(
                1,
                id_of(&b),
                ChangesetRefusal::MissingContent {
                    path: path("g"),
                    content: ContentId::of(b"lost")
                }
            )
        );
        assert_eq!(repo.engine.workspace(&default_ws()).await.unwrap(), before);
        assert_eq!(
            repo.engine
                .changesets(&[id_of(&a), id_of(&b)])
                .await
                .unwrap(),
            [Some(a), None]
        );
    });
}

#[test]
fn a_changeset_refused_by_its_tree_is_stored_but_not_known() {
    run(async {
        let repo = Repo::new().await;
        let bad = changeset(&[], changes([("f", FileChange::Delete)]), 1);
        let result = create(&repo.engine, &default_ws(), &[&bad], 1).await;
        assert!(matches!(refusal(result), Refusal::Changeset { .. }));
        assert!(repo.objects.has(id_of(&bad).hash()).await.unwrap());
        assert_eq!(
            repo.engine.changesets(&[id_of(&bad)]).await.unwrap(),
            [None]
        );
        let child = changeset(&[id_of(&bad)], BTreeMap::new(), 2);
        let result = create(&repo.engine, &default_ws(), &[&child], 1).await;
        assert_eq!(
            refusal(result),
            refused(
                0,
                id_of(&child),
                ChangesetRefusal::UnknownParent(id_of(&bad))
            )
        );
    });
}
