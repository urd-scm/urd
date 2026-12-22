//! `Faulty`: chosen calls fail before or after they reach the store below, the others go
//! through untouched, and doing a failed call again succeeds.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::error::Error;

use urd_store::contract;
use urd_store::{
    Call, Counts, Fault, Faulty, InjectedFault, MemObjects, ObjectBackend, Put, SetOnce, StoreError,
};
use urd_types::object::ObjectType;

fn content(bytes: &[u8]) -> (ObjectType, urd_types::Hash, Vec<u8>) {
    (
        ObjectType::Content,
        ObjectType::Content.hash(bytes),
        bytes.to_vec(),
    )
}

/// The fault behind an error, if a `Faulty` made it.
fn injected(error: &StoreError) -> Option<InjectedFault> {
    let StoreError::Failed(cause) = error else {
        return None;
    };
    cause.downcast_ref::<InjectedFault>().copied()
}

#[tokio::test]
async fn a_put_that_fails_before_leaves_the_store_as_it_was() {
    let store = Faulty::new(MemObjects::new());
    let (ty, id, bytes) = content(b"object");
    store.fail_nth(0, Fault::Before);

    let error = store.put(ty, id, bytes.clone()).await.unwrap_err();
    assert_eq!(
        injected(&error),
        Some(InjectedFault {
            call: 0,
            fault: Fault::Before
        })
    );
    assert!(!error.is_refusal());
    assert_eq!(store.inner().counts(), Counts::default());
    assert!(!store.inner().has(id).await.unwrap());

    // Doing it again succeeds.
    assert_eq!(store.put(ty, id, bytes).await.unwrap(), Put::Stored);
    assert!(store.inner().has(id).await.unwrap());
}

#[tokio::test]
async fn a_put_that_fails_after_leaves_the_object_in_place() {
    let store = Faulty::new(MemObjects::new());
    let (ty, id, bytes) = content(b"object");
    store.fail_nth(0, Fault::After);

    let error = store.put(ty, id, bytes.clone()).await.unwrap_err();
    assert_eq!(
        injected(&error),
        Some(InjectedFault {
            call: 0,
            fault: Fault::After
        })
    );
    assert_eq!(store.inner().get(id).await.unwrap().unwrap().bytes, bytes);

    // Doing it again succeeds: the object is there already.
    assert_eq!(store.put(ty, id, bytes).await.unwrap(), Put::AlreadyThere);
}

#[tokio::test]
async fn a_record_that_fails_before_is_not_set() {
    let store = Faulty::new(MemObjects::new());
    store.fail_nth(0, Fault::Before);
    let answer = store.set_record(b"k".to_vec(), b"v".to_vec()).await;
    assert!(injected(&answer.unwrap_err()).is_some());
    assert_eq!(store.inner().record(b"k").await.unwrap(), None);

    let answer = store.set_record(b"k".to_vec(), b"v".to_vec()).await;
    assert_eq!(answer.unwrap(), SetOnce::Stored);
}

#[tokio::test]
async fn a_record_that_fails_after_is_set() {
    let store = Faulty::new(MemObjects::new());
    store.fail_nth(0, Fault::After);
    let answer = store.set_record(b"k".to_vec(), b"v".to_vec()).await;
    assert!(injected(&answer.unwrap_err()).is_some());
    assert_eq!(
        store.inner().record(b"k").await.unwrap(),
        Some(b"v".to_vec())
    );

    let answer = store.set_record(b"k".to_vec(), b"v".to_vec()).await;
    assert_eq!(answer.unwrap(), SetOnce::Same);
}

#[tokio::test]
async fn reads_fail_too() {
    let store = Faulty::new(MemObjects::new());
    let (ty, id, bytes) = content(b"object");
    store.put(ty, id, bytes).await.unwrap();
    store
        .set_record(b"k".to_vec(), b"v".to_vec())
        .await
        .unwrap();

    for fault in [Fault::Before, Fault::After] {
        store.fail_when(fault, u64::MAX, |_| true);
        assert!(injected(&store.get(id).await.unwrap_err()).is_some());
        assert!(injected(&store.has(id).await.unwrap_err()).is_some());
        assert!(injected(&store.record(b"k").await.unwrap_err()).is_some());
        store.heal();
    }
    assert!(store.get(id).await.unwrap().is_some());
    assert!(store.has(id).await.unwrap());
    assert_eq!(store.record(b"k").await.unwrap(), Some(b"v".to_vec()));
}

/// A read of many records is a read of each, one after the other: a fault chosen for any
/// of them fails the whole read, and the reads after it are not made.
#[tokio::test]
async fn a_fault_on_one_record_fails_a_read_of_many() {
    let store = Faulty::new(MemObjects::new());
    for key in [b"a", b"b", b"c"] {
        store.set_record(key.to_vec(), key.to_vec()).await.unwrap();
    }
    let keys = vec![b"a".to_vec(), b"x".to_vec(), b"b".to_vec(), b"c".to_vec()];
    for fault in [Fault::Before, Fault::After] {
        let before = store.calls();
        store.fail_when(
            fault,
            1,
            |call| matches!(call, Call::Record { key } if *key == b"b"),
        );
        let error = store.records(&keys).await.unwrap_err();
        assert!(injected(&error).is_some(), "{error}");
        assert_eq!(store.calls() - before, 3, "the read stops at the fault");
    }
    let found = store.records(&keys).await.unwrap();
    let expected = [
        Some(b"a".to_vec()),
        None,
        Some(b"b".to_vec()),
        Some(b"c".to_vec()),
    ];
    assert_eq!(found, expected);
}

#[tokio::test]
async fn calls_are_counted_from_now() {
    let store = Faulty::new(MemObjects::new());
    store.has(ObjectType::Content.hash(b"a")).await.unwrap();
    assert_eq!(store.calls(), 1);

    // The third call from now: calls 1 and 2 go through, call 3 fails, call 4 goes through.
    store.fail_nth(2, Fault::Before);
    let id = ObjectType::Content.hash(b"a");
    assert!(store.has(id).await.is_ok());
    assert!(store.get(id).await.is_ok());
    let error = store.record(b"k").await.unwrap_err();
    assert_eq!(injected(&error).unwrap().call, 3);
    assert!(store.record(b"k").await.is_ok());
    assert_eq!(store.calls(), 5);
    assert_eq!(store.faults(), 1);
}

#[tokio::test]
async fn a_predicate_chooses_calls_and_others_go_through() {
    let store = Faulty::new(MemObjects::new());
    let (ty, id, bytes) = content(b"chosen");
    let (other_ty, other_id, other_bytes) = content(b"other");
    store.fail_when(
        Fault::After,
        2,
        move |call| matches!(call, Call::Put { id: called, .. } if *called == id),
    );

    // Calls the predicate doesn't choose go through, and don't use up the fault.
    let answer = store.put(other_ty, other_id, other_bytes).await;
    assert_eq!(answer.unwrap(), Put::Stored);
    assert!(store.has(id).await.is_ok());
    store
        .set_record(b"k".to_vec(), b"v".to_vec())
        .await
        .unwrap();

    // The first two puts of the chosen object fail, after it is stored; the third succeeds.
    assert!(store.put(ty, id, bytes.clone()).await.is_err());
    assert!(store.put(ty, id, bytes.clone()).await.is_err());
    assert_eq!(store.put(ty, id, bytes).await.unwrap(), Put::AlreadyThere);
    assert_eq!(store.faults(), 2);
}

#[tokio::test]
async fn of_two_faults_that_apply_to_a_call_the_first_chosen_wins() {
    let store = Faulty::new(MemObjects::new());
    let puts = |call: &Call<'_>| matches!(call, Call::Put { .. });
    store.fail_when(Fault::Before, 1, puts);
    store.fail_when(Fault::After, 1, puts);
    let (ty, id, bytes) = content(b"chosen twice");

    // Both apply to the first put: the one chosen first fails it, before.
    let error = store.put(ty, id, bytes.clone()).await.unwrap_err();
    assert_eq!(injected(&error).unwrap().fault, Fault::Before);
    assert!(!store.inner().has(id).await.unwrap());

    // That one is used up, so the other fails the next put, after.
    let error = store.put(ty, id, bytes.clone()).await.unwrap_err();
    assert_eq!(injected(&error).unwrap().fault, Fault::After);
    assert!(store.inner().has(id).await.unwrap());

    // Both are used up.
    assert_eq!(store.put(ty, id, bytes).await.unwrap(), Put::AlreadyThere);
    assert_eq!(store.faults(), 2);
}

#[tokio::test]
async fn the_predicate_sees_the_call() {
    let store = Faulty::new(MemObjects::new());
    store.fail_when(Fault::Before, u64::MAX, |call| match call {
        Call::Put { ty, bytes, .. } => *ty == ObjectType::Chunk && bytes.len() > 3,
        Call::SetRecord { key, value } => key.starts_with(b"tree/") && value.is_empty(),
        Call::Record { key } => *key == b"x",
        Call::Get { .. } | Call::Has { .. } => false,
    });
    let long = b"long".to_vec();
    let answer = store
        .put(ObjectType::Chunk, ObjectType::Chunk.hash(&long), long)
        .await;
    assert!(answer.is_err());
    let short = b"abc".to_vec();
    let answer = store
        .put(ObjectType::Chunk, ObjectType::Chunk.hash(&short), short)
        .await;
    assert!(answer.is_ok());
    assert!(
        store
            .set_record(b"tree/1".to_vec(), Vec::new())
            .await
            .is_err()
    );
    assert!(
        store
            .set_record(b"tree/1".to_vec(), b"v".to_vec())
            .await
            .is_ok()
    );
    assert!(store.record(b"x").await.is_err());
    assert!(store.record(b"y").await.is_ok());
}

#[tokio::test]
async fn healing_forgets_the_faults_to_come() {
    let store = Faulty::new(MemObjects::new());
    store.fail_nth(0, Fault::Before);
    store.fail_when(Fault::Before, u64::MAX, |_| true);
    store.heal();
    let (ty, id, bytes) = content(b"healed");
    assert_eq!(store.put(ty, id, bytes).await.unwrap(), Put::Stored);
    assert_eq!(store.faults(), 0);
}

#[tokio::test]
async fn clones_share_the_faults() {
    let store = Faulty::new(MemObjects::new());
    let clone = store.clone();
    store.fail_nth(1, Fault::Before);
    let id = ObjectType::Content.hash(b"a");
    assert!(clone.has(id).await.is_ok());
    assert!(store.has(id).await.is_err());
    assert_eq!(clone.calls(), 2);
}

#[tokio::test]
async fn a_refusal_below_an_after_fault_is_still_an_injected_failure() {
    // The call reached the store below, which refused it; the caller gets the failure it
    // was told to get, and can't tell.
    let store = Faulty::new(MemObjects::new());
    store.fail_nth(0, Fault::After);
    let id = ObjectType::Content.hash(b"other");
    let error = store
        .put(ObjectType::Content, id, b"bytes".to_vec())
        .await
        .unwrap_err();
    assert!(injected(&error).is_some());
    assert_eq!(store.inner().counts(), Counts::default());
}

#[test]
fn an_injected_fault_says_which_call_and_how() {
    let fault = InjectedFault {
        call: 7,
        fault: Fault::After,
    };
    let text = fault.to_string();
    assert!(text.contains('7'), "{text}");
    assert!(text.contains("after"), "{text}");
    let error = StoreError::failed(fault);
    assert_eq!(error.source().unwrap().to_string(), text);
}

#[tokio::test]
async fn with_no_fault_the_store_keeps_every_promise() {
    contract::check(async || Faulty::new(MemObjects::new()))
        .await
        .unwrap();
    for seed in 0..20 {
        let store = Faulty::new(MemObjects::new());
        contract::agrees_with_model(store, seed, 300).await.unwrap();
    }
}

#[tokio::test]
async fn the_contract_notices_a_store_that_fails() {
    for fault in [Fault::Before, Fault::After] {
        let violation = contract::check(async || {
            let store = Faulty::new(MemObjects::new());
            store.fail_nth(10, fault);
            store
        })
        .await;
        assert!(violation.is_err(), "{fault:?}");

        let store = Faulty::new(MemObjects::new());
        store.fail_nth(10, fault);
        assert!(contract::agrees_with_model(store, 0, 300).await.is_err());
    }
}

#[tokio::test]
async fn a_put_with_a_frame_is_a_put_to_the_faults() {
    let store = Faulty::new(MemObjects::new());
    let (ty, id, bytes) = content(b"framed");
    store.fail_when(
        Fault::Before,
        1,
        move |call| matches!(call, Call::Put { id: called, .. } if *called == id),
    );
    let error = store
        .put_frame(ty, id, bytes.clone(), Vec::new())
        .await
        .unwrap_err();
    assert!(injected(&error).is_some(), "{error}");
    assert!(!store.has(id).await.unwrap());
    assert_eq!(
        store.put_frame(ty, id, bytes, Vec::new()).await.unwrap(),
        Put::Stored
    );
}
