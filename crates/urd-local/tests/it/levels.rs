//! The level of zstd each type of object is stored at in a repository: the nodes of trees,
//! roots and shards, at zstd's fast level `-1`, since their ids make them compress little;
//! contents, chunks, changesets and lists of file changes at zstd's default level.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use support::{Machine, repo};
use urd_local::{Local, OBJECTS_DIR, Options};
use urd_store::ObjectBackend;
use urd_types::frame::{self, Codec};
use urd_types::object::ObjectType;

/// Every type of object, with the level a repository stores it at.
const LEVELS: [(ObjectType, i32); 6] = [
    (ObjectType::Content, 3),
    (ObjectType::Chunk, 3),
    (ObjectType::Changeset, 3),
    (ObjectType::FileChangeList, 3),
    (ObjectType::Tree, -1),
    (ObjectType::TreeShard, -1),
];

/// Lines of text, `len` bytes of them, that differ with `seed`: bytes that compress well,
/// and differently at each level.
fn text(seed: usize, len: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(len);
    let mut line = 0;
    while bytes.len() < len {
        let words = ["tree", "node", "shard", "entry", "name", "content", "list"];
        let word = words[(line * 7 + seed) % words.len()];
        bytes.extend_from_slice(format!("{line} {word} of {seed}: {}\n", line * seed).as_bytes());
        line += 1;
    }
    bytes.truncate(len);
    bytes
}

#[test]
fn tree_nodes_are_stored_at_a_fast_level_and_the_rest_at_the_default_level() {
    let objects: Vec<(ObjectType, i32, Vec<u8>)> = LEVELS
        .iter()
        .enumerate()
        .map(|(seed, &(ty, level))| (ty, level, text(seed, 50_000)))
        .collect();
    // The two levels give other bytes for each object: the frame tells which one it was.
    for (ty, _, bytes) in &objects {
        assert_ne!(
            frame::compress(bytes, -1, usize::MAX),
            frame::compress(bytes, 3, usize::MAX),
            "{ty:?}"
        );
    }
    let mut machine = Machine::new(1);
    let all = objects.clone();
    let segments = machine.run(move |env| async move {
        for deferred in [false, true] {
            let options = Options::default().with_defer(deferred);
            let local = if deferred {
                Local::open(env.clone(), &repo(), options).await.unwrap()
            } else {
                Local::init(env.clone(), &repo(), options).await.unwrap()
            };
            for (ty, _, bytes) in &all {
                let mut bytes = bytes.clone();
                // Each opening puts objects of its own.
                bytes.push(u8::from(deferred));
                local.put(*ty, ty.hash(&bytes), bytes).await.unwrap();
            }
            local.close().await.unwrap();
        }
        urd_segstore::segment::file_name(1)
    });
    let segment = machine
        .file(&repo().join(OBJECTS_DIR).join(segments))
        .unwrap();
    let mut at = urd_segstore::segment::HEADER_LEN;
    let mut found = Vec::new();
    while at < segment.len() {
        let (frame, used) = frame::decode(&segment[at..]).unwrap();
        found.push((frame.tag, frame.codec, frame.payload.to_vec()));
        at += used;
    }
    assert_eq!(found.len(), 2 * objects.len());
    for (n, (tag, codec, payload)) in found.iter().enumerate() {
        let (ty, level, bytes) = &objects[n % objects.len()];
        let mut bytes = bytes.clone();
        bytes.push(u8::from(n >= objects.len()));
        assert_eq!(*tag, ty.tag());
        assert_eq!(*codec, Codec::Zstd, "{ty:?}");
        assert_eq!(
            Some(payload),
            frame::compress(&bytes, *level, usize::MAX).as_ref(),
            "{ty:?} at level {level}"
        );
    }
}

#[test]
fn an_object_is_given_in_the_frame_it_is_stored_in() {
    let objects: Vec<(ObjectType, Vec<u8>)> = LEVELS
        .iter()
        .enumerate()
        .map(|(seed, &(ty, _))| (ty, text(seed, 20_000)))
        .collect();
    let mut machine = Machine::new(2);
    let all = objects.clone();
    let (frames, missing) = machine.run(move |env| async move {
        let local = Local::init(env.clone(), &repo(), Options::default())
            .await
            .unwrap();
        let mut frames = Vec::new();
        for (ty, bytes) in &all {
            let id = ty.hash(bytes);
            local.put(*ty, id, bytes.clone()).await.unwrap();
            frames.push(local.frame(id).await.unwrap().unwrap());
        }
        let missing = local.frame(ObjectType::Content.hash(b"absent")).await;
        local.close().await.unwrap();
        (frames, missing.unwrap())
    });
    assert_eq!(missing, None);
    let segment = machine
        .file(
            &repo()
                .join(OBJECTS_DIR)
                .join(urd_segstore::segment::file_name(1)),
        )
        .unwrap();
    for ((ty, bytes), got) in objects.iter().zip(&frames) {
        let (frame, used) = frame::decode(got).unwrap();
        assert_eq!(used, got.len());
        assert_eq!((frame.id, frame.tag), (ty.hash(bytes), ty.tag()));
        // Compressed, as the store holds it, and found as it is in its segment.
        assert_eq!(frame.codec, Codec::Zstd, "{ty:?}");
        assert_eq!(&*frame.unpack().unwrap(), &bytes[..]);
        assert!(segment.windows(got.len()).any(|window| window == &got[..]));
    }
}

#[test]
fn an_object_put_with_a_compressed_frame_of_it_is_stored_in_that_frame() {
    // Frames compressed at a level the repository doesn't use, so that they are not its own.
    let objects: Vec<(ObjectType, Vec<u8>, Vec<u8>)> = LEVELS
        .iter()
        .enumerate()
        .map(|(seed, &(ty, _))| {
            let bytes = text(10 + seed, 20_000);
            let payload = frame::compress(&bytes, 19, usize::MAX).unwrap();
            let mut framed = Vec::new();
            frame::encode(
                &frame::Frame {
                    id: ty.hash(&bytes),
                    tag: ty.tag(),
                    codec: Codec::Zstd,
                    raw_len: u32::try_from(bytes.len()).unwrap(),
                    payload: &payload,
                },
                &mut framed,
            )
            .unwrap();
            (ty, bytes, framed)
        })
        .collect();
    let mut machine = Machine::new(3);
    let all = objects.clone();
    let (frames, got, refused) = machine.run(move |env| async move {
        let local = Local::init(env.clone(), &repo(), Options::default())
            .await
            .unwrap();
        let (mut frames, mut got) = (Vec::new(), Vec::new());
        for (ty, bytes, given) in &all {
            let id = ty.hash(bytes);
            let put = local.put_frame(*ty, id, bytes.clone(), given.clone());
            assert_eq!(put.await.unwrap(), urd_store::Put::Stored);
            frames.push(local.frame(id).await.unwrap().unwrap());
            got.push(local.get(id).await.unwrap().unwrap().bytes);
        }
        // Refused as a put is: bytes that don't hash to the id.
        let (ty, bytes, given) = &all[0];
        let refused = local
            .put_frame(*ty, ty.hash(b"other"), bytes.clone(), given.clone())
            .await;
        local.close().await.unwrap();
        (frames, got, refused)
    });
    for (((ty, bytes, given), read), stored) in objects.iter().zip(&frames).zip(&got) {
        assert!(read == given, "{ty:?}: not stored in the frame given");
        assert!(stored == bytes, "{ty:?}: other bytes");
    }
    assert!(
        matches!(refused, Err(urd_store::StoreError::WrongId { .. })),
        "{refused:?}"
    );
}
