//! The questions on history and on what changed when a store fails or holds less than it
//! must: a store that fails at any call of a question gives its failure, worth a retry, and
//! the same question again gives the answer; a record, an object or a node lost under a
//! known changeset is damage that names it, never an unknown changeset.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;

use common::stores::{FaultyMeta, Hiding, MetaFault};
use common::{Clock, build_changes, changeset, content, default_ws, encoded, path, run, write, ws};
use urd_derive::{DeriveError, GraphRecord, RootTree, What, derived, mapping_key};
use urd_engine::{
    ChangesPage, Damage, Engine, Error, Failure, FilesPage, Found, HistoryPage, RepoApi,
};
use urd_graph::stored::Record;
use urd_meta::{MemMeta, MetaBackend};
use urd_store::{Fault, Faulty, MemObjects, ObjectBackend, ObjectBackendExt};
use urd_types::Hash;
use urd_types::changeset::{Changeset, FileChanges};
use urd_types::id::{ChangesetId, IdPrefix, TreeId};
use urd_types::object::Object;
use urd_types::shard::{DiffError, ReadError, Side};

/// A history of eight changesets that change no file: a line `0` to `5`, `6` a child of
/// `2`, and `7` the merge of `5` and `6`. Made in one batch by `engine`; gives their ids.
async fn make_history<O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<Clock, O, M>,
) -> Vec<ChangesetId> {
    let shape: [&[usize]; 8] = [&[], &[0], &[1], &[2], &[3], &[4], &[2], &[5, 6]];
    let mut ids: Vec<ChangesetId> = Vec::new();
    let mut batch = Vec::new();
    for (i, parents) in shape.iter().enumerate() {
        let parents: Vec<_> = parents.iter().map(|&p| ids[p]).collect();
        let made = changeset(&parents, BTreeMap::new(), i64::try_from(i).unwrap());
        ids.push(encoded(&made).1);
        batch.push(made.to_bytes());
    }
    engine
        .create_changesets(&default_ws(), batch, 1)
        .await
        .unwrap();
    ids
}

/// Two changesets on the workspace `files`: `0` lists 1,500 files in a sharded list, `1`
/// changes every hundredth of them and adds one. Made by `engine`; gives their ids.
async fn make_files<O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<Clock, O, M>,
) -> Vec<ChangesetId> {
    let contents: Vec<_> = (0..1_600).map(content).collect();
    for chunk in contents.chunks(1_000) {
        engine.put_contents(chunk.to_vec()).await.unwrap();
    }
    let all: BTreeMap<_, _> = (0..1_500)
        .map(|i| (path(&format!("x{}/f{i:04}", i % 3)), write(&content(i))))
        .collect();
    let (file_changes, nodes) = build_changes(&[], &all);
    assert!(matches!(file_changes, FileChanges::Sharded(_)));
    engine
        .put_change_lists(nodes.into_iter().map(|node| node.bytes).collect())
        .await
        .unwrap();
    let mut first = changeset(&[], BTreeMap::new(), 100);
    first.file_changes = file_changes;
    let first_id = encoded(&first).1;
    let mut changes: BTreeMap<_, _> = (0..1_500)
        .step_by(100)
        .map(|i| {
            let at = path(&format!("x{}/f{i:04}", i % 3));
            (at, write(&content(1_500 + i / 100)))
        })
        .collect();
    changes.insert(path("e/new"), write(&content(1_599)));
    let second = changeset(&[first_id], changes, 101);
    let second_id = encoded(&second).1;
    engine
        .create_changesets(&ws("files"), vec![first.to_bytes(), second.to_bytes()], 0)
        .await
        .unwrap();
    vec![first_id, second_id]
}

/// [`make_history`], then [`make_files`]: the ids of the history, then of the files.
async fn make<O: ObjectBackend, M: MetaBackend>(engine: &Engine<Clock, O, M>) -> Vec<ChangesetId> {
    let mut ids = make_history(engine).await;
    ids.extend(make_files(engine).await);
    ids
}

fn stranger() -> ChangesetId {
    ChangesetId::from_hash(Hash::from_bytes([0xee; 32]))
}

/// A question asked of a repository holding [`make`].
#[derive(Clone, Copy, Debug)]
enum Question {
    Find,
    History,
    Ancestor,
    Bases,
    FirstParent,
    /// A question on a changeset no one made.
    Unknown,
    /// A page of a sharded list, after a path.
    Changes,
    /// A page of the files that differ, after a path.
    Files,
    /// The files that differ between a changeset and itself.
    Same,
}

const QUESTIONS: [Question; 9] = [
    Question::Find,
    Question::History,
    Question::Ancestor,
    Question::Bases,
    Question::FirstParent,
    Question::Unknown,
    Question::Changes,
    Question::Files,
    Question::Same,
];

/// What a question answers.
#[derive(Debug, PartialEq)]
enum Answer {
    Found(Found),
    Page(HistoryPage),
    Yes(bool),
    Ids(Vec<ChangesetId>),
    Id(Option<ChangesetId>),
    Changes(ChangesPage),
    Files(FilesPage),
}

async fn ask<A: RepoApi>(
    engine: &A,
    ids: &[ChangesetId],
    question: Question,
) -> Result<Answer, Error> {
    Ok(match question {
        Question::Find => {
            let prefix: IdPrefix = ids[7].hash().to_string()[..2].parse().unwrap();
            Answer::Found(engine.find_changesets(&prefix).await?)
        }
        Question::History => Answer::Page(engine.history(&[ids[7]], &[ids[1]], 3).await?),
        Question::Ancestor => Answer::Yes(engine.is_ancestor(ids[6], ids[7]).await?),
        Question::Bases => Answer::Ids(engine.merge_bases(ids[5], ids[6]).await?),
        Question::FirstParent => Answer::Id(engine.first_parent_ancestor(ids[7], 4).await?),
        Question::Unknown => Answer::Yes(engine.is_ancestor(ids[0], stranger()).await?),
        Question::Changes => {
            let after = path("x1/f0700");
            Answer::Changes(engine.file_changes(ids[8], Some(&after), 5).await?)
        }
        Question::Files => {
            let after = path("x0/f0300");
            let page = engine
                .changed_files(Some(ids[8]), Some(ids[9]), Some(&after), 5)
                .await?;
            Answer::Files(page)
        }
        Question::Same => Answer::Files(
            engine
                .changed_files(Some(ids[9]), Some(ids[9]), None, 5)
                .await?,
        ),
    })
}

/// What a question answered, an unknown changeset as its id: errors of any other kind have
/// no place here.
fn outcome(result: Result<Answer, Error>) -> Result<Answer, ChangesetId> {
    match result {
        Ok(answer) => Ok(answer),
        Err(Error::Unknown(id)) => Err(id),
        Err(error) => panic!("{error:?}"),
    }
}

type FaultyEngine = Engine<Clock, Faulty<MemObjects>, FaultyMeta>;

async fn faulty() -> (
    FaultyEngine,
    Faulty<MemObjects>,
    FaultyMeta,
    Vec<ChangesetId>,
) {
    let objects = Faulty::new(MemObjects::new());
    let meta = FaultyMeta::new(MemMeta::new());
    let (engine, _) = Engine::init(Clock::new(), objects.clone(), meta.clone())
        .await
        .unwrap();
    let ids = make(&engine).await;
    (engine, objects, meta, ids)
}

#[test]
fn a_store_that_fails_at_any_call_of_a_question_gives_its_failure_and_a_retry_the_answer() {
    run(async {
        let (engine, objects, meta, ids) = faulty().await;
        for question in QUESTIONS {
            let (before_objects, before_meta) = (objects.calls(), meta.calls());
            let expected = outcome(ask(&engine, &ids, question).await);
            let (count_objects, count_meta) =
                (objects.calls() - before_objects, meta.calls() - before_meta);
            eprintln!(
                "{question:?}: {count_objects} calls of the store of objects, {count_meta} of \
                 the metadata store"
            );
            assert!(count_objects + count_meta > 0, "{question:?}");
            for n in 0..count_objects {
                for fault in [Fault::Before, Fault::After] {
                    let faults = objects.faults();
                    objects.fail_nth(n, fault);
                    let error = ask(&engine, &ids, question).await.unwrap_err();
                    assert!(
                        matches!(error, Error::Failed(Failure::Objects(_))),
                        "{question:?}, call {n}, {fault:?}: {error:?}"
                    );
                    assert!(error.is_retry());
                    assert_eq!(objects.faults(), faults + 1);
                    let again = outcome(ask(&engine, &ids, question).await);
                    assert_eq!(again, expected, "{question:?}, call {n}, {fault:?}");
                }
            }
            for n in 0..count_meta {
                for fault in [MetaFault::Before, MetaFault::After] {
                    meta.fail_nth(n, fault);
                    let error = ask(&engine, &ids, question).await.unwrap_err();
                    assert!(
                        matches!(error, Error::Failed(Failure::Meta(_))),
                        "{question:?}, call {n}, {fault:?}: {error:?}"
                    );
                    assert!(error.is_retry());
                    let again = outcome(ask(&engine, &ids, question).await);
                    assert_eq!(again, expected, "{question:?}, call {n}, {fault:?}");
                }
            }
        }
    });
}

type HidingEngine = Engine<Clock, Hiding<MemObjects>, MemMeta>;

async fn hiding() -> (HidingEngine, Hiding<MemObjects>, Vec<ChangesetId>) {
    let objects = Hiding::new(MemObjects::new());
    let (engine, _) = Engine::init(Clock::new(), objects.clone(), MemMeta::new())
        .await
        .unwrap();
    let ids = make(&engine).await;
    (engine, objects, ids)
}

/// The damage in `result`.
fn damage<T: std::fmt::Debug>(result: Result<T, Error>) -> Damage {
    match result {
        Err(Error::Damaged(damage)) => *damage,
        other => panic!("not damage: {other:?}"),
    }
}

#[test]
fn a_record_lost_below_a_known_changeset_is_damage_that_names_both() {
    run(async {
        let (engine, objects, ids) = hiding().await;
        objects.hide_record(mapping_key::<GraphRecord>(ids[2]));
        // A page reads the record of each parent of a changeset it gives: 3 names 2.
        let error = engine.history(&[ids[5]], &[], 10).await.unwrap_err();
        assert!(!error.is_retry());
        let found = damage(Err::<(), _>(error.clone()));
        assert!(
            matches!(
                found,
                Damage::Derived(DeriveError::MissingNamed { id, needed_by })
                    if id == ids[2] && needed_by == ids[3]
            ),
            "{found:?}"
        );
        assert_eq!(
            error.to_string(),
            format!(
                "the repository is damaged: the mapping of changeset {}, which the value of \
                 changeset {} names, is missing",
                ids[2], ids[3]
            )
        );
        // The first parents of 5 down to 1 pass through 2, and so do merge bases of 5 and 6.
        let found = damage(engine.first_parent_ancestor(ids[5], 4).await);
        assert!(
            matches!(found, Damage::Derived(DeriveError::MissingNamed { id, .. }) if id == ids[2]),
            "{found:?}"
        );
        let found = damage(engine.merge_bases(ids[5], ids[6]).await);
        assert!(
            matches!(found, Damage::Derived(DeriveError::MissingNamed { id, .. }) if id == ids[2]),
            "{found:?}"
        );
    });
}

#[test]
fn the_record_lost_of_a_known_changeset_given_is_damage_not_an_unknown_changeset() {
    run(async {
        let (engine, objects, ids) = hiding().await;
        objects.hide_record(mapping_key::<GraphRecord>(ids[5]));
        let missing = |found: &Damage| {
            matches!(
                found,
                Damage::Derived(DeriveError::Missing { what: What::Mapping, id })
                    if *id == ids[5].hash()
            )
        };
        let found = damage(engine.is_ancestor(ids[0], ids[5]).await);
        assert!(missing(&found), "{found:?}");
        assert_eq!(
            found.to_string(),
            format!("the mapping of changeset {} is missing", ids[5].hash())
        );
        let found = damage(engine.history(&[ids[1]], &[ids[5]], 10).await);
        assert!(missing(&found), "{found:?}");
        let found = damage(engine.merge_bases(ids[5], ids[6]).await);
        assert!(missing(&found), "{found:?}");
        let found = damage(engine.first_parent_ancestor(ids[5], 0).await);
        assert!(missing(&found), "{found:?}");
    });
}

#[test]
fn a_changeset_lost_under_its_record_is_damage() {
    run(async {
        let (engine, objects, ids) = hiding().await;
        objects.hide_object(ids[3].hash());
        let found = damage(engine.history(&[ids[5]], &[], 10).await);
        assert!(
            matches!(
                found,
                Damage::Derived(DeriveError::Missing { what: What::Changeset, id })
                    if id == ids[3].hash()
            ),
            "{found:?}"
        );
        assert_eq!(
            found.to_string(),
            format!("changeset {} is missing", ids[3].hash())
        );
        // A page that does not hold it reads the rest of the history all the same.
        let page = engine.history(&[ids[5]], &[], 2).await.unwrap();
        assert_eq!(page.changesets.len(), 2);
    });
}

#[test]
fn records_that_contradict_each_other_are_damage_at_the_one_found_wrong() {
    run(async {
        let objects = MemObjects::new();
        let (engine, _) = Engine::init(Clock::new(), objects.clone(), MemMeta::new())
            .await
            .unwrap();
        let ids = make_history(&engine).await;
        // A record right alone, on 0, at a generation that 0's denies: a step from it to
        // its parent does not go one generation down.
        let liar = encoded(&changeset(&[ids[0]], BTreeMap::new(), 99)).1;
        let record = Record {
            parents: vec![ids[0]],
            generation: 5,
            p1_depth: 1,
            p1_skew: Some(ids[0]),
            skip_parent: Some(ids[0]),
            skip_depth: 1,
            skip_skew: Some(ids[0]),
        };
        record.check().unwrap();
        objects
            .set_record(mapping_key::<GraphRecord>(liar), record.encode())
            .await
            .unwrap();
        let found = damage(engine.history(&[liar], &[], 10).await);
        let Damage::Derived(DeriveError::Damaged { what, id, .. }) = &found else {
            panic!("{found:?}");
        };
        assert_eq!((*what, *id), (What::Mapping, liar.hash()));
        assert_eq!(
            found.to_string(),
            format!(
                "the mapping of changeset {} is damaged: the record of changeset {} \
                 contradicts itself or a record it names",
                liar.hash(),
                liar
            )
        );
    });
}

/// The root of the tree of changeset `id`.
async fn tree_of(objects: &Hiding<MemObjects>, id: ChangesetId) -> TreeId {
    derived::<RootTree, _>(&objects.inner, id)
        .await
        .unwrap()
        .unwrap()
        .0
}

/// A tree in a message.
fn tree_name(tree: Option<TreeId>) -> String {
    tree.map_or_else(
        || "the tree of no file".to_owned(),
        |root| format!("the tree {root}"),
    )
}

#[test]
fn a_tree_node_lost_under_a_known_changeset_is_damage_on_its_side() {
    run(async {
        let (engine, objects, ids) = hiding().await;
        let (first, second) = (ids[8], ids[9]);
        let trees = [
            tree_of(&objects, first).await,
            tree_of(&objects, second).await,
        ];
        let tree = |id: Option<ChangesetId>| id.map(|id| trees[usize::from(id == second)]);
        let lost = trees[1];
        objects.hide_object(lost.hash());
        for (from, to, side) in [
            (Some(first), Some(second), Side::After),
            (Some(second), Some(first), Side::Before),
            (None, Some(second), Side::After),
        ] {
            let error = engine.changed_files(from, to, None, 10).await.unwrap_err();
            assert!(!error.is_retry());
            let found = damage(Err::<(), _>(error.clone()));
            let Damage::Diff {
                before,
                after,
                error: why,
            } = &found
            else {
                panic!("{found:?}");
            };
            assert_eq!((*before, *after), (tree(from), tree(to)));
            assert_eq!(
                *why,
                DiffError::Read {
                    side,
                    error: ReadError::Missing(lost.hash())
                }
            );
            assert_eq!(
                error.to_string(),
                format!(
                    "the repository is damaged: the comparison of {} with {}: {side}: object {} \
                     is missing",
                    tree_name(tree(from)),
                    tree_name(tree(to)),
                    lost.hash()
                )
            );
        }
        // The list of changes does not need the tree.
        let page = engine.file_changes(second, None, 100).await.unwrap();
        assert_eq!(page.changes.len(), 16);
    });
}

#[test]
fn the_tree_of_a_known_changeset_lost_is_damage() {
    run(async {
        let (engine, objects, ids) = hiding().await;
        objects.hide_record(mapping_key::<RootTree>(ids[9]));
        let found = damage(
            engine
                .changed_files(Some(ids[8]), Some(ids[9]), None, 10)
                .await,
        );
        assert!(
            matches!(
                found,
                Damage::Derived(DeriveError::Missing { what: What::Mapping, id })
                    if id == ids[9].hash()
            ),
            "{found:?}"
        );
    });
}

#[test]
fn a_node_of_a_sharded_list_lost_is_damage_naming_the_list() {
    run(async {
        let (engine, objects, ids) = hiding().await;
        let first: Changeset = objects.inner.get_object(ids[8]).await.unwrap().unwrap();
        let FileChanges::Sharded(top) = first.file_changes else {
            panic!("not sharded");
        };
        objects.hide_object(top.hash());
        let error = engine.file_changes(ids[8], None, 10).await.unwrap_err();
        assert!(!error.is_retry());
        let found = damage(Err::<(), _>(error.clone()));
        assert!(
            matches!(
                &found,
                Damage::ChangeList { top: at, error: ReadError::Missing(hash) }
                    if *at == top && *hash == top.hash()
            ),
            "{found:?}"
        );
        assert_eq!(
            error.to_string(),
            format!(
                "the repository is damaged: the list of file changes {top}: object {} is missing",
                top.hash()
            )
        );
        // The files that differ do not need the list.
        let page = engine
            .changed_files(Some(ids[8]), Some(ids[9]), None, 100)
            .await
            .unwrap();
        assert_eq!(page.files.len(), 16);
    });
}
