//! The rules of derived values, on git's tree of a changeset: a history of 100,000
//! changesets never derived is derived in one call on a small stack; two derivations at
//! once both succeed and write the same records; a failure of the store at any call leaves
//! every mapping with what it names, and the same call again finishes the work.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use common::{Changes, History, Waiting, changes, kept_extra, oid, run, stored};
use urd_derive::{DeriveError, GitTree, Kept, KeptValue, RootTree, derive, derived, git_tree_key};
use urd_git::oid::Oid;
use urd_store::{
    Fault, Faulty, InjectedFault, MemObjects, ObjectBackend, ObjectBackendExt, StoreError,
};
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::ChangesetId;
use urd_types::tree::{Entry, Tree};

const SUBMODULE: &str = "0123456789abcdef0123456789abcdef01234567";

/// A history that keeps submodules, many of them for a while (stored apart), and modes,
/// with a merge; its changesets in order, each with its parents.
async fn make<B: ObjectBackend>(store: B) -> (B, Vec<(ChangesetId, Vec<ChangesetId>)>) {
    let mut history = History::new(store.clone());
    let sub = oid(SUBMODULE);
    let mut made = Vec::new();
    let (a, _) = stored(&store, b"a\n", FileKind::Regular).await;
    let (b, _) = stored(&store, b"b\n", FileKind::Executable).await;
    let (c, _) = stored(&store, b"c\n", FileKind::Symlink).await;

    let c0 = history
        .commit(
            &[],
            &changes([("a", a.clone()), ("d/b", b.clone()), ("e/f/c", c)]),
        )
        .await;
    made.push((c0, vec![]));
    let one = kept_extra(&[(b"d/s", Some(("160000", sub)))], &[("a", Some("100664"))]);
    let c1 = history
        .commit_with(&[c0], &changes([("g", a.clone())]), one)
        .await;
    made.push((c1, vec![c0]));
    let paths: Vec<Vec<u8>> = (0..40).map(|i| format!("m/s{i:03}").into_bytes()).collect();
    let many: Vec<_> = paths
        .iter()
        .map(|path| (path.as_slice(), Some(("160000", sub))))
        .collect();
    let c2 = history
        .commit_with(
            &[c1],
            &changes([("d/b", FileChange::Delete)]),
            kept_extra(&many, &[]),
        )
        .await;
    made.push((c2, vec![c1]));
    let side = history.commit(&[c0], &changes([("h", b)])).await;
    made.push((side, vec![c0]));
    let c3 = history.commit(&[c2, side], &changes([("h", a)])).await;
    made.push((c3, vec![c2, side]));
    let back = kept_extra(&[(b"d/s", None)], &[("a", None)]);
    let c4 = history.commit_with(&[c3], &Changes::new(), back).await;
    made.push((c4, vec![c3]));
    (store, made)
}

/// The values of every changeset of the history in `store`, derived without a fault.
async fn clean() -> BTreeMap<ChangesetId, GitTree> {
    let (store, made) = make(MemObjects::new()).await;
    let mut values = BTreeMap::new();
    for (id, _) in &made {
        values.insert(*id, derive::<GitTree, _>(&store, *id).await.unwrap());
    }
    values
}

/// Checks the rules on what `store` holds: every mapping written is the value of a clean
/// derivation, names a stored content when it stores what is kept apart, and comes with
/// the mappings of its parents; every record of a directory's git id is right.
async fn check_closure(
    store: &MemObjects,
    made: &[(ChangesetId, Vec<ChangesetId>)],
    clean: &BTreeMap<ChangesetId, GitTree>,
) {
    for (id, parents) in made {
        let Some(value) = derived::<GitTree, _>(store, *id).await.unwrap() else {
            continue;
        };
        assert_eq!(&value, &clean[id], "a mapping that differs");
        if let KeptValue::Stored(content) = value.kept {
            let bytes = store.get_content(content).await.unwrap().unwrap();
            assert!(Kept::from_bytes(&bytes).is_some());
        }
        for parent in parents {
            assert!(
                derived::<GitTree, _>(store, *parent)
                    .await
                    .unwrap()
                    .is_some(),
                "a mapping without its parent's"
            );
        }
        // Its tree is derived, and each directory recorded holds the right git id: the one
        // a fresh store computes for a changeset of the same files.
        let RootTree(root) = derived::<RootTree, _>(store, *id).await.unwrap().unwrap();
        check_records(store, root).await;
    }
}

/// Checks that every directory of the tree `root` that has a record of its git id has the
/// id git gives what it holds.
async fn check_records(store: &MemObjects, root: urd_types::id::TreeId) {
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        let tree = Tree::read_async(id, urd_store::StoreFetch::new(store))
            .await
            .unwrap();
        if let Some(bytes) = store.record(&git_tree_key(id)).await.unwrap() {
            assert_eq!(
                bytes,
                git_of(store, &tree).await.as_bytes(),
                "a wrong record"
            );
        }
        for entry in tree.entries.values() {
            if let Entry::Dir { tree, .. } = entry {
                stack.push(*tree);
            }
        }
    }
}

/// Git's id of the plain directory `tree`, from the infos of its files, walked here.
async fn git_of(store: &MemObjects, tree: &Tree) -> Oid {
    let mut leaves = common::GitLeaves::new();
    let mut stack: Vec<(String, Tree)> = vec![(String::new(), tree.clone())];
    while let Some((dir, tree)) = stack.pop() {
        for (name, entry) in &tree.entries {
            let path = if dir.is_empty() {
                name.to_string()
            } else {
                format!("{dir}/{name}")
            };
            match entry {
                Entry::File { content, kind, .. } => {
                    let info = urd_derive::content_info(store, *content)
                        .await
                        .unwrap()
                        .unwrap();
                    let mode = common::git_mode(*kind).to_owned();
                    leaves.insert(path.into_bytes(), (mode, info.git.unwrap()));
                }
                Entry::Conflict { .. } => panic!("a conflict at {path}"),
                Entry::Dir { tree, .. } => {
                    let inner = Tree::read_async(*tree, urd_store::StoreFetch::new(store))
                        .await
                        .unwrap();
                    stack.push((path, inner));
                }
            }
        }
    }
    common::git_model(&leaves, &BTreeMap::new())
}

#[test]
fn every_mapping_names_what_is_there_whatever_call_fails_and_the_same_call_finishes() {
    let clean = run(clean());
    let mut failures = 0;
    for n in 0.. {
        let mut failed = false;
        for fault in [Fault::Before, Fault::After] {
            run(async {
                let (store, made) = make(Faulty::new(MemObjects::new())).await;
                let last = made.last().unwrap().0;
                store.fail_nth(n, fault);
                match derive::<GitTree, _>(&store, last).await {
                    Ok(value) => assert_eq!(value, clean[&last]),
                    Err(DeriveError::Store(StoreError::Failed(cause))) => {
                        assert!(cause.downcast_ref::<InjectedFault>().is_some());
                        failed = true;
                    }
                    Err(error) => panic!("another kind of error: {error:?}"),
                }
                check_closure(store.inner(), &made, &clean).await;
                // Healed, the same call ends the work.
                store.heal();
                assert_eq!(
                    derive::<GitTree, _>(&store, last).await.unwrap(),
                    clean[&last]
                );
                check_closure(store.inner(), &made, &clean).await;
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
fn two_derivations_at_once_both_succeed_with_the_same_records() {
    let clean = run(clean());
    // Every head start, from none to the whole of one derivation.
    for head in 0..400 {
        let (store, made) = run(make(MemObjects::new()));
        let last = made.last().unwrap().0;
        let waiting = Waiting(store.clone());
        let (one, two) = interleave(
            derive::<GitTree, _>(&waiting, last),
            derive::<GitTree, _>(&waiting, last),
            head,
        );
        assert_eq!(one.unwrap(), clean[&last]);
        assert_eq!(two.unwrap(), clean[&last]);
        run(check_closure(&store, &made, &clean));
    }
}

#[test]
fn a_history_of_100_000_changesets_never_derived_is_derived_on_a_small_stack() {
    let sub = oid(SUBMODULE);
    let (store, ids) = run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let (a, _) = stored(&store, b"a\n", FileKind::Regular).await;
        let (b, _) = stored(&store, b"b\n", FileKind::Regular).await;
        let mut ids = vec![
            history
                .commit(&[], &changes([("d/a", a.clone()), ("e/b", b.clone())]))
                .await,
        ];
        for i in 1..100_000_u64 {
            let parent = *ids.last().unwrap();
            let id = match i {
                // A submodule for a while, and a file changed now and then.
                50_000 => {
                    let put = kept_extra(&[(b"d/s", Some(("160000", sub)))], &[]);
                    history.commit_with(&[parent], &Changes::new(), put).await
                }
                70_000 => {
                    let gone = kept_extra(&[(b"d/s", None)], &[]);
                    history.commit_with(&[parent], &Changes::new(), gone).await
                }
                _ if i % 10_000 == 0 => {
                    let file = if (i / 10_000) % 2 == 0 { &a } else { &b };
                    history
                        .commit(&[parent], &changes([("e/b", file.clone())]))
                        .await
                }
                _ => history.commit(&[parent], &Changes::new()).await,
            };
            ids.push(id);
        }
        (store, ids)
    });
    let last = *ids.last().unwrap();

    // One worker thread with a small stack: a recursion once per changeset would overflow
    // it many times over.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_stack_size(256 << 10)
        .build()
        .unwrap();
    let task = runtime.spawn({
        let store = store.clone();
        async move { derive::<GitTree, _>(&store, last).await }
    });
    let value = runtime.block_on(task).unwrap().unwrap();
    assert_eq!(value.kept, KeptValue::Nothing);
    run(async {
        let at = |i: usize| ids[i];
        let first = derived::<GitTree, _>(&store, at(0)).await.unwrap().unwrap();
        let with_sub = derived::<GitTree, _>(&store, at(60_000))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(with_sub.kept, KeptValue::Held(_)));
        assert_ne!(with_sub.id, first.id);
        for id in &ids {
            assert!(derived::<GitTree, _>(&store, *id).await.unwrap().is_some());
        }
        // The last changes back the file of the first: the same tree.
        assert_eq!(value.id, first.id);
    });
}
