//! The ids a store holds, by ranges: `ids` lists every object the store holds in a range,
//! wherever it keeps it (the index of an earlier session, the index of this one, memory past
//! the mark), each once and in order, page after page; and never an entry the index holds at
//! or past its mark, which nothing trusts.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::collections::BTreeSet;
use std::ops::Bound;
use std::path::Path;

use proptest::prelude::*;
use urd_env::sim::{DiskFaults, SimEnv};
use urd_meta::{MemMeta, MetaBackend, Txn, Write};
use urd_segstore::{Index, Listed, Options, SegStore};
use urd_types::Hash;

use crate::support::{DIR, Machine, Object};

/// The prefix of the index's keys.
const PREFIX: &[u8] = b"objects/";

fn options(meta: &MemMeta, lag: u64) -> Options {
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

/// Every id `store` lists between `start` and `end`, `page` at a time, with the pages seen.
async fn walk(
    store: &SegStore<SimEnv>,
    start: Bound<Hash>,
    end: Bound<Hash>,
    page: usize,
) -> (Vec<Hash>, usize) {
    let (mut all, mut pages, mut from) = (Vec::new(), 0, start);
    loop {
        let Listed { ids, next } = store.ids(from, end, page).await.unwrap();
        pages += 1;
        assert!(ids.len() <= page, "{} ids in a page of {page}", ids.len());
        all.extend(ids);
        match next {
            Some(next) => from = Bound::Excluded(next),
            None => return (all, pages),
        }
        assert!(pages < 10_000, "the listing does not end");
    }
}

/// The ids a store lists, whole and by ranges, when `earlier` were put in an earlier
/// session, `synced` in this one before a flush of the index, and `recent` after it.
fn listed(
    earlier: Vec<Object>,
    synced: Vec<Object>,
    recent: Vec<Object>,
    page: usize,
    lag: u64,
    split: Hash,
) -> (Vec<Hash>, Vec<Hash>, Vec<Hash>) {
    let meta = MemMeta::default();
    let mut machine = Machine::new(3, DiskFaults::default());
    let index = meta.clone();
    machine.run(move |env| async move {
        let store = open(&env, options(&index, lag)).await;
        for object in &earlier {
            object.put(&store).await.unwrap();
        }
        store.close().await;
    });
    machine.run(move |env| async move {
        let store = open(&env, options(&meta, lag)).await;
        for object in &synced {
            object.put(&store).await.unwrap();
        }
        store.sync().await.unwrap();
        for object in &recent {
            object.put(&store).await.unwrap();
        }
        let (all, _) = walk(&store, Bound::Unbounded, Bound::Unbounded, page).await;
        let (low, _) = walk(&store, Bound::Unbounded, Bound::Excluded(split), page).await;
        let (high, _) = walk(&store, Bound::Included(split), Bound::Unbounded, page).await;
        store.close().await;
        (all, low, high)
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn every_object_is_listed_once_in_order_wherever_it_is_kept(
        kinds in proptest::collection::vec(0u8..4, 0..80),
        page in 1usize..20,
        small_lag in any::<bool>(),
        split in any::<[u8; 32]>(),
    ) {
        let (mut earlier, mut synced, mut recent) = (Vec::new(), Vec::new(), Vec::new());
        let mut held = BTreeSet::new();
        for (n, kind) in kinds.iter().enumerate() {
            let object = Object::numbered(n as u64, 30 + n);
            match kind {
                0 => {}
                1 => earlier.push(object.clone()),
                2 => synced.push(object.clone()),
                _ => {
                    // Some twice: in an earlier session and again now.
                    earlier.push(object.clone());
                    recent.push(object.clone());
                }
            }
            if *kind != 0 {
                held.insert(object.id);
            }
        }
        let lag = if small_lag { 64 } else { 64 << 20 };
        let split = Hash::from_bytes(split);
        let (all, low, high) = listed(earlier, synced, recent, page, lag, split);
        let expected: Vec<Hash> = held.iter().copied().collect();
        prop_assert_eq!(&all, &expected);
        let below: Vec<Hash> = held.iter().copied().filter(|id| *id < split).collect();
        let above: Vec<Hash> = held.iter().copied().filter(|id| *id >= split).collect();
        prop_assert_eq!(low, below);
        prop_assert_eq!(high, above);
    }
}

#[test]
fn an_entry_at_or_past_the_mark_is_not_listed() {
    // An entry an earlier session's transaction left past the mark, without its state:
    // nothing trusts it, and the listing leaves it out.
    let meta = MemMeta::default();
    let mut machine = Machine::new(4, DiskFaults::default());
    let objects: Vec<Object> = (0..5).map(|n| Object::numbered(n, 100)).collect();
    let stray = Object::numbered(99, 100).id;
    let (index, kept) = (meta.clone(), objects.clone());
    machine.run(move |env| async move {
        let store = open(&env, options(&index, 64 << 20)).await;
        for object in &kept {
            object.put(&store).await.unwrap();
        }
        store.close().await;
        // Far past the last segment: segment 1,000, at its start.
        let mut value = vec![0];
        value.extend_from_slice(&1000u64.to_le_bytes());
        value.extend_from_slice(&16u64.to_le_bytes());
        value.extend_from_slice(&100u64.to_le_bytes());
        let key = [PREFIX, b"o", stray.as_bytes()].concat();
        index
            .txn(Txn::new(Vec::new(), vec![Write::Put(key, value)]))
            .await
            .unwrap();
    });
    let listed = machine.run(move |env| async move {
        let store = open(&env, options(&meta, 64 << 20)).await;
        let (all, _) = walk(&store, Bound::Unbounded, Bound::Unbounded, 2).await;
        store.close().await;
        all
    });
    let mut expected: Vec<Hash> = objects.iter().map(|o| o.id).collect();
    expected.sort_unstable();
    assert_eq!(listed, expected);
}
