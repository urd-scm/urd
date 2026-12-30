//! `MemObjects` on plain cases: what each call answers, what the store holds after it, and
//! many tasks on several threads at once. The contract (`tests/it/contract.rs`) covers every
//! promise; these tests pin what the contract can't see, such as what the store holds.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::error::Error;

use urd_store::{
    Counts, MAX_KEY_LEN, MAX_RECORDS_READ, MAX_VALUE_LEN, MemObjects, ObjectBackend, Put, SetOnce,
    StoreError, check_key, check_keys, check_object, check_record,
};
use urd_types::Hash;
use urd_types::frame::MAX_PAYLOAD_LEN;
use urd_types::object::ObjectType;

fn max_object_len() -> usize {
    usize::try_from(MAX_PAYLOAD_LEN).unwrap()
}

#[tokio::test]
async fn an_object_is_found_after_it_is_put() {
    let store = MemObjects::new();
    let id = ObjectType::Content.hash(b"hello");
    assert!(!store.has(id).await.unwrap());
    assert_eq!(store.get(id).await.unwrap(), None);

    let answer = store.put(ObjectType::Content, id, b"hello".to_vec()).await;
    assert_eq!(answer.unwrap(), Put::Stored);

    let stored = store.get(id).await.unwrap().unwrap();
    assert_eq!(stored.ty, ObjectType::Content);
    assert_eq!(stored.bytes, b"hello");
    assert!(store.has(id).await.unwrap());
    assert_eq!(
        store.counts(),
        Counts {
            objects: 1,
            object_bytes: 5,
            records: 0,
            record_bytes: 0,
        }
    );
}

#[tokio::test]
async fn a_second_put_stores_nothing() {
    let store = MemObjects::new();
    let id = ObjectType::Chunk.hash(b"abc");
    store
        .put(ObjectType::Chunk, id, b"abc".to_vec())
        .await
        .unwrap();
    let before = store.counts();
    let answer = store.put(ObjectType::Chunk, id, b"abc".to_vec()).await;
    assert_eq!(answer.unwrap(), Put::AlreadyThere);
    assert_eq!(store.counts(), before);
}

#[tokio::test]
async fn the_same_bytes_under_two_types_are_two_objects() {
    let store = MemObjects::new();
    let content = ObjectType::Content.hash(b"x");
    let chunk = ObjectType::Chunk.hash(b"x");
    assert_ne!(content, chunk);
    store
        .put(ObjectType::Content, content, b"x".to_vec())
        .await
        .unwrap();
    let answer = store.put(ObjectType::Chunk, chunk, b"x".to_vec()).await;
    assert_eq!(answer.unwrap(), Put::Stored);
    assert_eq!(store.counts().objects, 2);
    let stored = store.get(chunk).await.unwrap().unwrap();
    assert_eq!(stored.ty, ObjectType::Chunk);
}

#[tokio::test]
async fn a_wrong_id_is_refused_and_stores_nothing() {
    let store = MemObjects::new();
    let given = ObjectType::Content.hash(b"other");
    let error = store
        .put(ObjectType::Content, given, b"bytes".to_vec())
        .await
        .unwrap_err();
    let StoreError::WrongId {
        ty,
        given: said,
        actual,
    } = error
    else {
        panic!("expected a wrong id, got {error:?}");
    };
    assert_eq!(ty, ObjectType::Content);
    assert_eq!(said, given);
    assert_eq!(actual, ObjectType::Content.hash(b"bytes"));
    assert!(error.is_refusal());
    assert_eq!(store.counts(), Counts::default());
}

#[tokio::test]
async fn the_right_bytes_under_the_wrong_type_are_refused() {
    let store = MemObjects::new();
    let content = ObjectType::Content.hash(b"x");
    let error = store
        .put(ObjectType::Chunk, content, b"x".to_vec())
        .await
        .unwrap_err();
    assert!(
        matches!(error, StoreError::WrongId { ty: ObjectType::Chunk, given, actual }
            if given == content && actual == ObjectType::Chunk.hash(b"x")),
        "{error:?}"
    );
    assert_eq!(store.counts(), Counts::default());
}

#[tokio::test]
async fn a_refused_put_leaves_the_object_already_there() {
    let store = MemObjects::new();
    let id = ObjectType::Content.hash(b"kept");
    store
        .put(ObjectType::Content, id, b"kept".to_vec())
        .await
        .unwrap();
    let error = store
        .put(ObjectType::Content, id, b"other".to_vec())
        .await
        .unwrap_err();
    assert!(matches!(error, StoreError::WrongId { .. }), "{error:?}");
    assert_eq!(store.get(id).await.unwrap().unwrap().bytes, b"kept");
}

#[tokio::test]
async fn the_largest_object_is_stored_and_a_longer_one_refused() {
    let store = MemObjects::new();
    let largest = vec![7; max_object_len()];
    let id = ObjectType::Chunk.hash(&largest);
    let answer = store.put(ObjectType::Chunk, id, largest).await;
    assert_eq!(answer.unwrap(), Put::Stored);

    let longer = vec![7; max_object_len() + 1];
    let id = ObjectType::Chunk.hash(&longer);
    let error = store.put(ObjectType::Chunk, id, longer).await.unwrap_err();
    assert!(
        matches!(error, StoreError::ObjectTooLong { ty: ObjectType::Chunk, id: said, len }
            if said == id && len == max_object_len() + 1),
        "{error:?}"
    );
    assert!(error.is_refusal());
    assert!(!store.has(id).await.unwrap());
    assert_eq!(store.counts().objects, 1);
}

#[tokio::test]
async fn a_record_is_set_once() {
    let store = MemObjects::new();
    assert_eq!(store.record(b"k").await.unwrap(), None);
    let answer = store.set_record(b"k".to_vec(), b"v".to_vec()).await;
    assert_eq!(answer.unwrap(), SetOnce::Stored);
    assert_eq!(store.record(b"k").await.unwrap(), Some(b"v".to_vec()));
    assert_eq!(
        store.counts(),
        Counts {
            objects: 0,
            object_bytes: 0,
            records: 1,
            record_bytes: 2,
        }
    );

    let answer = store.set_record(b"k".to_vec(), b"v".to_vec()).await;
    assert_eq!(answer.unwrap(), SetOnce::Same);

    let error = store
        .set_record(b"k".to_vec(), b"w".to_vec())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, StoreError::RecordConflict { key, existing }
            if key == b"k" && existing == b"v"),
        "{error:?}"
    );
    assert!(error.is_refusal());
    assert_eq!(store.record(b"k").await.unwrap(), Some(b"v".to_vec()));
    assert_eq!(store.counts().record_bytes, 2);
}

#[tokio::test]
async fn an_empty_value_is_a_value() {
    let store = MemObjects::new();
    store.set_record(b"k".to_vec(), Vec::new()).await.unwrap();
    assert_eq!(store.record(b"k").await.unwrap(), Some(Vec::new()));
    let error = store
        .set_record(b"k".to_vec(), b"x".to_vec())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, StoreError::RecordConflict { existing, .. } if existing.is_empty()),
        "{error:?}"
    );
}

#[tokio::test]
async fn keys_and_values_outside_the_limits_are_refused() {
    let store = MemObjects::new();
    for key in [Vec::new(), vec![b'k'; MAX_KEY_LEN + 1]] {
        let len = key.len();
        let error = store.set_record(key.clone(), b"v".to_vec()).await;
        assert!(
            matches!(error, Err(StoreError::InvalidKey { len: said }) if said == len),
            "{error:?}"
        );
        let error = store.record(&key).await;
        assert!(
            matches!(error, Err(StoreError::InvalidKey { len: said }) if said == len),
            "{error:?}"
        );
    }
    let error = store
        .set_record(b"k".to_vec(), vec![0; MAX_VALUE_LEN + 1])
        .await
        .unwrap_err();
    assert!(
        matches!(&error, StoreError::ValueTooLong { key, len }
            if key == b"k" && *len == MAX_VALUE_LEN + 1),
        "{error:?}"
    );
    assert!(error.is_refusal());
    assert_eq!(store.counts(), Counts::default());

    // The limits themselves are allowed.
    let longest = vec![b'k'; MAX_KEY_LEN];
    let answer = store.set_record(longest.clone(), vec![1; MAX_VALUE_LEN]);
    assert_eq!(answer.await.unwrap(), SetOnce::Stored);
    let answer = store.set_record(vec![0], Vec::new()).await;
    assert_eq!(answer.unwrap(), SetOnce::Stored);
    assert_eq!(store.counts().records, 2);
}

#[tokio::test]
async fn objects_and_records_live_apart() {
    let store = MemObjects::new();
    let id = ObjectType::Content.hash(b"o");
    store
        .set_record(id.as_bytes().to_vec(), b"v".to_vec())
        .await
        .unwrap();
    assert!(!store.has(id).await.unwrap());
    store
        .put(ObjectType::Content, id, b"o".to_vec())
        .await
        .unwrap();
    let other = ObjectType::Content.hash(b"p");
    store
        .put(ObjectType::Content, other, b"p".to_vec())
        .await
        .unwrap();
    assert_eq!(store.record(other.as_bytes()).await.unwrap(), None);
}

#[tokio::test]
async fn clones_share_one_store() {
    let first = MemObjects::new();
    let second = first.clone();
    let id = ObjectType::Content.hash(b"shared");
    first
        .put(ObjectType::Content, id, b"shared".to_vec())
        .await
        .unwrap();
    second
        .set_record(b"k".to_vec(), b"v".to_vec())
        .await
        .unwrap();
    assert!(second.has(id).await.unwrap());
    assert_eq!(first.record(b"k").await.unwrap(), Some(b"v".to_vec()));
    assert_eq!(first.counts(), second.counts());
    // A new store shares nothing.
    assert_eq!(MemObjects::new().counts(), Counts::default());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn of_many_threads_setting_one_key_exactly_one_wins() {
    for round in 0..20_u8 {
        let store = MemObjects::new();
        let key = vec![round];
        let tasks: Vec<_> = (0..16_u8)
            .map(|i| {
                let store = store.clone();
                let key = key.clone();
                tokio::spawn(async move { (i, store.set_record(key, vec![i]).await) })
            })
            .collect();
        let mut winners = Vec::new();
        let mut losers = Vec::new();
        for task in tasks {
            match task.await.unwrap() {
                (i, Ok(SetOnce::Stored)) => winners.push(i),
                (_, Err(StoreError::RecordConflict { existing, .. })) => losers.push(existing),
                (_, other) => panic!("unexpected answer {other:?}"),
            }
        }
        assert_eq!(winners.len(), 1, "{winners:?}");
        assert_eq!(losers.len(), 15);
        assert!(losers.iter().all(|existing| *existing == vec![winners[0]]));
        assert_eq!(store.record(&key).await.unwrap(), Some(vec![winners[0]]));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_threads_put_one_object_and_one_stores_it() {
    let store = MemObjects::new();
    let id = ObjectType::Content.hash(b"once");
    let tasks: Vec<_> = (0..16)
        .map(|_| {
            let store = store.clone();
            tokio::spawn(async move { store.put(ObjectType::Content, id, b"once".to_vec()).await })
        })
        .collect();
    let mut stored = 0;
    for task in tasks {
        if task.await.unwrap().unwrap() == Put::Stored {
            stored += 1;
        }
    }
    // The store in memory is exact: one put stored it, the others found it there.
    assert_eq!(stored, 1);
    assert_eq!(store.counts().objects, 1);
}

#[test]
fn the_checks_come_in_a_fixed_order() {
    // A wrong id and a wrong length: the length, which costs nothing, is checked first.
    let long = vec![0; max_object_len() + 1];
    let error = check_object(ObjectType::Content, Hash::from_bytes([0; 32]), &long);
    assert!(
        matches!(error, Err(StoreError::ObjectTooLong { .. })),
        "{error:?}"
    );
    // A wrong key and a long value: the key first.
    let error = check_record(b"", &vec![0; MAX_VALUE_LEN + 1]);
    assert!(
        matches!(error, Err(StoreError::InvalidKey { len: 0 })),
        "{error:?}"
    );
    assert!(check_key(&[0]).is_ok());
    assert!(check_object(ObjectType::Content, ObjectType::Content.hash(b""), b"").is_ok());
    // Too many keys, one of them wrong: their number first, then the first wrong key.
    let mut keys = vec![b"k".to_vec(); MAX_RECORDS_READ + 1];
    keys[3] = Vec::new();
    let error = check_keys(&keys);
    assert!(
        matches!(error, Err(StoreError::TooManyKeys { count, max })
            if count == MAX_RECORDS_READ + 1 && max == MAX_RECORDS_READ),
        "{error:?}"
    );
    keys.truncate(MAX_RECORDS_READ);
    keys[7] = vec![0; MAX_KEY_LEN + 1];
    let error = check_keys(&keys);
    assert!(
        matches!(error, Err(StoreError::InvalidKey { len: 0 })),
        "{error:?}"
    );
    keys[3] = b"k".to_vec();
    keys[7] = b"k".to_vec();
    assert!(check_keys(&keys).is_ok());
    assert!(check_keys(&[]).is_ok());
}

#[test]
fn errors_say_what_happened() {
    let given = ObjectType::Content.hash(b"a");
    let actual = ObjectType::Content.hash(b"b");
    let error = StoreError::WrongId {
        ty: ObjectType::Content,
        given,
        actual,
    };
    let text = error.to_string();
    assert!(text.contains(&given.to_string()), "{text}");
    assert!(text.contains(&actual.to_string()), "{text}");

    let error = StoreError::RecordConflict {
        key: b"tree/\x01".to_vec(),
        existing: b"v".to_vec(),
    };
    assert!(error.to_string().contains("tree/\\x01"), "{error}");

    let error = StoreError::TooManyKeys {
        count: 2_000,
        max: MAX_RECORDS_READ,
    };
    assert!(error.is_refusal());
    assert!(error.to_string().contains("2000"), "{error}");

    let cause = std::io::Error::other("the disk is on fire");
    let error = StoreError::failed(cause);
    assert!(!error.is_refusal());
    assert!(error.to_string().contains("the disk is on fire"), "{error}");
    let source = error.source().unwrap();
    assert_eq!(source.to_string(), "the disk is on fire");
    // A failure can be cloned and shared between tasks.
    let copy = error.clone();
    assert!(matches!(copy, StoreError::Failed(_)));
}

#[tokio::test]
async fn an_object_has_a_frame_of_its_bytes_whole() {
    let store = MemObjects::new();
    let bytes = b"tree bytes".to_vec();
    let id = ObjectType::Tree.hash(&bytes);
    assert_eq!(store.frame(id).await.unwrap(), None);
    store
        .put(ObjectType::Tree, id, bytes.clone())
        .await
        .unwrap();
    let got = store.frame(id).await.unwrap().unwrap();
    let (frame, used) = urd_types::frame::decode(&got).unwrap();
    assert_eq!(used, got.len());
    assert_eq!(frame.id, id);
    assert_eq!(frame.object_type(), Some(ObjectType::Tree));
    assert_eq!(frame.codec, urd_types::frame::Codec::None);
    assert_eq!(frame.payload, &bytes[..]);
}

#[tokio::test]
async fn a_put_with_a_frame_stores_the_object_as_a_put_does() {
    // A store that keeps no frames stores the bytes, whatever frame comes with them.
    let store = MemObjects::new();
    let bytes = b"a content".to_vec();
    let id = ObjectType::Content.hash(&bytes);
    for (frame, expected) in [
        (Vec::new(), Put::Stored),
        (b"no frame".to_vec(), Put::AlreadyThere),
    ] {
        let put = store.put_frame(ObjectType::Content, id, bytes.clone(), frame);
        assert_eq!(put.await.unwrap(), expected);
    }
    let stored = store.get(id).await.unwrap().unwrap();
    assert_eq!((stored.ty, stored.bytes), (ObjectType::Content, bytes));
    // And checks them as a put does.
    let other = Hash::from_bytes([3; 32]);
    let error = store
        .put_frame(ObjectType::Content, other, b"other".to_vec(), Vec::new())
        .await
        .unwrap_err();
    assert!(matches!(error, StoreError::WrongId { .. }), "{error}");
    assert!(!store.has(other).await.unwrap());
}
