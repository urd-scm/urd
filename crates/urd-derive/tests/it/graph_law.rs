//! The law, by property: whatever the history (lines, merges, several roots, merges of
//! merges), the graph record derived for each changeset is the one the dense graph gives,
//! whatever the order of the derivations; the queries over the store answer as the graph's
//! own; and deriving the tree and the graph record of one history gives the mappings that
//! deriving each alone gives.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::collections::BTreeSet;

use common::{Changes, History, file, graph_record, make_graph, path, put, run};
use proptest::collection::vec;
use proptest::prelude::*;
use urd_derive::{Derived, GraphRecord, RootTree, StoredRecords, derive, derived, mapping_key};
use urd_graph::stored::{first_parent_ancestor, is_ancestor, merge_bases, range};
use urd_store::{MemObjects, ObjectBackend};
use urd_types::id::ChangesetId;

/// How a changeset is made after the first, which is a root.
#[derive(Clone, Debug)]
enum Step {
    /// Another root.
    Root,
    /// One parent, this many changesets back: 0 is the one just made.
    Child(usize),
    /// Several parents, each this many back, first parent first; one named twice counts
    /// once.
    Merge(Vec<usize>),
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        1 => Just(Step::Root),
        8 => prop_oneof![3 => Just(0_usize), 1 => 0..64_usize].prop_map(Step::Child),
        3 => vec(0..16_usize, 2..5).prop_map(Step::Merge),
    ]
}

/// The parents of each changeset that `steps` make, by place.
fn shape(steps: &[Step]) -> Vec<Vec<usize>> {
    let mut shape: Vec<Vec<usize>> = vec![vec![]];
    for step in steps {
        let len = shape.len();
        let back = |n: usize| len - 1 - n % len;
        let parents = match step {
            Step::Root => vec![],
            Step::Child(n) => vec![back(*n)],
            Step::Merge(backs) => {
                let mut seen = BTreeSet::new();
                backs
                    .iter()
                    .map(|&n| back(n))
                    .filter(|&parent| seen.insert(parent))
                    .collect()
            }
        };
        shape.push(parents);
    }
    shape
}

/// The changesets that are no changeset's parent, by place.
fn heads(shape: &[Vec<usize>]) -> Vec<usize> {
    let parents: BTreeSet<usize> = shape.iter().flatten().copied().collect();
    (0..shape.len())
        .filter(|place| !parents.contains(place))
        .collect()
}

/// The order of the calls that derive a history.
#[derive(Clone, Debug)]
enum Order {
    /// Parents first, one call each, each time picking among the changesets whose parents
    /// are derived.
    Valid,
    /// Any order, one call each: a call derives on the way the ancestors not derived yet.
    Any,
    /// One call at each head.
    Heads,
}

fn order() -> impl Strategy<Value = Order> {
    prop_oneof![Just(Order::Valid), Just(Order::Any), Just(Order::Heads)]
}

/// The places of the changesets of `shape` to derive, one call each, in `order`, drawn
/// with `picks`.
fn calls(shape: &[Vec<usize>], order: &Order, picks: &[usize]) -> Vec<usize> {
    let mut pick = picks.iter().cycle().copied();
    match order {
        Order::Valid => {
            let mut done = vec![false; shape.len()];
            let mut calls = Vec::new();
            while calls.len() < shape.len() {
                let ready: Vec<usize> = (0..shape.len())
                    .filter(|&place| !done[place] && shape[place].iter().all(|&p| done[p]))
                    .collect();
                let next = ready[pick.next().unwrap() % ready.len()];
                done[next] = true;
                calls.push(next);
            }
            calls
        }
        Order::Any => {
            let mut places: Vec<usize> = (0..shape.len()).collect();
            for i in (1..places.len()).rev() {
                places.swap(i, pick.next().unwrap() % (i + 1));
            }
            places
        }
        Order::Heads => {
            let mut heads = heads(shape);
            for i in (1..heads.len()).rev() {
                heads.swap(i, pick.next().unwrap() % (i + 1));
            }
            heads
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn the_derived_record_of_each_changeset_is_the_graphs(
        steps in vec(step(), 0..48),
        order in order(),
        picks in vec(any::<usize>(), 1..64),
    ) {
        let shape = shape(&steps);
        run(async {
            let mut history = History::new(MemObjects::new());
            let (ids, graph) = make_graph(&mut history, &shape).await;
            let store = history.store;
            for place in calls(&shape, &order, &picks) {
                let GraphRecord(record) = derive::<GraphRecord, _>(&store, ids[place])
                    .await
                    .unwrap();
                prop_assert_eq!(&record, &graph_record(&graph, ids[place]).await);
            }
            for &id in &ids {
                let found = derived::<GraphRecord, _>(&store, id).await.unwrap();
                prop_assert_eq!(found, Some(GraphRecord(graph_record(&graph, id).await)));
            }
            Ok(())
        })?;
    }

    #[test]
    fn queries_over_the_store_answer_as_the_graph(
        steps in vec(step(), 0..16),
        lists in vec((vec(any::<usize>(), 0..4), vec(any::<usize>(), 0..4)), 1..8),
    ) {
        let shape = shape(&steps);
        run(async {
            let mut history = History::new(MemObjects::new());
            let (ids, graph) = make_graph(&mut history, &shape).await;
            let store = history.store;
            for head in heads(&shape) {
                derive::<GraphRecord, _>(&store, ids[head]).await.unwrap();
            }
            let source = StoredRecords::new(&store);
            for &a in &ids {
                for &b in &ids {
                    prop_assert_eq!(
                        is_ancestor(source, a, b).await.unwrap(),
                        graph.is_ancestor(a, b).unwrap()
                    );
                    prop_assert_eq!(
                        merge_bases(source, a, b).await.unwrap(),
                        graph.merge_bases(a, b).unwrap()
                    );
                }
                let depth = graph.record(a).unwrap().p1_depth;
                for n in 0..=u64::from(depth) + 1 {
                    prop_assert_eq!(
                        first_parent_ancestor(source, a, n).await.unwrap(),
                        graph.first_parent_ancestor(a, n).unwrap()
                    );
                }
            }
            for (exclude, include) in &lists {
                let pick = |places: &Vec<usize>| -> Vec<ChangesetId> {
                    places.iter().map(|&place| ids[place % ids.len()]).collect()
                };
                let (exclude, include) = (pick(exclude), pick(include));
                let mut walk = range(source, &exclude, &include).await.unwrap();
                let mut given = Vec::new();
                while let Some(id) = walk.next(source).await.unwrap() {
                    given.push(id);
                }
                let expected: Vec<ChangesetId> = graph.range(&exclude, &include).unwrap().collect();
                prop_assert_eq!(given, expected);
            }
            Ok(())
        })?;
    }

    #[test]
    fn the_tree_and_the_graph_record_of_one_history_are_each_what_they_are_alone(
        steps in vec(step(), 0..24),
        mixed in vec((any::<bool>(), any::<usize>()), 0..32),
        tree_first in any::<bool>(),
    ) {
        let shape = shape(&steps);
        run(async {
            let (both, ids) = with_files(&shape).await;
            let (trees, same) = with_files(&shape).await;
            prop_assert_eq!(&same, &ids);
            let (graphs, same) = with_files(&shape).await;
            prop_assert_eq!(&same, &ids);

            // One store derives both, in the order drawn, then both at every head, in
            // either order; the others one each.
            for &(tree, place) in &mixed {
                let id = ids[place % ids.len()];
                if tree {
                    derive::<RootTree, _>(&both, id).await.unwrap();
                } else {
                    derive::<GraphRecord, _>(&both, id).await.unwrap();
                }
            }
            for head in heads(&shape) {
                let id = ids[head];
                if tree_first {
                    derive::<RootTree, _>(&both, id).await.unwrap();
                    derive::<GraphRecord, _>(&both, id).await.unwrap();
                } else {
                    derive::<GraphRecord, _>(&both, id).await.unwrap();
                    derive::<RootTree, _>(&both, id).await.unwrap();
                }
                derive::<RootTree, _>(&trees, id).await.unwrap();
                derive::<GraphRecord, _>(&graphs, id).await.unwrap();
            }

            for &id in &ids {
                let tree = mapping::<RootTree>(&trees, id).await;
                let graph = mapping::<GraphRecord>(&graphs, id).await;
                prop_assert!(tree.is_some() && graph.is_some());
                prop_assert_eq!(&mapping::<RootTree>(&both, id).await, &tree);
                prop_assert_eq!(&mapping::<GraphRecord>(&both, id).await, &graph);
                // Each alone writes no mapping of the other.
                prop_assert_eq!(mapping::<GraphRecord>(&trees, id).await, None);
                prop_assert_eq!(mapping::<RootTree>(&graphs, id).await, None);
            }
            Ok(())
        })?;
    }
}

/// The bytes of the mapping of `id` to its value of `T`, if there is one.
async fn mapping<T: Derived>(store: &MemObjects, id: ChangesetId) -> Option<Vec<u8>> {
    store.record(&mapping_key::<T>(id)).await.unwrap()
}

/// The history of `shape` in a new store, each changeset writing one file of its own, in
/// one of three directories: so that each tree differs from its first parent's.
async fn with_files(shape: &[Vec<usize>]) -> (MemObjects, Vec<ChangesetId>) {
    let mut history = History::new(MemObjects::new());
    let mut ids: Vec<ChangesetId> = Vec::with_capacity(shape.len());
    for (i, places) in shape.iter().enumerate() {
        let parents: Vec<ChangesetId> = places.iter().map(|&place| ids[place]).collect();
        let n = u64::try_from(i).unwrap();
        let changes: Changes = [(path(&format!("d{}/f{i}", i % 3)), put(file(n)))].into();
        ids.push(history.commit(&parents, &changes).await);
    }
    (history.store, ids)
}

/// The helpers of this file make the history and the orders they are told.
#[test]
fn the_helpers_make_the_history_they_are_told() {
    let shape = shape(&[
        Step::Child(0),
        Step::Root,
        Step::Merge(vec![0, 1]),
        Step::Merge(vec![3, 0, 0]),
    ]);
    assert_eq!(shape, [vec![], vec![0], vec![], vec![2, 1], vec![0, 3]]);
    assert_eq!(heads(&shape), [4]);
    for order in [Order::Valid, Order::Any, Order::Heads] {
        let calls = calls(&shape, &order, &[7, 3, 5]);
        let mut sorted = calls.clone();
        sorted.sort_unstable();
        let all: &[usize] = if matches!(order, Order::Heads) {
            &[4]
        } else {
            &[0, 1, 2, 3, 4]
        };
        assert_eq!(sorted, all);
        if matches!(order, Order::Valid) {
            for (i, &place) in calls.iter().enumerate() {
                assert!(
                    shape[place]
                        .iter()
                        .all(|parent| calls[..i].contains(parent))
                );
            }
        }
    }
    let graph = run(async {
        let mut history = History::new(MemObjects::new());
        make_graph(&mut history, &shape).await.1
    });
    assert_eq!(graph.len(), 5);
}
