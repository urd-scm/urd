//! Many ids looked up at once: `contains_many` answers for each id what `contains` answers,
//! wherever the store keeps it (in memory, in the index of this session or of an earlier
//! one) or if it holds it nowhere.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use proptest::prelude::*;
use support::{DIR, Machine, Object};
use urd_env::sim::{DiskFaults, SimEnv};
use urd_meta::{Entry, Key, KeyRange, MemMeta, MetaBackend, MetaError, Outcome, Read, Txn};
use urd_segstore::{CONTAINS_READ, Index, Options, SegStore};
use urd_types::Hash;

/// The prefix of the index's keys.
const PREFIX: &[u8] = b"objects/";

/// Where an object is, if anywhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kept {
    /// Nowhere: never put.
    Nowhere,
    /// Put in an earlier session: in the index, which this session did not write.
    Earlier,
    /// Put in this session, before the sync.
    Synced,
    /// Put in this session, after the sync: in memory, maybe not in the index yet.
    Recent,
}

/// A metadata store in memory that counts its reads of one key and of many.
#[derive(Clone, Debug, Default)]
struct Counting {
    inner: MemMeta,
    gets: Arc<AtomicUsize>,
    many: Arc<AtomicUsize>,
}

impl Counting {
    /// Its reads of one key, and of many keys, so far.
    fn reads(&self) -> (usize, usize) {
        (
            self.gets.load(Ordering::SeqCst),
            self.many.load(Ordering::SeqCst),
        )
    }
}

impl MetaBackend for Counting {
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        self.inner.txn(txn)
    }

    fn get(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Read<Option<Entry>>, MetaError>> + Send {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(key)
    }

    fn get_many(
        &self,
        keys: Vec<Key>,
    ) -> impl Future<Output = Result<Read<Vec<Option<Entry>>>, MetaError>> + Send {
        self.many.fetch_add(1, Ordering::SeqCst);
        self.inner.get_many(keys)
    }

    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, Entry)>>, MetaError>> + Send {
        self.inner.scan(range, limit)
    }
}

/// The options of a store whose index is in `meta`, whose index lags by `lag` bytes.
fn indexed(meta: &impl MetaBackend, lag: u64) -> Options {
    Options::default()
        .with_index(Index::new(meta.clone(), PREFIX))
        .with_index_lag(lag)
}

async fn open(env: &SimEnv, options: Options) -> SegStore<SimEnv> {
    SegStore::open(env.clone(), Path::new(DIR), options)
        .await
        .unwrap()
        .0
}

/// What `contains_many` answers for `asked`, and what `contains` answers for each, in a
/// store that holds `objects` where each says, with an index that lags by `lag` bytes; and
/// the reads of the index's store `contains_many` made, of one key and of many.
fn answers(
    objects: &[(Object, Kept)],
    asked: &[Hash],
    lag: u64,
) -> (Vec<bool>, Vec<bool>, (usize, usize)) {
    let meta = Counting::default();
    let mut machine = Machine::new(5, DiskFaults::default());
    let earlier: Vec<Object> = kept(objects, Kept::Earlier);
    let index = meta.clone();
    machine.run(move |env| async move {
        let store = open(&env, indexed(&index, lag)).await;
        for object in &earlier {
            object.put(&store).await.unwrap();
        }
        store.close().await;
    });
    let (synced, recent) = (kept(objects, Kept::Synced), kept(objects, Kept::Recent));
    let asked = asked.to_vec();
    machine.run(move |env| async move {
        let store = open(&env, indexed(&meta, lag)).await;
        for object in &synced {
            object.put(&store).await.unwrap();
        }
        store.sync().await.unwrap();
        for object in &recent {
            object.put(&store).await.unwrap();
        }
        let before = meta.reads();
        let many = store.contains_many(&asked).await.unwrap();
        let after = meta.reads();
        let mut each = Vec::with_capacity(asked.len());
        for id in &asked {
            each.push(store.contains(*id).await.unwrap());
        }
        store.close().await;
        (many, each, (after.0 - before.0, after.1 - before.1))
    })
}

/// The objects of `objects` kept as `how`.
fn kept(objects: &[(Object, Kept)], how: Kept) -> Vec<Object> {
    objects
        .iter()
        .filter(|(_, kept)| *kept == how)
        .map(|(object, _)| object.clone())
        .collect()
}

fn any_kept() -> impl Strategy<Value = Kept> {
    prop_oneof![
        Just(Kept::Nowhere),
        Just(Kept::Earlier),
        Just(Kept::Synced),
        Just(Kept::Recent),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn many_ids_are_answered_as_each_would_be(
        kept in proptest::collection::vec(any_kept(), 1..40),
        picks in proptest::collection::vec(any::<prop::sample::Index>(), 0..60),
        small_lag in any::<bool>(),
    ) {
        let objects: Vec<(Object, Kept)> = kept
            .iter()
            .enumerate()
            .map(|(n, kept)| (Object::numbered(n as u64, 40 + n), *kept))
            .collect();
        // Any of them, in any order, some twice.
        let asked: Vec<Hash> = picks.iter().map(|pick| pick.get(&objects).0.id).collect();
        let lag = if small_lag { 64 } else { 64 << 20 };
        let (many, each, (gets, reads)) = answers(&objects, &asked, lag);
        let truth: Vec<bool> = picks
            .iter()
            .map(|pick| pick.get(&objects).1 != Kept::Nowhere)
            .collect();
        prop_assert_eq!(&many, &each);
        prop_assert_eq!(&many, &truth);
        // One read of the index at most, never one per id.
        prop_assert_eq!(gets, 0);
        prop_assert!(reads <= 1, "{} reads", reads);
    }
}

#[test]
fn ids_the_session_never_wrote_are_answered_without_a_read_when_it_wrote_all_the_index_holds() {
    // A store of this session alone, synced: its index holds what it wrote, so ids it never
    // wrote are not looked for there.
    let objects: Vec<(Object, Kept)> = (0..12)
        .map(|n| {
            let kept = if n % 2 == 0 {
                Kept::Synced
            } else {
                Kept::Nowhere
            };
            (Object::numbered(n, 40), kept)
        })
        .collect();
    let never: Vec<Hash> = kept(&objects, Kept::Nowhere)
        .iter()
        .map(|object| object.id)
        .collect();
    for lag in [64, 64 << 20] {
        let (many, each, reads) = answers(&objects, &never, lag);
        assert_eq!(many, vec![false; never.len()]);
        assert_eq!(many, each);
        assert_eq!(reads, (0, 0), "lag {lag}");
    }
}

#[test]
fn more_ids_than_one_read_takes_are_all_answered() {
    let count = CONTAINS_READ + CONTAINS_READ / 2;
    let objects: Vec<(Object, Kept)> = (0..count)
        .map(|n| {
            let kept = if n % 3 == 0 {
                Kept::Nowhere
            } else {
                Kept::Earlier
            };
            (Object::numbered(n as u64, 16), kept)
        })
        .collect();
    let asked: Vec<Hash> = objects.iter().map(|(object, _)| object.id).collect();
    let (many, each, reads) = answers(&objects, &asked, 64 << 20);
    let truth: Vec<bool> = objects
        .iter()
        .map(|(_, kept)| *kept != Kept::Nowhere)
        .collect();
    assert_eq!(many, each);
    assert_eq!(many, truth);
    // Every id goes to the index, an earlier session's: in two reads.
    assert_eq!(reads, (0, 2));
}
