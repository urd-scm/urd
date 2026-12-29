//! The rules of derivation, on the tree of a changeset: closure under a failure of the
//! store at any call, two derivations at once, and the errors of objects missing or
//! damaged, each naming its id.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use common::{
    Changes, Files, History, Waiting, build, changes, file, files, model, put, put_all, run, walk,
    writes,
};
use urd_derive::{DeriveError, RootTree, What, derive, derived, mapping_key};
use urd_store::{
    Fault, Faulty, InjectedFault, MemObjects, ObjectBackend, ObjectBackendExt, StoreError,
};
use urd_types::changeset::{Changeset, FileChange, FileChanges, Person, Timestamp};
use urd_types::id::{ChangesetId, TreeId};
use urd_types::object::{Object, ObjectType};
use urd_types::shard::NewObject;
use urd_types::tree::{TreeRoot, TreeShard};

/// A history with a merge whose other parent has an unrelated tree, and the files of each
/// changeset: the first parent of every one but the first and the side one is the one
/// before it.
struct Made {
    ids: Vec<ChangesetId>,
    /// The parents of each changeset.
    parents: Vec<Vec<ChangesetId>>,
    files: Vec<Files>,
}

/// Makes the history of [`Made`] in `store`.
async fn make<B: ObjectBackend>(store: B) -> (B, Made) {
    let mut history = History::new(store);
    let mut made = Made {
        ids: Vec::new(),
        parents: Vec::new(),
        files: Vec::new(),
    };
    let first_files = files([
        ("a", file(1)),
        ("d/x", file(2)),
        ("d/y", file(3)),
        ("e/f/g", file(4)),
    ]);
    let side_files = files([("s/t", file(20)), ("u", file(21))]);
    let steps: Vec<Changes> = vec![
        changes([("d/x", put(file(5))), ("n/m", put(file(6)))]),
        changes([("a", FileChange::Delete), ("a/b", put(file(7)))]),
        changes([("e/f", put(file(8))), ("d/y", FileChange::Delete)]),
    ];

    let first = history.commit(&[], &writes(&first_files)).await;
    made.ids.push(first);
    made.parents.push(vec![]);
    made.files.push(first_files);
    let side = history.commit(&[], &writes(&side_files)).await;
    for (i, step) in steps.iter().enumerate() {
        let previous = *made.ids.last().unwrap();
        // The second step is a merge with the side changeset.
        let parents = if i == 1 {
            vec![previous, side]
        } else {
            vec![previous]
        };
        let files = model(made.files.last().unwrap(), step).unwrap();
        made.ids.push(history.commit(&parents, step).await);
        made.parents.push(parents);
        made.files.push(files);
    }
    made.ids.push(side);
    made.parents.push(vec![]);
    made.files.push(side_files);
    (history.store, made)
}

/// Checks rule 1 on what `store` holds: every mapping written has every object of its tree,
/// and its parents' mappings.
async fn check_closure(store: &MemObjects, made: &Made) {
    for (i, id) in made.ids.iter().enumerate() {
        let Some(RootTree(tree)) = derived::<RootTree, _>(store, *id).await.unwrap() else {
            continue;
        };
        assert_eq!(walk(store, tree).await, made.files[i], "an incomplete tree");
        for parent in &made.parents[i] {
            let found = derived::<RootTree, _>(store, *parent).await.unwrap();
            assert!(found.is_some(), "a mapping without its parent's");
        }
    }
}

#[test]
fn every_mapping_has_its_data_and_its_parents_mappings_whatever_call_fails() {
    let (_, clean) = run(make(MemObjects::new()));
    let last = *clean.ids.iter().rev().nth(1).unwrap();
    let expected = common::tree_id(clean.files.iter().rev().nth(1).unwrap());

    let mut failures = 0;
    for n in 0.. {
        let mut failed = false;
        for fault in [Fault::Before, Fault::After] {
            run(async {
                let (store, made) = make(Faulty::new(MemObjects::new())).await;
                store.fail_nth(n, fault);
                match derive::<RootTree, _>(&store, last).await {
                    Ok(RootTree(id)) => assert_eq!(id, expected),
                    Err(DeriveError::Store(StoreError::Failed(cause))) => {
                        assert!(cause.downcast_ref::<InjectedFault>().is_some());
                        failed = true;
                    }
                    Err(error) => panic!("another kind of error: {error:?}"),
                }
                check_closure(store.inner(), &made).await;
                // Healed, the same call ends the work.
                store.heal();
                let RootTree(id) = derive::<RootTree, _>(&store, last).await.unwrap();
                assert_eq!(id, expected);
                check_closure(store.inner(), &made).await;
                for id in &made.ids[..made.ids.len() - 1] {
                    assert!(
                        derived::<RootTree, _>(store.inner(), *id)
                            .await
                            .unwrap()
                            .is_some()
                    );
                }
            });
        }
        if !failed {
            break;
        }
        failures += 1;
    }
    // Every call of a derivation failed in turn: there are dozens.
    assert!(failures > 30, "{failures}");
}

/// Polls `a` and `b` by hand, `a` alone for its first `head` polls, then each in turn,
/// until both end.
fn interleave<A: Future, B: Future>(a: A, b: B, head: usize) -> (A::Output, B::Output) {
    let mut cx = Context::from_waker(Waker::noop());
    let (mut a, mut b) = (pin!(a), pin!(b));
    let (mut out_a, mut out_b) = (None, None);
    let mut polls = 0;
    while out_a.is_none() || out_b.is_none() {
        if out_a.is_none()
            && let Poll::Ready(out) = a.as_mut().poll(&mut cx)
        {
            out_a = Some(out);
        }
        polls += 1;
        if polls > head
            && out_b.is_none()
            && let Poll::Ready(out) = b.as_mut().poll(&mut cx)
        {
            out_b = Some(out);
        }
    }
    (out_a.unwrap(), out_b.unwrap())
}

#[test]
fn two_derivations_at_once_both_succeed_with_one_mapping() {
    let (_, clean) = run(make(MemObjects::new()));
    let last = *clean.ids.iter().rev().nth(1).unwrap();
    let expected = common::tree_id(clean.files.iter().rev().nth(1).unwrap());
    // Every head start, from none to the whole of one derivation.
    for head in 0..200 {
        let (store, made) = run(make(MemObjects::new()));
        let waiting = Waiting(store.clone());
        let (one, two) = interleave(
            derive::<RootTree, _>(&waiting, last),
            derive::<RootTree, _>(&waiting, last),
            head,
        );
        assert_eq!(one.unwrap(), RootTree(expected));
        assert_eq!(two.unwrap(), RootTree(expected));
        run(check_closure(&store, &made));
    }
}

/// A first changeset whose mapping names the tree `root`, of which the store holds the
/// objects `objects`, and a second one with `changes` on it.
async fn on_tree(
    root: TreeId,
    objects: Vec<NewObject>,
    changes: &Changes,
) -> (MemObjects, ChangesetId) {
    let mut history = History::new(MemObjects::new());
    let first = history.commit(&[], &Changes::new()).await;
    let second = history.commit(&[first], changes).await;
    let store = history.store;
    put_all(&store, objects).await;
    store
        .set_record(
            mapping_key::<RootTree>(first),
            root.hash().as_bytes().to_vec(),
        )
        .await
        .unwrap();
    (store, second)
}

#[test]
fn a_missing_node_of_the_parents_tree_is_missing_with_its_id() {
    let base = files([("d/x", file(1)), ("e/y", file(2))]);
    let (root, objects) = build(&base);
    // The tree of `d`.
    let d = objects
        .iter()
        .find(|object| {
            matches!(
                TreeRoot::from_bytes(&object.bytes),
                Ok(TreeRoot::Flat(tree)) if tree.entries.contains_key("x")
            )
        })
        .unwrap()
        .hash;
    let kept = objects
        .into_iter()
        .filter(|object| object.hash != d)
        .collect();
    run(async {
        let (store, second) = on_tree(root, kept, &changes([("d/z", put(file(3)))])).await;
        let error = derive::<RootTree, _>(&store, second).await.unwrap_err();
        assert!(
            matches!(error, DeriveError::Missing { what: What::Tree, id } if id == d),
            "{error:?}"
        );
        assert_eq!(derived::<RootTree, _>(&store, second).await.unwrap(), None);

        // A change elsewhere does not read it.
        let (store, second) = on_tree(
            root,
            build(&base)
                .1
                .into_iter()
                .filter(|object| object.hash != d)
                .collect(),
            &changes([("e/z", put(file(3)))]),
        )
        .await;
        derive::<RootTree, _>(&store, second).await.unwrap();
    });
}

#[test]
fn a_missing_shard_of_a_large_directory_is_missing_with_its_id() {
    let base: Files = (0..3_000_u64)
        .map(|i| (common::path(&format!("big/f{i:05}")), file(i)))
        .collect();
    let (root, objects) = build(&base);
    let shards: Vec<&NewObject> = objects
        .iter()
        .filter(|object| object.ty == ObjectType::TreeShard)
        .collect();
    assert!(shards.len() > 2);
    // The deletion of the first file of every shard of level 0 meets every shard.
    let firsts: Changes = shards
        .iter()
        .filter_map(|shard| match TreeShard::from_bytes(&shard.bytes).unwrap() {
            TreeShard::Entries(entries) => entries.keys().next().cloned(),
            TreeShard::Pointers { .. } => None,
        })
        .map(|name| (common::path(&format!("big/{name}")), FileChange::Delete))
        .collect();
    run(async {
        for shard in &shards {
            let kept = objects
                .iter()
                .filter(|object| object.hash != shard.hash)
                .cloned()
                .collect();
            let (store, second) = on_tree(root, kept, &firsts).await;
            let error = derive::<RootTree, _>(&store, second).await.unwrap_err();
            assert!(
                matches!(error, DeriveError::Missing { what: What::Tree, id } if id == shard.hash),
                "{error:?}"
            );
        }
    });
}

/// An object of type `ty` with these bytes.
fn object(ty: ObjectType, bytes: &[u8]) -> NewObject {
    NewObject {
        ty,
        hash: ty.hash(bytes),
        bytes: bytes.to_vec(),
    }
}

#[test]
fn a_damaged_node_of_the_parents_tree_is_damaged_with_its_id() {
    // Bytes stored as a tree, which don't decode as one; and an object of another type
    // under the id of the tree.
    for object in [
        object(ObjectType::Tree, b"not a tree"),
        object(ObjectType::Content, b"contents"),
    ] {
        let id = object.hash;
        run(async {
            let changes = changes([("a", put(file(1)))]);
            let (store, second) = on_tree(TreeId::from_hash(id), vec![object], &changes).await;
            let error = derive::<RootTree, _>(&store, second).await.unwrap_err();
            assert!(
                matches!(error, DeriveError::Damaged { what: What::Tree, id: at, .. } if at == id),
                "{error:?}"
            );
        });
    }
}

#[test]
fn a_missing_node_of_a_sharded_list_of_changes_is_missing_with_its_id() {
    run(async {
        let store = MemObjects::new();
        let many: Changes = (0..2_000_u64)
            .map(|i| (common::path(&format!("f{i:05}")), put(file(i))))
            .collect();
        let mut nodes = Vec::new();
        let built = FileChanges::build(&[], &many, |node| nodes.push(node)).unwrap();
        assert!(matches!(built.file_changes, FileChanges::Sharded(_)));
        let author = Person {
            name: "Ada".into(),
            email: "ada@example.com".into(),
        };
        let mut changeset = Changeset::new(
            author,
            Timestamp {
                millis: 0,
                offset_minutes: 0,
            },
        );
        changeset.file_changes = built.file_changes;
        // The first node of the lowest level.
        let lost = nodes[0].hash;
        put_all(&store, nodes.into_iter().skip(1).collect()).await;
        let id = store.put_object(&changeset).await.unwrap();

        let error = derive::<RootTree, _>(&store, id).await.unwrap_err();
        assert!(
            matches!(error, DeriveError::Missing { what: What::FileChanges, id } if id == lost),
            "{error:?}"
        );
    });
}
