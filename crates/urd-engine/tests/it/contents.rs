//! Putting contents and nodes of lists of file changes: their answers, their bounds, and
//! the puts of one call in flight together.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;

use common::stores::InFlight;
use common::{Clock, Repo, build_changes, content, path, refusal, run, write};
use urd_engine::{Engine, MAX_CALL_BYTES, MAX_ITEMS, Refusal, RepoApi};
use urd_meta::MemMeta;
use urd_store::{MemObjects, ObjectBackend};
use urd_types::changeset::{FileChangeList, FileChanges};
use urd_types::frame::MAX_PAYLOAD_LEN;
use urd_types::id::{ContentId, FileChangeListId};
use urd_types::object::Object;

#[test]
fn contents_are_put_in_order_and_again_with_the_same_answer() {
    run(async {
        let repo = Repo::new().await;
        let contents = vec![content(1), content(2), Vec::new(), content(1)];
        let ids: Vec<_> = contents.iter().map(|c| ContentId::of(c)).collect();
        assert_eq!(
            repo.engine.put_contents(contents.clone()).await.unwrap(),
            ids
        );
        assert_eq!(repo.engine.put_contents(contents).await.unwrap(), ids);
        let missing = ContentId::of(&content(3));
        assert_eq!(
            repo.engine
                .has_contents(&[ids[1], missing, ids[2], ids[0]])
                .await
                .unwrap(),
            [true, false, true, true]
        );
        assert_eq!(
            repo.engine.read_content(ids[2]).await.unwrap(),
            Some(Vec::new())
        );
        assert_eq!(repo.engine.put_contents(Vec::new()).await.unwrap(), []);
    });
}

#[test]
fn a_call_holds_at_most_1024_contents_and_stores_nothing_past_it() {
    run(async {
        let repo = Repo::new().await;
        let most: Vec<_> = (0..MAX_ITEMS as u64).map(content).collect();
        assert_eq!(repo.engine.put_contents(most).await.unwrap().len(), 1024);

        let past: Vec<_> = (2000..=2000 + MAX_ITEMS as u64).map(content).collect();
        let ids: Vec<_> = past.iter().map(|c| ContentId::of(c)).collect();
        assert_eq!(
            refusal(repo.engine.put_contents(past).await),
            Refusal::TooManyItems {
                count: 1025,
                max: 1024
            }
        );
        assert_eq!(
            repo.engine.has_contents(&ids[..1024]).await.unwrap(),
            [false; 1024]
        );
        assert_eq!(
            refusal(repo.engine.has_contents(&ids).await),
            Refusal::TooManyItems {
                count: 1025,
                max: 1024
            }
        );
        assert_eq!(MAX_ITEMS, 1024);
    });
}

#[test]
fn a_call_holds_at_most_the_bytes_of_the_largest_object() {
    run(async {
        let repo = Repo::new().await;
        assert_eq!(MAX_CALL_BYTES, u64::from(MAX_PAYLOAD_LEN));
        let max = MAX_PAYLOAD_LEN as usize;
        // The largest content, alone.
        let largest = vec![7; max];
        let id = ContentId::of(&largest);
        assert_eq!(repo.engine.put_contents(vec![largest]).await.unwrap(), [id]);

        // Two that are one byte too many together.
        let (a, b) = (vec![1; max / 2], vec![2; max / 2 + 1]);
        let ids = [ContentId::of(&a), ContentId::of(&b)];
        assert_eq!(
            refusal(repo.engine.put_contents(vec![a, b]).await),
            Refusal::TooManyBytes {
                bytes: MAX_CALL_BYTES + 1,
                max: MAX_CALL_BYTES
            }
        );
        assert_eq!(
            repo.engine.has_contents(&ids).await.unwrap(),
            [false, false]
        );
    });
}

#[test]
fn contents_put_with_their_frames_are_put_as_without() {
    run(async {
        let repo = Repo::new().await;
        let contents = [content(1), content(2), Vec::new(), content(1)];
        let ids: Vec<_> = contents.iter().map(|c| ContentId::of(c)).collect();
        let framed: Vec<(Vec<u8>, Vec<u8>)> = contents
            .iter()
            .map(|bytes| (bytes.clone(), plain_frame(bytes)))
            .collect();
        assert_eq!(
            repo.engine
                .put_framed_contents(framed.clone())
                .await
                .unwrap(),
            ids
        );
        assert_eq!(repo.engine.has_contents(&ids).await.unwrap(), [true; 4]);
        assert_eq!(
            repo.engine.read_content(ids[1]).await.unwrap(),
            Some(content(2))
        );
        let infos = repo.engine.content_infos(&ids).await.unwrap();
        assert!(infos.iter().all(Option::is_some), "{infos:?}");
        assert_eq!(repo.engine.put_framed_contents(framed).await.unwrap(), ids);
        // The bounds of a call of contents.
        let past: Vec<(Vec<u8>, Vec<u8>)> = (0..=MAX_ITEMS as u64)
            .map(|n| (content(n), plain_frame(&content(n))))
            .collect();
        assert_eq!(
            refusal(repo.engine.put_framed_contents(past).await),
            Refusal::TooManyItems {
                count: 1025,
                max: 1024
            }
        );
    });
}

/// The frame of the content `bytes`, uncompressed.
fn plain_frame(bytes: &[u8]) -> Vec<u8> {
    let mut frame = Vec::new();
    urd_types::frame::encode(
        &urd_types::frame::Frame {
            id: ContentId::of(bytes).hash(),
            tag: urd_types::object::ObjectType::Content.tag(),
            codec: urd_types::frame::Codec::None,
            raw_len: u32::try_from(bytes.len()).unwrap(),
            payload: bytes,
        },
        &mut frame,
    )
    .unwrap();
    frame
}

/// The nodes of a sharded list of `n` changes, the top one last, with the contents they
/// name.
fn nodes(n: u64) -> Vec<Vec<u8>> {
    let changes = (0..n)
        .map(|i| (path(&format!("f{i:05}")), write(&content(i))))
        .collect::<BTreeMap<_, _>>();
    let (file_changes, nodes) = build_changes(&[], &changes);
    assert!(matches!(file_changes, FileChanges::Sharded(_)));
    nodes.into_iter().map(|node| node.bytes).collect()
}

#[test]
fn nodes_of_lists_are_put_and_each_must_decode_alone() {
    run(async {
        let repo = Repo::new().await;
        let nodes = nodes(3000);
        let ids: Vec<_> = nodes.iter().map(|b| FileChangeListId::of(b)).collect();
        assert_eq!(
            repo.engine.put_change_lists(nodes.clone()).await.unwrap(),
            ids
        );
        assert_eq!(repo.engine.put_change_lists(nodes).await.unwrap(), ids);

        // Contents are not a node; the valid node before them is not stored.
        let leaf =
            FileChangeList::Changes([(path("f"), write(b"1"))].into_iter().collect()).to_bytes();
        let leaf_id = FileChangeListId::of(&leaf);
        let bad = content(1);
        let error = FileChangeList::from_bytes(&bad).unwrap_err();
        let refused = refusal(repo.engine.put_change_lists(vec![leaf, bad]).await);
        assert_eq!(
            refused,
            Refusal::NotAChangeList {
                index: 1,
                error: error.clone()
            }
        );
        assert_eq!(
            refused.to_string(),
            format!("item 1 is not a node of a list of file changes: {error}")
        );
        assert!(!repo.objects.has(leaf_id.hash()).await.unwrap());
    });
}

#[test]
fn a_call_of_nodes_has_the_bounds_of_a_call_of_contents() {
    run(async {
        let repo = Repo::new().await;
        let leaf =
            FileChangeList::Changes([(path("f"), write(b"1"))].into_iter().collect()).to_bytes();
        let result = repo
            .engine
            .put_change_lists(vec![leaf.clone(); MAX_ITEMS + 1])
            .await;
        assert_eq!(
            refusal(result),
            Refusal::TooManyItems {
                count: 1025,
                max: 1024
            }
        );
        assert_eq!(
            repo.engine
                .put_change_lists(vec![leaf; MAX_ITEMS])
                .await
                .unwrap()
                .len(),
            1024
        );
        let big = vec![0; MAX_PAYLOAD_LEN as usize / 2 + 1];
        let result = repo.engine.put_change_lists(vec![big.clone(), big]).await;
        assert_eq!(
            refusal(result),
            Refusal::TooManyBytes {
                bytes: MAX_CALL_BYTES + 2,
                max: MAX_CALL_BYTES
            }
        );
    });
}

#[test]
fn the_puts_of_one_call_are_in_flight_together() {
    run(async {
        let objects = InFlight::new(MemObjects::new());
        let (engine, _) = Engine::init(Clock::new(), objects.clone(), MemMeta::new())
            .await
            .unwrap();
        let contents: Vec<_> = (0..100).map(content).collect();
        engine.put_contents(contents).await.unwrap();
        assert_eq!(objects.take_most(), 100);

        let nodes = nodes(3000);
        let count = nodes.len();
        engine.put_change_lists(nodes).await.unwrap();
        assert_eq!(objects.take_most(), count);
    });
}
