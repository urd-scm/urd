//! The graph record when the store fails or holds wrong records: a failure of the store at
//! any call, a mapping that is not a record, records that contradict each other, a mapping
//! missing under a derivation or a query. Each case is made by hand and expects an exact
//! error, naming the changesets at fault.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::collections::BTreeSet;
use std::future::Future;

use common::{History, graph_record, make_graph, run};
use urd_derive::{
    DeriveError, Derived, GraphRecord, StoredRecords, What, derive, derived, mapping_key,
};
use urd_graph::Graph;
use urd_graph::stored::{
    QueryError, Record, first_parent_ancestor, is_ancestor, merge_bases, range,
};
use urd_store::{
    Fault, Faulty, InjectedFault, MemObjects, ObjectBackend, Put, SetOnce, StoreError, Stored,
};
use urd_types::Hash;
use urd_types::changeset::{Changeset, Person, Timestamp};
use urd_types::id::ChangesetId;
use urd_types::object::ObjectType;

/// A history with merges, so that a record reads more than its parents' (see `graph.rs`).
fn shape() -> Vec<Vec<usize>> {
    vec![
        vec![],
        vec![0],
        vec![1],
        vec![0],
        vec![2, 3],
        vec![],
        vec![5],
        vec![4, 6],
        vec![7],
        vec![3],
        vec![8, 9, 6],
        vec![10],
    ]
}

/// A line of four changesets, `a` to `d`, at first-parent depths 0 to 3.
const LINE: [&[usize]; 4] = [&[], &[0], &[1], &[2]];

/// The changesets of [`LINE`] in `store`, not derived, and their graph.
async fn line<B: ObjectBackend>(store: B) -> (B, [ChangesetId; 4], Graph) {
    let mut history = History::new(store);
    let parents: Vec<Vec<usize>> = LINE.iter().map(|parents| parents.to_vec()).collect();
    let (ids, graph) = make_graph(&mut history, &parents).await;
    (history.store, ids.try_into().unwrap(), graph)
}

/// Writes the mapping of `id` to `bytes` by hand.
async fn set<B: ObjectBackend>(store: &B, id: ChangesetId, bytes: Vec<u8>) {
    store
        .set_record(mapping_key::<GraphRecord>(id), bytes)
        .await
        .unwrap();
}

/// Whether `error` is a failure that the store was told to make.
fn injected(error: &DeriveError) -> bool {
    matches!(error, DeriveError::Store(StoreError::Failed(cause)) if cause.downcast_ref::<InjectedFault>().is_some())
}

#[test]
fn whatever_call_fails_every_mapping_has_its_parents_and_a_retry_ends_the_work() {
    let mut failures = 0;
    for n in 0.. {
        let mut failed = false;
        for fault in [Fault::Before, Fault::After] {
            run(async {
                let mut history = History::new(Faulty::new(MemObjects::new()));
                let (ids, graph) = make_graph(&mut history, &shape()).await;
                let store = history.store;
                let head = *ids.last().unwrap();
                store.fail_nth(n, fault);
                match derive::<GraphRecord, _>(&store, head).await {
                    Ok(GraphRecord(record)) => assert_eq!(record, graph_record(&graph, head).await),
                    Err(error) if injected(&error) => failed = true,
                    Err(error) => panic!("another kind of error: {error:?}"),
                }
                // Every mapping written is the graph's, with its parents' mappings.
                for &id in &ids {
                    let Some(GraphRecord(record)) =
                        derived::<GraphRecord, _>(store.inner(), id).await.unwrap()
                    else {
                        continue;
                    };
                    assert_eq!(record, graph_record(&graph, id).await);
                    for parent in graph.parents(id).unwrap() {
                        let found = derived::<GraphRecord, _>(store.inner(), parent).await;
                        assert!(found.unwrap().is_some(), "a mapping without its parent's");
                    }
                }
                // Healed, the same call ends the work.
                store.heal();
                let GraphRecord(record) = derive::<GraphRecord, _>(&store, head).await.unwrap();
                assert_eq!(record, graph_record(&graph, head).await);
                for &id in &ids {
                    let found = derived::<GraphRecord, _>(store.inner(), id).await.unwrap();
                    assert_eq!(found, Some(GraphRecord(graph_record(&graph, id).await)));
                }
            });
        }
        if !failed {
            break;
        }
        failures += 1;
    }
    // Every call of the derivation failed in turn: each changeset read once, the mappings
    // of the parents and of the ancestors the records jump to, a dozen written. 47 counted.
    assert!(failures >= 47, "{failures}");
}

#[test]
fn a_failure_of_the_store_in_a_query_is_the_stores_and_a_step_can_be_taken_again() {
    run(async {
        let mut history = History::new(Faulty::new(MemObjects::new()));
        let (ids, graph) = make_graph(&mut history, &shape()).await;
        let store = history.store;
        derive::<GraphRecord, _>(&store, ids[11]).await.unwrap();

        // Each call of three queries fails in turn.
        let mut failures = 0;
        for n in 0.. {
            store.heal();
            store.fail_nth(n, Fault::Before);
            let source = StoredRecords::new(&store);
            let results = [
                is_ancestor(source, ids[5], ids[11])
                    .await
                    .map(|answer| assert!(answer)),
                first_parent_ancestor(source, ids[11], 5)
                    .await
                    .map(|answer| assert_eq!(answer, Some(ids[2]))),
                merge_bases(source, ids[8], ids[9])
                    .await
                    .map(|answer| assert_eq!(answer, [ids[3]])),
            ];
            let mut failed = false;
            for result in results {
                match result {
                    Ok(()) => {}
                    Err(QueryError::Source(error)) if injected(&error) => failed = true,
                    Err(error) => panic!("another kind of error: {error:?}"),
                }
            }
            if !failed {
                break;
            }
            failures += 1;
        }
        // 23 counted.
        assert!(failures >= 23, "{failures}");

        // Each step of a range fails at its n-th call, then is taken again: the range gives
        // every changeset once, in order.
        let expected: Vec<ChangesetId> = graph.range(&[ids[3]], &[ids[11]]).unwrap().collect();
        for n in 0..3 {
            store.heal();
            let source = StoredRecords::new(&store);
            let mut walk = range(source, &[ids[3]], &[ids[11]]).await.unwrap();
            let mut given = Vec::new();
            let mut failed = 0;
            for _ in 0..=expected.len() {
                store.fail_nth(n, Fault::Before);
                let first = walk.next(source).await;
                store.heal();
                let next = match first {
                    Err(QueryError::Source(error)) if injected(&error) => {
                        failed += 1;
                        walk.next(source).await
                    }
                    other => other,
                };
                match next.unwrap() {
                    Some(id) => given.push(id),
                    None => break,
                }
            }
            assert_eq!(given, expected);
            assert!(failed > 0, "no step failed at its call {n}");
        }
    });
}

#[test]
fn a_mapping_that_is_not_a_record_is_damage_naming_its_changeset() {
    run(async {
        // The mapping of a parent.
        let (store, [a, b, c, _], _) = line(MemObjects::new()).await;
        derive::<GraphRecord, _>(&store, a).await.unwrap();
        set(&store, b, b"not a record".to_vec()).await;
        let error = derive::<GraphRecord, _>(&store, c).await.unwrap_err();
        assert!(
            matches!(error, DeriveError::Damaged { what: What::Mapping, id, .. } if id == b.hash()),
            "{error:?}"
        );
        assert_eq!(derived::<GraphRecord, _>(&store, c).await.unwrap(), None);

        // The mapping of an ancestor that the record of a new changeset reads beyond its
        // parent: the jump target of `c`, at depth 2, is `b`, at depth 1.
        let (store, [a, b, c, d], graph) = line(MemObjects::new()).await;
        set(&store, a, Record::ROOT.encode()).await;
        set(&store, b, b"\xa1\x01\x00".to_vec()).await;
        set(&store, c, graph_record(&graph, c).await.encode()).await;
        let error = derive::<GraphRecord, _>(&store, d).await.unwrap_err();
        assert!(
            matches!(error, DeriveError::Damaged { what: What::Mapping, id, .. } if id == b.hash()),
            "{error:?}"
        );
        assert_eq!(derived::<GraphRecord, _>(&store, d).await.unwrap(), None);

        // In a query: the frontier of `c` climbs the skip tree through `b`.
        let source = StoredRecords::new(&store);
        let error = is_ancestor(source, a, c).await.unwrap_err();
        assert!(
            matches!(
                error,
                QueryError::Source(DeriveError::Damaged { what: What::Mapping, id, .. })
                    if id == b.hash()
            ),
            "{error:?}"
        );
        let error = range(source, &[], &[b]).await.unwrap_err();
        assert!(
            matches!(
                error,
                QueryError::Source(DeriveError::Damaged { what: What::Mapping, id, .. })
                    if id == b.hash()
            ),
            "{error:?}"
        );
    });
}

#[test]
fn a_record_that_contradicts_the_record_it_names_is_damage_at_its_changeset() {
    run(async {
        // `b` claims a generation above that of `c`, its child: the jump from `c` to `b`
        // does not go down.
        let (store, [a, b, c, d], graph) = line(MemObjects::new()).await;
        let lie = Record {
            generation: 5,
            ..graph_record(&graph, b).await
        };
        lie.check().unwrap();
        set(&store, a, Record::ROOT.encode()).await;
        set(&store, b, lie.encode()).await;
        set(&store, c, graph_record(&graph, c).await.encode()).await;

        let error = derive::<GraphRecord, _>(&store, d).await.unwrap_err();
        let DeriveError::Damaged {
            what: What::Mapping,
            id,
            ref cause,
        } = error
        else {
            panic!("not damage: {error:?}");
        };
        assert_eq!(id, c.hash());
        assert!(cause.to_string().contains(&c.to_string()), "{cause}");
        assert!(error.to_string().contains("contradicts"), "{error}");
        assert_eq!(derived::<GraphRecord, _>(&store, d).await.unwrap(), None);

        let error = is_ancestor(StoredRecords::new(&store), a, c)
            .await
            .unwrap_err();
        assert!(
            matches!(error, QueryError::Inconsistent { id } if id == c),
            "{error:?}"
        );
    });
}

#[test]
fn a_generation_that_skips_is_refused_by_a_walk_over_parents() {
    run(async {
        // `c` claims generation 10, still above `b`, its parent, but not one above it. The
        // child `d` of `c` is derived from it, consistent with it.
        let (store, [a, b, c, d], graph) = line(MemObjects::new()).await;
        let lie = Record {
            generation: 10,
            ..graph_record(&graph, c).await
        };
        lie.check().unwrap();
        set(&store, a, Record::ROOT.encode()).await;
        set(&store, b, graph_record(&graph, b).await.encode()).await;
        set(&store, c, lie.encode()).await;
        let GraphRecord(record) = derive::<GraphRecord, _>(&store, d).await.unwrap();
        assert_eq!(record.generation, 11);

        // Every hop of ancestry goes down: it answers.
        let source = StoredRecords::new(&store);
        assert!(is_ancestor(source, a, d).await.unwrap());
        assert_eq!(first_parent_ancestor(source, d, 2).await.unwrap(), Some(b));
        // A range reads the parents of each changeset it gives, and sees it at `c`.
        let mut walk = range(source, &[], &[d]).await.unwrap();
        assert_eq!(walk.next(source).await.unwrap(), Some(d));
        let error = walk.next(source).await.unwrap_err();
        assert!(
            matches!(error, QueryError::Inconsistent { id } if id == c),
            "{error:?}"
        );
    });
}

/// A store that hides the records whose keys it is given, as if they were never written.
#[derive(Clone)]
struct Hiding<B> {
    inner: B,
    hidden: BTreeSet<Vec<u8>>,
}

impl<B: ObjectBackend> ObjectBackend for Hiding<B> {
    fn put(
        &self,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        self.inner.put(ty, id, bytes)
    }

    fn get(&self, id: Hash) -> impl Future<Output = Result<Option<Stored>, StoreError>> + Send {
        self.inner.get(id)
    }

    fn has(&self, id: Hash) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.inner.has(id)
    }

    fn set_record(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> impl Future<Output = Result<SetOnce, StoreError>> + Send {
        self.inner.set_record(key, value)
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        if self.hidden.contains(key) {
            return Ok(None);
        }
        self.inner.record(key).await
    }
}

/// The line, derived up to `c`, behind a store that hides the mapping of `b`.
async fn without_b() -> (Hiding<MemObjects>, [ChangesetId; 4]) {
    let (store, ids, _) = line(MemObjects::new()).await;
    derive::<GraphRecord, _>(&store, ids[2]).await.unwrap();
    let hiding = Hiding {
        inner: store,
        hidden: BTreeSet::from([mapping_key::<GraphRecord>(ids[1])]),
    };
    (hiding, ids)
}

#[test]
fn a_mapping_missing_under_a_derivation_names_both_changesets() {
    run(async {
        // The record of `d` reads the jump target of `c`: `b`.
        let (store, [_, b, c, d]) = without_b().await;
        let error = derive::<GraphRecord, _>(&store, d).await.unwrap_err();
        assert!(
            matches!(error, DeriveError::MissingNamed { id, needed_by } if id == b && needed_by == c),
            "{error:?}"
        );
        // The message says which of the two is missing and which names it.
        assert_eq!(
            error.to_string(),
            format!(
                "the mapping of changeset {b}, which the value of changeset {c} names, is missing"
            )
        );
        assert_eq!(derived::<GraphRecord, _>(&store, d).await.unwrap(), None);
    });
}

#[test]
fn a_mapping_missing_under_a_query_names_both_changesets() {
    run(async {
        let (store, [a, b, c, _]) = without_b().await;
        let source = StoredRecords::new(&store);
        let missing = |error: &QueryError<DeriveError>| matches!(error, QueryError::Missing { id, needed_by } if *id == b && *needed_by == c);

        // From `c`, at depth 2, to depth 1: the jump to `b`.
        let error = first_parent_ancestor(source, c, 1).await.unwrap_err();
        assert!(missing(&error), "{error:?}");
        let error = is_ancestor(source, a, c).await.unwrap_err();
        assert!(missing(&error), "{error:?}");
        // A range reads the parents of `c` before it gives it.
        let mut walk = range(source, &[], &[c]).await.unwrap();
        let error = walk.next(source).await.unwrap_err();
        assert!(missing(&error), "{error:?}");
        // An argument without a record is not one that a record names.
        let error = is_ancestor(source, b, c).await.unwrap_err();
        assert!(
            matches!(error, QueryError::Unknown(id) if id == b),
            "{error:?}"
        );
    });
}

#[test]
fn parents_named_twice_are_a_damaged_changeset() {
    run(async {
        // A changeset can't be decoded with a parent twice, so the derivation never meets
        // one; given one anyway, the record says why.
        let store = MemObjects::new();
        let parent = ChangesetId::from_hash(Hash::from_bytes([1; 32]));
        let id = ChangesetId::from_hash(Hash::from_bytes([2; 32]));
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
        changeset.parents = vec![parent, parent];
        let parents = [GraphRecord(Record::ROOT), GraphRecord(Record::ROOT)];
        let error = GraphRecord::derive(&store, id, &changeset, &parents)
            .await
            .unwrap_err();
        assert!(
            matches!(error, DeriveError::Damaged { what: What::Changeset, id: at, .. } if at == id.hash()),
            "{error:?}"
        );
        assert!(error.to_string().contains(&parent.to_string()), "{error}");
    });
}
