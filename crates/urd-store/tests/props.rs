//! Laws of the store in memory, on generated objects and records.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::collections::BTreeMap;

use proptest::collection::vec;
use proptest::prelude::*;
use urd_store::contract;
use urd_store::{MemObjects, ObjectBackend, ObjectBackendExt, Put, SetOnce, StoreError};
use urd_types::id::ContentId;
use urd_types::object::ObjectType;

/// Every type of object this version of Urd knows.
fn object_types() -> Vec<ObjectType> {
    (0..=u8::MAX).filter_map(ObjectType::from_tag).collect()
}

fn object_type() -> impl Strategy<Value = ObjectType> {
    proptest::sample::select(object_types())
}

/// Runs `future` to its end on a runtime of its own.
fn run<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(future)
}

/// A key or a value from a small set, so that sequences hit the same keys and the same
/// values often.
fn small(bytes: impl Strategy<Value = u8>) -> impl Strategy<Value = Vec<u8>> {
    vec(bytes, 0..3)
}

proptest! {
    #[test]
    fn any_object_round_trips(ty in object_type(), bytes in vec(any::<u8>(), 0..2048)) {
        run(async {
            let store = MemObjects::new();
            let id = ty.hash(&bytes);
            prop_assert_eq!(store.put(ty, id, bytes.clone()).await.unwrap(), Put::Stored);
            let stored = store.get(id).await.unwrap().unwrap();
            prop_assert_eq!(stored.ty, ty);
            prop_assert_eq!(&stored.bytes, &bytes);
            prop_assert!(store.has(id).await.unwrap());
            prop_assert_eq!(store.put(ty, id, bytes).await.unwrap(), Put::AlreadyThere);
            prop_assert_eq!(store.counts().objects, 1);
            Ok(())
        })?;
    }

    #[test]
    fn any_content_round_trips(bytes in vec(any::<u8>(), 0..2048)) {
        run(async {
            let store = MemObjects::new();
            let id = store.put_content(bytes.clone()).await.unwrap();
            prop_assert_eq!(id, ContentId::of(&bytes));
            prop_assert_eq!(store.get_content(id).await.unwrap(), Some(bytes));
            Ok(())
        })?;
    }

    #[test]
    fn a_wrong_id_is_always_refused(
        ty in object_type(),
        other_ty in object_type(),
        bytes in vec(any::<u8>(), 0..64),
        other in vec(any::<u8>(), 0..64),
    ) {
        let given = other_ty.hash(&other);
        prop_assume!(given != ty.hash(&bytes));
        run(async {
            let store = MemObjects::new();
            let answer = store.put(ty, given, bytes.clone()).await;
            let refused = matches!(answer, Err(StoreError::WrongId { given: g, actual, .. })
                if g == given && actual == ty.hash(&bytes));
            prop_assert!(refused, "{:?}", answer);
            prop_assert!(!store.has(given).await.unwrap());
            prop_assert!(!store.has(ty.hash(&bytes)).await.unwrap());
            Ok(())
        })?;
    }

    #[test]
    fn any_sequence_of_sets_leaves_each_key_with_its_first_value(
        sets in vec((small(0..3_u8).prop_map(|mut key| { key.push(b'k'); key }),
                     small(0..2_u8)), 0..40),
    ) {
        run(async {
            let store = MemObjects::new();
            let mut first: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
            for (key, value) in sets {
                let answer = store.set_record(key.clone(), value.clone()).await;
                match first.get(&key) {
                    None => {
                        prop_assert_eq!(answer.unwrap(), SetOnce::Stored);
                        first.insert(key, value);
                    }
                    Some(kept) if *kept == value => {
                        prop_assert_eq!(answer.unwrap(), SetOnce::Same);
                    }
                    Some(kept) => {
                        let conflict = matches!(&answer,
                            Err(StoreError::RecordConflict { key: k, existing })
                                if *k == key && existing == kept);
                        prop_assert!(conflict, "{:?}", answer);
                    }
                }
            }
            for (key, value) in &first {
                let found = store.record(key).await.unwrap();
                prop_assert_eq!(found.as_ref(), Some(value));
            }
            prop_assert_eq!(store.counts().records, first.len());
            Ok(())
        })?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn the_store_in_memory_agrees_with_the_model_on_any_seed(seed in any::<u64>()) {
        let coverage = run(contract::agrees_with_model(MemObjects::new(), seed, 200));
        prop_assert!(coverage.is_ok(), "{:?}", coverage);
    }
}
