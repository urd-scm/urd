//! Bubbles: their ids, a store in memory that keeps each bubble apart and puts it through the
//! trash, the defaults of a store that keeps none, and a store that fails on purpose.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use urd_store::contract;
use urd_store::{
    BubbleId, Faulty, InvalidBubbleId, MemObjects, Namespace, ObjectBackend, Put, RegionId,
    SetOnce, StoreError, Stored, bubble_records_prefix,
};
use urd_types::Hash;
use urd_types::object::ObjectType;

#[test]
fn a_bubble_id_is_written_as_32_lowercase_hex_digits() {
    let id = BubbleId::from_bytes(*b"0123456789abcdef");
    let text = id.to_string();
    assert_eq!(text, "30313233343536373839616263646566");
    assert_eq!(text.parse::<BubbleId>(), Ok(id));
    assert_eq!(id.as_bytes(), b"0123456789abcdef");
    for bad in [
        "",
        "3031",
        &"AB".repeat(16),
        &format!("{text}0"),
        &format!("{}g", &text[..31]),
        &format!("{}/", &text[..31]),
    ] {
        assert_eq!(bad.parse::<BubbleId>(), Err(InvalidBubbleId), "{bad:?}");
    }
    assert_eq!(
        "ab".repeat(16).parse(),
        Ok(BubbleId::from_bytes([0xab; 16]))
    );
    assert_eq!(
        bubble_records_prefix(&id),
        format!("bubble/{text}/").into_bytes()
    );
}

#[test]
fn a_namespace_inside_a_bubble_keeps_its_kind() {
    let bubble = BubbleId::from_bytes([3; 16]);
    let region = Namespace::Region(RegionId::new("hr").unwrap());
    let public = Namespace::PUBLIC.in_bubble(bubble);
    let secret = region.in_bubble(bubble);
    assert_eq!(public, Namespace::Bubble(bubble));
    assert_eq!(
        secret,
        Namespace::BubbleRegion(bubble, RegionId::new("hr").unwrap())
    );
    assert_eq!(public.permanent(), Namespace::Public);
    assert_eq!(secret.permanent(), region);
    assert_eq!(region.permanent(), region);
    assert!(!public.is_public() && public.region().is_none());
    assert_eq!(secret.region(), region.region());
    for tag in 0..=u8::MAX {
        let Some(ty) = ObjectType::from_tag(tag) else {
            continue;
        };
        assert!(public.admits(ty));
        assert_eq!(secret.admits(ty), region.admits(ty), "{ty:?}");
    }
    let other = BubbleId::from_bytes([4; 16]);
    assert_eq!(secret.in_bubble(other).bubble(), Some(&other));
    assert_eq!(secret.to_string(), format!("region hr of bubble {bubble}"));
}

#[tokio::test]
async fn a_store_in_memory_keeps_bubbles_and_their_trash() {
    contract::check_bubbles(async || MemObjects::new())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_store_that_fails_on_purpose_hands_bubbles_to_its_store() {
    contract::check_bubbles(async || Faulty::new(MemObjects::new()))
        .await
        .unwrap();
}

/// A store that keeps neither regions nor bubbles: the methods without a namespace.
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
async fn a_store_that_keeps_no_bubbles_refuses_them_and_never_writes_elsewhere() {
    let store = Plain::default();
    let bubble = BubbleId::from_bytes([9; 16]);
    let region = Namespace::Region(RegionId::new("a").unwrap());
    let id = ObjectType::Content.hash(b"x");
    for ns in [
        Namespace::PUBLIC.in_bubble(bubble),
        region.in_bubble(bubble),
    ] {
        let refused = |answer: &StoreError| {
            matches!(answer, StoreError::NoBubbles { bubble: b } if *b == bubble)
                && answer.is_refusal()
        };
        let put = store
            .put_in(&ns, ObjectType::Content, id, b"x".to_vec())
            .await;
        assert!(refused(&put.unwrap_err()), "{ns}");
        let framed = store
            .put_frame_in(&ns, ObjectType::Content, id, b"x".to_vec(), Vec::new())
            .await;
        assert!(refused(&framed.unwrap_err()));
        assert!(refused(&store.get_in(&ns, id).await.unwrap_err()));
        assert!(refused(&store.frame_in(&ns, id).await.unwrap_err()));
        assert!(refused(&store.has_in(&ns, id).await.unwrap_err()));
        assert!(refused(&store.has_many_in(&ns, &[id]).await.unwrap_err()));
    }
    // Nothing reached the public namespace, or any other.
    assert_eq!(store.0.counts().objects, 0);
    store.drop_bubbles(&[bubble]).await.unwrap();
    assert_eq!(
        store.bubbles_in_trash().await.unwrap(),
        Vec::<BubbleId>::new()
    );
    assert!(!store.restore_bubble(&bubble).await.unwrap());
    store.remove_bubbles(&[bubble]).await.unwrap();
    assert_eq!(store.bubble_bytes(&bubble).await.unwrap(), 0);
}
