//! The level of zstd each type of object is stored at in a repository: the nodes of trees,
//! roots and shards, at zstd's fastest level, since their ids make them compress little;
//! contents, chunks, changesets and lists of file changes at zstd's default level.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod support;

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
    (ObjectType::Tree, 1),
    (ObjectType::TreeShard, 1),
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
fn tree_nodes_are_stored_at_the_fastest_level_and_the_rest_at_the_default_level() {
    let objects: Vec<(ObjectType, i32, Vec<u8>)> = LEVELS
        .iter()
        .enumerate()
        .map(|(seed, &(ty, level))| (ty, level, text(seed, 50_000)))
        .collect();
    // The two levels give other bytes for each object: the frame tells which one it was.
    for (ty, _, bytes) in &objects {
        assert_ne!(
            frame::compress(bytes, 1, usize::MAX),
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
