//! The framework, on a type of derived value that needs no object: the mappings, the order
//! of derivation, and the errors, each of its own kind.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::many_single_char_names,
    reason = "the changesets of a history drawn in a comment are named by letters"
)]

use crate::common;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Waker};

use common::{Counting, History, Waiting, run};
use urd_derive::{DeriveError, Derived, What, derive, derived, mapping_key};
use urd_store::{Fault, Faulty, InjectedFault, MemObjects, ObjectBackend, StoreError};
use urd_types::Hash;
use urd_types::changeset::Changeset;
use urd_types::id::ChangesetId;
use urd_types::object::ObjectType;

thread_local! {
    /// The changesets `Depth` was derived for on this thread, in order.
    static CALLS: RefCell<Vec<ChangesetId>> = const { RefCell::new(Vec::new()) };
}

/// The calls to `Depth::derive` on this thread since the last time.
fn calls() -> Vec<ChangesetId> {
    CALLS.with(|calls| std::mem::take(&mut *calls.borrow_mut()))
}

/// The length of the longest chain of parents from a changeset: 0 for one without parents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Depth(u64);

impl Derived for Depth {
    const NAME: &'static str = "test-depth";
    const VERSION: u32 = 30;

    fn derive<B: ObjectBackend>(
        _: &B,
        id: ChangesetId,
        changeset: &Changeset,
        parents: &[Self],
    ) -> impl Future<Output = Result<Self, DeriveError>> + Send {
        CALLS.with(|calls| calls.borrow_mut().push(id));
        assert_eq!(parents.len(), changeset.parents.len());
        let depth = parents.iter().map(|parent| parent.0 + 1).max().unwrap_or(0);
        async move { Ok(Self(depth)) }
    }

    fn to_bytes(&self) -> Vec<u8> {
        self.0.to_le_bytes().to_vec()
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Some(Self(u64::from_le_bytes(bytes.try_into().ok()?)))
    }
}

/// A changeset made of nothing but its parents.
async fn commit<B: ObjectBackend>(
    history: &mut History<B>,
    parents: &[ChangesetId],
) -> ChangesetId {
    history.commit(parents, &BTreeMap::new()).await
}

#[test]
fn the_key_of_a_mapping_is_its_type_its_version_and_the_changeset() {
    let changeset = ChangesetId::from_hash(Hash::from_bytes([0xab; 32]));
    let key = mapping_key::<Depth>(changeset);
    let mut expected = b"derived/test-depth/30/".to_vec();
    expected.extend_from_slice(&[0xab; 32]);
    assert_eq!(key, expected);
}

#[test]
fn a_value_is_derived_once_then_read() {
    run(async {
        let mut history = History::new(MemObjects::new());
        let first = commit(&mut history, &[]).await;
        let second = commit(&mut history, &[first]).await;
        let store = history.store;

        assert_eq!(derived::<Depth, _>(&store, second).await.unwrap(), None);
        assert_eq!(derive::<Depth, _>(&store, second).await.unwrap(), Depth(1));
        assert_eq!(calls(), [first, second]);
        assert_eq!(
            store.record(&mapping_key::<Depth>(second)).await.unwrap(),
            Some(1_u64.to_le_bytes().to_vec())
        );
        assert_eq!(
            derived::<Depth, _>(&store, first).await.unwrap(),
            Some(Depth(0))
        );

        // Derived already: read, not derived again.
        assert_eq!(derive::<Depth, _>(&store, second).await.unwrap(), Depth(1));
        assert_eq!(calls(), []);
    });
}

#[test]
fn derived_reads_one_record_and_derives_nothing() {
    run(async {
        let mut history = History::new(Counting::new(MemObjects::new()));
        let first = commit(&mut history, &[]).await;
        let store = history.store;
        store.take();

        assert_eq!(derived::<Depth, _>(&store, first).await.unwrap(), None);
        let log = store.take();
        assert_eq!((log.records, log.gets.len(), log.puts.len()), (1, 0, 0));
        assert_eq!(log.set_records, 0);
        assert_eq!(calls(), []);
    });
}

#[test]
fn merges_and_a_diamond_are_derived_each_once_parents_first() {
    run(async {
        // a ─ b ─ d ─ f ─ g
        //  \     /     /
        //   ─ c ─     e
        let mut history = History::new(Counting::new(MemObjects::new()));
        let a = commit(&mut history, &[]).await;
        let b = commit(&mut history, &[a]).await;
        let c = commit(&mut history, &[a]).await;
        let d = commit(&mut history, &[b, c]).await;
        let e = commit(&mut history, &[]).await;
        let f = commit(&mut history, &[d, e]).await;
        let g = commit(&mut history, &[f]).await;
        let store = history.store;
        store.take();

        assert_eq!(derive::<Depth, _>(&store, g).await.unwrap(), Depth(4));
        let calls = calls();
        let parents = BTreeMap::from([
            (a, vec![]),
            (b, vec![a]),
            (c, vec![a]),
            (d, vec![b, c]),
            (e, vec![]),
            (f, vec![d, e]),
            (g, vec![f]),
        ]);
        assert_eq!(
            calls.iter().copied().collect::<BTreeSet<_>>(),
            parents.keys().copied().collect(),
            "every changeset derived"
        );
        assert_eq!(calls.len(), parents.len(), "each once");
        for (i, id) in calls.iter().enumerate() {
            for parent in &parents[id] {
                assert!(
                    calls[..i].contains(parent),
                    "a parent derived after its child"
                );
            }
        }
        for (id, depth) in [(a, 0), (b, 1), (c, 1), (d, 2), (e, 0), (f, 3), (g, 4)] {
            assert_eq!(
                derived::<Depth, _>(&store, id).await.unwrap(),
                Some(Depth(depth))
            );
        }
        // One mapping written for each.
        assert_eq!(store.take().set_records, parents.len());
    });
}

#[test]
fn derivation_stops_at_the_ancestors_derived_already() {
    run(async {
        let mut history = History::new(Counting::new(MemObjects::new()));
        let a = commit(&mut history, &[]).await;
        let b = commit(&mut history, &[a]).await;
        let c = commit(&mut history, &[b]).await;
        let d = commit(&mut history, &[c]).await;
        let store = history.store;
        derive::<Depth, _>(&store, b).await.unwrap();
        calls();
        store.take();

        assert_eq!(derive::<Depth, _>(&store, d).await.unwrap(), Depth(3));
        assert_eq!(calls(), [c, d]);
        let log = store.take();
        // `d` and `c` are read to find their parents, and kept to derive them; `a` is never
        // read.
        assert_eq!(log.gets, [d.hash(), c.hash()]);
        assert_eq!(log.set_records, 2);
    });
}

/// A line of `n` changesets from nothing, in a store that counts what it is asked.
fn line(n: usize) -> (Counting<MemObjects>, Vec<ChangesetId>) {
    run(async {
        let mut history = History::new(Counting::new(MemObjects::new()));
        let mut ids = vec![commit(&mut history, &[]).await];
        for _ in 1..n {
            let parent = *ids.last().unwrap();
            ids.push(commit(&mut history, &[parent]).await);
        }
        history.store.take();
        (history.store, ids)
    })
}

#[test]
fn a_line_derived_a_changeset_at_a_time_reads_each_changeset_and_mapping_once() {
    let (store, ids) = line(20);
    run(async {
        for (i, &id) in ids.iter().enumerate() {
            assert_eq!(derive::<Depth, _>(&store, id).await.unwrap().0, i as u64);
            let log = store.take();
            // The changeset, read to find its parents and kept to derive it.
            assert_eq!(log.gets, [id.hash()], "{i}");
            // Its own mapping, found missing, then its parent's, found and kept for its
            // value; its own written.
            let parents = usize::from(i > 0);
            assert_eq!(log.records, 1 + parents, "{i}");
            assert_eq!(log.set_records, 1, "{i}");
        }
    });
}

#[test]
fn a_line_derived_in_one_call_reads_each_changeset_and_mapping_once() {
    let (store, ids) = line(64);
    run(async {
        let head = *ids.last().unwrap();
        assert_eq!(derive::<Depth, _>(&store, head).await.unwrap(), Depth(63));
        let log = store.take();
        // Each changeset read once, from the head down; each mapping read once, found
        // missing; each value given to the child derived next, not read again.
        let read: Vec<Hash> = ids.iter().rev().map(ChangesetId::hash).collect();
        assert_eq!(log.gets, read);
        assert_eq!(log.records, 64);
        assert_eq!(log.set_records, 64);
    });
}

#[test]
fn a_walk_keeps_64_changesets_and_reads_the_others_again() {
    // Past the 64 changesets nearest the head, the walk keeps only ids: those changesets
    // are read again to be derived, and their parents' mappings, written just before, too.
    let (store, ids) = line(100);
    run(async {
        let head = *ids.last().unwrap();
        assert_eq!(derive::<Depth, _>(&store, head).await.unwrap(), Depth(99));
        let log = store.take();
        assert_eq!(log.gets.len(), 100 + 36);
        let distinct: BTreeSet<Hash> = log.gets.iter().copied().collect();
        assert_eq!(distinct.len(), 100);
        assert_eq!(log.records, 100 + 35);
        assert_eq!(log.set_records, 100);
    });
}

#[test]
fn a_chain_of_100_000_changesets_is_derived_on_a_small_stack() {
    let mut history = History::new(MemObjects::new());
    let ids = run(async {
        let mut ids = vec![commit(&mut history, &[]).await];
        for _ in 1..100_000 {
            let parent = *ids.last().unwrap();
            ids.push(commit(&mut history, &[parent]).await);
        }
        ids
    });
    let store = history.store;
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
        async move { derive::<Depth, _>(&store, last).await }
    });
    let depth = runtime.block_on(task).unwrap().unwrap();
    assert_eq!(depth, Depth(99_999));
    run(async {
        for (i, id) in ids.iter().enumerate() {
            let expected = Depth(u64::try_from(i).unwrap());
            assert_eq!(
                derived::<Depth, _>(&store, *id).await.unwrap(),
                Some(expected)
            );
        }
    });
}

/// A store that hides the records whose keys it is given: a reader sees none, a writer
/// meets them.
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
    ) -> impl Future<Output = Result<urd_store::Put, StoreError>> + Send {
        self.inner.put(ty, id, bytes)
    }

    fn get(
        &self,
        id: Hash,
    ) -> impl Future<Output = Result<Option<urd_store::Stored>, StoreError>> + Send {
        self.inner.get(id)
    }

    fn has(&self, id: Hash) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.inner.has(id)
    }

    fn set_record(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> impl Future<Output = Result<urd_store::SetOnce, StoreError>> + Send {
        self.inner.set_record(key, value)
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        if self.hidden.contains(key) {
            return Ok(None);
        }
        self.inner.record(key).await
    }
}

#[test]
fn a_mapping_that_differs_is_a_loud_error_and_stays() {
    run(async {
        let mut history = History::new(MemObjects::new());
        let first = commit(&mut history, &[]).await;
        let second = commit(&mut history, &[first]).await;
        let key = mapping_key::<Depth>(second);
        history
            .store
            .set_record(key.clone(), 7_u64.to_le_bytes().to_vec())
            .await
            .unwrap();
        let store = Hiding {
            inner: history.store.clone(),
            hidden: BTreeSet::from([key.clone()]),
        };

        let error = derive::<Depth, _>(&store, second).await.unwrap_err();
        let DeriveError::Conflict {
            name,
            version,
            changeset,
            ref stored,
            ref derived,
        } = error
        else {
            panic!("not a conflict: {error:?}");
        };
        assert_eq!((name, version, changeset), ("test-depth", 30, second));
        assert_eq!(stored, &7_u64.to_le_bytes());
        assert_eq!(derived, &1_u64.to_le_bytes());
        let message = error.to_string();
        assert!(message.contains("test-depth"), "{message}");
        assert!(message.contains(&second.to_string()), "{message}");
        assert!(message.contains("0700000000000000"), "{message}");
        assert!(message.contains("0100000000000000"), "{message}");

        // Kept, not overwritten.
        assert_eq!(
            history.store.record(&key).await.unwrap(),
            Some(7_u64.to_le_bytes().to_vec())
        );
    });
}

#[test]
fn a_missing_changeset_is_missing_with_its_id() {
    run(async {
        let mut history = History::new(MemObjects::new());
        let absent = ChangesetId::from_hash(Hash::from_bytes([3; 32]));
        let child = commit(&mut history, &[absent]).await;
        let store = history.store;

        for id in [absent, child] {
            let error = derive::<Depth, _>(&store, id).await.unwrap_err();
            assert!(
                matches!(
                    error,
                    DeriveError::Missing { what: What::Changeset, id } if id == absent.hash()
                ),
                "{error:?}"
            );
        }
        assert_eq!(derived::<Depth, _>(&store, child).await.unwrap(), None);
    });
}

#[test]
fn a_damaged_changeset_or_mapping_is_damaged_with_its_id() {
    run(async {
        let store = MemObjects::new();
        // Bytes stored as a changeset, which don't decode as one.
        let bytes = b"not a changeset".to_vec();
        let hash = ObjectType::Changeset.hash(&bytes);
        store.put(ObjectType::Changeset, hash, bytes).await.unwrap();
        let error = derive::<Depth, _>(&store, ChangesetId::from_hash(hash))
            .await
            .unwrap_err();
        assert!(
            matches!(error, DeriveError::Damaged { what: What::Changeset, id, .. } if id == hash),
            "{error:?}"
        );

        // A mapping whose value is not a value of its type.
        let mut history = History::new(store);
        let first = commit(&mut history, &[]).await;
        let store = history.store;
        store
            .set_record(mapping_key::<Depth>(first), b"short".to_vec())
            .await
            .unwrap();
        for result in [
            derived::<Depth, _>(&store, first).await.map(|_| ()),
            derive::<Depth, _>(&store, first).await.map(|_| ()),
        ] {
            let error = result.unwrap_err();
            assert!(
                matches!(
                    error,
                    DeriveError::Damaged { what: What::Mapping, id, .. } if id == first.hash()
                ),
                "{error:?}"
            );
        }
    });
}

/// A chain of three changesets, `a`, `b` and `c`, in a store that can fail.
fn chain() -> (Faulty<MemObjects>, [ChangesetId; 3]) {
    run(async {
        let mut history = History::new(Faulty::new(MemObjects::new()));
        let a = commit(&mut history, &[]).await;
        let b = commit(&mut history, &[a]).await;
        let c = commit(&mut history, &[b]).await;
        (history.store, [a, b, c])
    })
}

#[test]
fn a_failure_of_the_store_is_a_failure_of_the_store_and_a_retry_ends_the_work() {
    // Every call fails in turn, before and after it is done.
    let mut failures = 0;
    for n in 0.. {
        let mut failed = false;
        for fault in [Fault::Before, Fault::After] {
            let (store, [a, b, c]) = chain();
            store.fail_nth(n, fault);
            run(async {
                match derive::<Depth, _>(&store, c).await {
                    Ok(depth) => assert_eq!(depth, Depth(2)),
                    Err(DeriveError::Store(StoreError::Failed(cause))) => {
                        assert!(cause.downcast_ref::<InjectedFault>().is_some());
                        failed = true;
                    }
                    Err(error) => panic!("another kind of error: {error:?}"),
                }
                // Every mapping written has its parent's.
                for (id, parent) in [(b, a), (c, b)] {
                    if derived::<Depth, _>(store.inner(), id)
                        .await
                        .unwrap()
                        .is_some()
                    {
                        let found = derived::<Depth, _>(store.inner(), parent).await.unwrap();
                        assert!(found.is_some(), "a mapping without its parent's");
                    }
                }
                // Healed, the same call ends the work.
                store.heal();
                assert_eq!(derive::<Depth, _>(&store, c).await.unwrap(), Depth(2));
            });
        }
        if !failed {
            break;
        }
        failures += 1;
    }
    // Every call failed in turn: the three mappings found missing, the three changesets,
    // the three mappings written.
    assert_eq!(failures, 9);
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
fn two_derivations_of_one_changeset_at_once_both_succeed() {
    // Every head start, from none to the whole of one derivation.
    for head in 0..40 {
        let (store, d) = run(async {
            let mut history = History::new(MemObjects::new());
            let a = commit(&mut history, &[]).await;
            let b = commit(&mut history, &[a]).await;
            let c = commit(&mut history, &[]).await;
            let d = commit(&mut history, &[b, c]).await;
            (history.store, d)
        });
        let waiting = Waiting(store.clone());
        let (one, two) = interleave(
            derive::<Depth, _>(&waiting, d),
            derive::<Depth, _>(&waiting, d),
            head,
        );
        assert_eq!(one.unwrap(), Depth(2));
        assert_eq!(two.unwrap(), Depth(2));
        assert_eq!(run(derived::<Depth, _>(&store, d)).unwrap(), Some(Depth(2)));
    }
}

/// A store that shows a record for `key` to its first reader only, which the inner store
/// does not hold.
#[derive(Clone)]
struct Vanishing<B> {
    inner: B,
    key: Vec<u8>,
    shown: Arc<AtomicBool>,
}

impl<B: ObjectBackend> ObjectBackend for Vanishing<B> {
    fn put(
        &self,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<urd_store::Put, StoreError>> + Send {
        self.inner.put(ty, id, bytes)
    }

    fn get(
        &self,
        id: Hash,
    ) -> impl Future<Output = Result<Option<urd_store::Stored>, StoreError>> + Send {
        self.inner.get(id)
    }

    fn has(&self, id: Hash) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.inner.has(id)
    }

    fn set_record(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> impl Future<Output = Result<urd_store::SetOnce, StoreError>> + Send {
        self.inner.set_record(key, value)
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        if key == self.key && !self.shown.swap(true, Ordering::Relaxed) {
            return Ok(Some(0_u64.to_le_bytes().to_vec()));
        }
        self.inner.record(key).await
    }
}

#[test]
fn the_mapping_of_a_parent_read_by_the_walk_is_the_one_given() {
    run(async {
        let mut history = History::new(MemObjects::new());
        let first = commit(&mut history, &[]).await;
        let second = commit(&mut history, &[first]).await;
        // The walk to the ancestors sees a mapping for `first` once: the value it read is
        // the one `second` is derived from, not read again.
        let store = Vanishing {
            inner: history.store.clone(),
            key: mapping_key::<Depth>(first),
            shown: Arc::new(AtomicBool::new(false)),
        };
        assert_eq!(derive::<Depth, _>(&store, second).await.unwrap(), Depth(1));
        assert_eq!(calls(), [second]);
    });
}

#[test]
fn the_mapping_of_every_parent_is_read_not_assumed() {
    run(async {
        //   b
        //  / \
        // a   d
        //  \ /
        //   c
        let mut history = History::new(MemObjects::new());
        let a = commit(&mut history, &[]).await;
        let b = commit(&mut history, &[a]).await;
        let c = commit(&mut history, &[a]).await;
        let d = commit(&mut history, &[b, c]).await;
        // The walk sees a mapping for `a` once, below `b`. Below `c`, it has seen `a`
        // already, and keeps nothing of it: `c` reads the mapping of `a` to be derived, and
        // finds none.
        let store = Vanishing {
            inner: history.store.clone(),
            key: mapping_key::<Depth>(a),
            shown: Arc::new(AtomicBool::new(false)),
        };

        let error = derive::<Depth, _>(&store, d).await.unwrap_err();
        assert!(
            matches!(
                error,
                DeriveError::Missing { what: What::Mapping, id } if id == a.hash()
            ),
            "{error:?}"
        );
        assert_eq!(calls(), [b]);
        for id in [c, d] {
            assert_eq!(derived::<Depth, _>(&history.store, id).await.unwrap(), None);
        }
    });
}
