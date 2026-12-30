//! Namespaces: the ids of regions, a store in memory that keeps each region apart, the
//! defaults of a store that keeps none, and a store that fails on purpose in a region.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use urd_store::contract::{self, Promise};
use urd_store::{
    Fault, Faulty, InvalidRegionId, MemObjects, Namespace, ObjectBackend, ObjectBackendExt, Put,
    RegionId, SetOnce, StoreError, Stored,
};
use urd_types::Hash;
use urd_types::id::ContentId;
use urd_types::object::ObjectType;

fn region(id: &str) -> Namespace {
    Namespace::Region(RegionId::new(id).unwrap())
}

#[test]
fn a_region_id_follows_the_rule_of_a_component_of_a_ref_name() {
    for good in [
        "a",
        "hr",
        "hr-2026",
        "a.b",
        "a_b",
        "0",
        "x.lock2",
        &"a".repeat(64),
    ] {
        assert_eq!(RegionId::new(good).unwrap().as_str(), good);
        assert_eq!(good.parse::<RegionId>().unwrap().to_string(), good);
    }
    let bad = [
        ("", InvalidRegionId::Empty),
        (&"a".repeat(65), InvalidRegionId::TooLong { len: 65 }),
        (".a", InvalidRegionId::Start),
        ("-a", InvalidRegionId::Start),
        ("_a", InvalidRegionId::Start),
        ("a/b", InvalidRegionId::Byte { position: 1 }),
        ("aB", InvalidRegionId::Byte { position: 1 }),
        ("a b", InvalidRegionId::Byte { position: 1 }),
        ("a..b", InvalidRegionId::Byte { position: 2 }),
        ("a.", InvalidRegionId::End),
        ("a.lock", InvalidRegionId::End),
    ];
    for (id, why) in bad {
        assert_eq!(RegionId::new(id), Err(why), "{id:?}");
        assert_ne!(why.to_string(), "");
    }
}

#[test]
fn only_the_bytes_of_files_and_conflicts_live_in_a_region() {
    let a = region("a");
    for tag in 0..=u8::MAX {
        let Some(ty) = ObjectType::from_tag(tag) else {
            continue;
        };
        assert!(Namespace::PUBLIC.admits(ty));
        assert_eq!(
            a.admits(ty),
            matches!(
                ty,
                ObjectType::Content | ObjectType::Chunk | ObjectType::Conflict
            ),
            "{ty:?}"
        );
    }
    assert_eq!(Namespace::of(None), Namespace::Public);
    assert_eq!(Namespace::of(Some(RegionId::new("a").unwrap())), a);
    assert_eq!(Namespace::from(RegionId::new("a").unwrap()), a);
    assert_eq!(a.region().unwrap().as_str(), "a");
    assert!(Namespace::default().is_public());
}

#[tokio::test]
async fn the_store_in_memory_keeps_each_region_apart() {
    contract::check_regions(async || MemObjects::new())
        .await
        .unwrap();
}

#[tokio::test]
async fn contents_round_trip_in_a_region_and_count_once_per_namespace() {
    let store = MemObjects::new();
    let a = region("a");
    let id = store
        .put_content_in(&a, b"secret\n".to_vec())
        .await
        .unwrap();
    assert_eq!(id, ContentId::of(b"secret\n"));
    assert_eq!(
        store.get_content_in(&a, id).await.unwrap(),
        Some(b"secret\n".to_vec())
    );
    assert_eq!(store.get_content(id).await.unwrap(), None);
    assert_eq!(store.get_content_in(&region("b"), id).await.unwrap(), None);
    assert_eq!(store.counts().objects, 1);
    store.put_content(b"secret\n".to_vec()).await.unwrap();
    assert_eq!(store.counts().objects, 2);
    assert_eq!(store.counts().object_bytes, 14);
    // A tree under a content's id is not read as contents, in a region as in public.
    let tree = ObjectType::Tree.hash(b"x");
    store
        .put(ObjectType::Tree, tree, b"x".to_vec())
        .await
        .unwrap();
    assert!(matches!(
        store
            .get_content_in(Namespace::PUBLIC, ContentId::from_hash(tree))
            .await,
        Err(StoreError::WrongType { .. })
    ));
}

/// A store that keeps no regions: the methods without a namespace, nothing more.
#[derive(Clone, Default)]
struct Plain(MemObjects);

impl ObjectBackend for Plain {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        self.0.put(ty, id, bytes).await
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        self.0.get(id).await
    }

    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        self.0.has(id).await
    }

    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        self.0.set_record(key, value).await
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.0.record(key).await
    }
}

#[tokio::test]
async fn a_store_that_keeps_no_regions_refuses_them_and_keeps_its_public_namespace() {
    let store = Plain::default();
    let a = region("a");
    let id = ObjectType::Content.hash(b"x");
    let refused = |answer: &StoreError| {
        matches!(answer, StoreError::NoRegions { region } if region.as_str() == "a")
            && answer.is_refusal()
    };
    let put = store
        .put_in(&a, ObjectType::Content, id, b"x".to_vec())
        .await;
    assert!(refused(&put.unwrap_err()));
    let framed = store
        .put_frame_in(&a, ObjectType::Content, id, b"x".to_vec(), Vec::new())
        .await;
    assert!(refused(&framed.unwrap_err()));
    assert!(refused(&store.get_in(&a, id).await.unwrap_err()));
    assert!(refused(&store.frame_in(&a, id).await.unwrap_err()));
    assert!(refused(&store.has_in(&a, id).await.unwrap_err()));
    assert_eq!(store.0.counts().objects, 0);

    // In the public namespace, the methods that take one are those without one.
    let public = Namespace::PUBLIC;
    assert_eq!(
        store
            .put_in(public, ObjectType::Content, id, b"x".to_vec())
            .await
            .unwrap(),
        Put::Stored
    );
    assert!(store.has_in(public, id).await.unwrap());
    assert_eq!(store.get_in(public, id).await.unwrap().unwrap().bytes, b"x");
    assert!(store.frame_in(public, id).await.unwrap().is_some());
    assert!(store.0.has(id).await.unwrap());
}

#[tokio::test]
async fn a_store_that_fails_on_purpose_fails_calls_in_a_region_as_in_public() {
    let store = Faulty::new(MemObjects::new());
    let a = region("a");
    let id = ObjectType::Content.hash(b"x");
    store.fail_nth(0, Fault::After);
    assert!(
        store
            .put_in(&a, ObjectType::Content, id, b"x".to_vec())
            .await
            .is_err()
    );
    assert!(store.inner().has_in(&a, id).await.unwrap());
    assert!(!store.inner().has(id).await.unwrap());
    store.fail_nth(0, Fault::Before);
    assert!(store.get_in(&a, id).await.is_err());
    store.fail_nth(0, Fault::Before);
    assert!(store.has_in(&a, id).await.is_err());
    assert!(store.has_in(&a, id).await.unwrap());
    assert_eq!(store.get_in(&a, id).await.unwrap().unwrap().bytes, b"x");
    assert!(store.frame_in(&a, id).await.unwrap().is_some());
    contract::check_regions(async || Faulty::new(MemObjects::new()))
        .await
        .unwrap();
}

#[test]
fn the_promise_of_namespaces_is_the_tenth() {
    assert_eq!(Promise::Namespaces.number(), 10);
}
