//! The records of the contents of a region: under keys of their own, saying what the region
//! holds and nothing of the public namespace; the same bytes in two namespaces put, with
//! their records, in each; healing and finding by git id within a namespace.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use common::{History, changes, run};
use urd_derive::{
    ContentInfo, ContentPut, GitTree, alias_key, alias_key_in, blob_content, blob_content_in,
    content_info, content_info_in, derive, healed_info_in, info_key, info_key_in, put_content,
    put_content_in,
};
use urd_store::{MemObjects, Namespace, ObjectBackend, ObjectBackendExt, RegionId};
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::ContentId;

fn region(id: &str) -> Namespace {
    Namespace::Region(RegionId::new(id).unwrap())
}

#[test]
fn the_keys_of_a_region_are_its_own_and_the_public_ones_stay() {
    let content = ContentId::of(b"hello\n");
    let (_, info) = ContentInfo::of(b"hello\n");
    let blob = info.git.unwrap();
    assert_eq!(info_key_in(Namespace::PUBLIC, content), info_key(content));
    assert_eq!(alias_key_in(Namespace::PUBLIC, blob), alias_key(blob));
    let a = region("hr");
    assert_eq!(
        info_key_in(&a, content),
        [
            b"content/region/hr/info/1/".as_slice(),
            content.hash().as_bytes()
        ]
        .concat()
    );
    assert_eq!(
        alias_key_in(&a, blob),
        [b"content/region/hr/git/1/".as_slice(), blob.as_bytes()].concat()
    );
}

#[test]
fn a_content_put_in_a_region_has_its_records_there_and_none_in_public() {
    run(async {
        let store = MemObjects::new();
        let a = region("a");
        let id = put_content_in(&store, &a, b"secret\n".to_vec())
            .await
            .unwrap();
        let (_, info) = ContentInfo::of(b"secret\n");
        assert_eq!(content_info_in(&store, &a, id).await.unwrap(), Some(info));
        assert_eq!(
            blob_content_in(&store, &a, info.git.unwrap())
                .await
                .unwrap(),
            Some(id)
        );
        assert_eq!(content_info(&store, id).await.unwrap(), None);
        assert_eq!(blob_content(&store, info.git.unwrap()).await.unwrap(), None);
        assert_eq!(
            content_info_in(&store, &region("b"), id).await.unwrap(),
            None
        );
        assert!(store.has_in(&a, id.hash()).await.unwrap());
        assert!(!store.has(id.hash()).await.unwrap());

        // The same bytes put in public are stored there, with their records: the region's
        // records say nothing of the public namespace.
        assert_eq!(put_content(&store, b"secret\n".to_vec()).await.unwrap(), id);
        assert!(store.has(id.hash()).await.unwrap());
        assert_eq!(content_info(&store, id).await.unwrap(), Some(info));
        // And put in a second region, there too.
        let b = region("b");
        let put = ContentPut::read_in(&store, &b, b"secret\n".to_vec(), None)
            .await
            .unwrap();
        assert_eq!(put.id(), id);
        put_content_in(&store, &b, b"secret\n".to_vec())
            .await
            .unwrap();
        assert!(store.has_in(&b, id.hash()).await.unwrap());
        assert_eq!(store.counts().objects, 3);
    });
}

#[test]
fn a_content_of_a_region_without_its_records_is_healed_from_the_region() {
    run(async {
        let store = MemObjects::new();
        let a = region("a");
        let id = store.put_content_in(&a, b"bare\n".to_vec()).await.unwrap();
        // Not public: nothing to heal there.
        assert_eq!(
            healed_info_in(&store, Namespace::PUBLIC, id).await.unwrap(),
            None
        );
        let (_, info) = ContentInfo::of(b"bare\n");
        assert_eq!(healed_info_in(&store, &a, id).await.unwrap(), Some(info));
        assert_eq!(content_info_in(&store, &a, id).await.unwrap(), Some(info));
        assert_eq!(content_info(&store, id).await.unwrap(), None);
    });
}

#[test]
fn the_git_tree_of_a_file_kept_in_a_region_is_derived_from_its_records_there() {
    run(async {
        // The same file, once in public and once in a region alone.
        let (public, secret) = (MemObjects::new(), MemObjects::new());
        let hr = region("hr");
        let id = put_content(&public, b"secret\n".to_vec()).await.unwrap();
        assert_eq!(
            put_content_in(&secret, &hr, b"secret\n".to_vec())
                .await
                .unwrap(),
            id
        );
        let change = FileChange::Change {
            content: id,
            size: 7,
            kind: FileKind::Regular,
            copy_from: None,
        };
        let files = changes([("people/ada.txt", change)]);
        let in_public = History::new(public.clone()).commit(&[], &files).await;
        let in_region = History::new(secret.clone()).commit(&[], &files).await;
        assert_eq!(in_public, in_region);

        // Its info is read where it is, and the git tree is the one of the same file in
        // public.
        let git = derive::<GitTree, _>(&secret, in_region).await.unwrap().id;
        assert_eq!(
            git,
            derive::<GitTree, _>(&public, in_public).await.unwrap().id
        );
        assert!(git.is_ok());
    });
}
