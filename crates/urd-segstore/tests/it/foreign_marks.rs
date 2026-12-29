//! An index whose entries an earlier version marked foreign: a version that stored every
//! object whole, opening a store that this version wrote compressed, rebuilds its index
//! (its layout is not one it knows) and marks foreign every frame compressed with zstd. This
//! version, opening the store again, must not take those marks at its word: it reads such a
//! frame, checks it, and finds the object; a frame it can't read, or that fails its checks,
//! stays refused.
//!
//! The earlier version's index is written here by hand, as that version writes it: layout
//! `1`, an entry per object at its frame, foreign (`1`) for every frame compressed, the
//! count of the others, and the mark at the end of the last frame.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::path::Path;

use support::{DIR, Machine, Object, segment_path, write_file};
use urd_env::sim::{DiskFaults, SimEnv};
use urd_meta::{MemMeta, MetaBackend, Outcome, Txn, Write};
use urd_segstore::{Index, IndexOpen, Options, Put, SegStore, StoreError, segment};
use urd_types::Hash;
use urd_types::frame::{self, Codec, Frame};
use urd_types::object::ObjectType;

/// The prefix of the index's keys.
const PREFIX: &[u8] = b"objects/";

/// Lines of text, `len` bytes of them: bytes that compress well.
fn text(seed: u64, len: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(len);
    let mut line = 0;
    while bytes.len() < len {
        bytes.extend_from_slice(format!("line {line} of object {seed}\n").as_bytes());
        line += 1;
    }
    bytes.truncate(len);
    bytes
}

/// The objects this version writes: text, which it compresses, and noise, which it writes
/// whole.
fn objects() -> Vec<Object> {
    let mut objects: Vec<Object> = (0..6)
        .map(|n| Object::new(ObjectType::Content, &text(n, 3_000)))
        .collect();
    objects.extend((0..3).map(|n| Object::numbered(100 + n, 500)));
    objects
}

/// An object stored only in a frame compressed with a dictionary: foreign to this version
/// too.
fn with_dictionary() -> (Object, Vec<u8>) {
    let object = Object::new(ObjectType::Content, &text(50, 2_000));
    let payload = frame::compress(&object.bytes, 3, usize::MAX).unwrap();
    (object.clone(), encoded(&object, Codec::ZstdDict, &payload))
}

/// An object named by a frame compressed with zstd, with a good checksum, that decompresses
/// to other bytes of its length: damaged, never the object.
fn lying() -> (Object, Vec<u8>) {
    let object = Object::new(ObjectType::Content, &text(60, 2_000));
    let other = text(61, 2_000);
    let payload = frame::compress(&other, 3, usize::MAX).unwrap();
    (object.clone(), encoded(&object, Codec::Zstd, &payload))
}

/// The frame of `object` whose payload is `payload`, of `codec`.
fn encoded(object: &Object, codec: Codec, payload: &[u8]) -> Vec<u8> {
    let frame = Frame {
        id: object.id,
        tag: object.ty.tag(),
        codec,
        raw_len: u32::try_from(object.bytes.len()).unwrap(),
        payload,
    };
    let mut out = Vec::new();
    frame::encode(&frame, &mut out).unwrap();
    out
}

/// The frames of a segment's bytes: offset, length, id and codec of each.
fn frames_of(bytes: &[u8]) -> Vec<(u64, u64, Hash, Codec)> {
    let mut frames = Vec::new();
    let mut at = segment::HEADER_LEN;
    while at < bytes.len() {
        let (frame, used) = frame::decode(&bytes[at..]).unwrap();
        frames.push((at as u64, used as u64, frame.id, frame.codec));
        at += used;
    }
    frames
}

/// The keys and values of the index that a version that stored every object whole writes
/// for the frames of segment 1, once it rebuilt the index.
fn index_of_layout_1(frames: &[(u64, u64, Hash, Codec)]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let key = |tag: u8, rest: &[u8]| [PREFIX, &[tag], rest].concat();
    let mut pairs = Vec::new();
    let mut readable = 0_u64;
    for &(offset, len, id, codec) in frames {
        let foreign = codec != Codec::None;
        readable += u64::from(!foreign);
        let mut entry = vec![u8::from(foreign)];
        for field in [1_u64, offset, len] {
            entry.extend_from_slice(&field.to_le_bytes());
        }
        pairs.push((key(b'o', id.as_bytes()), entry));
    }
    let &(offset, len, id, _) = frames.last().unwrap();
    let mut state = vec![1, 0];
    for field in [readable, 1, offset, len] {
        state.extend_from_slice(&field.to_le_bytes());
    }
    state.extend_from_slice(id.as_bytes());
    pairs.push((key(b'm', &[]), state));
    pairs
}

async fn open(env: &SimEnv, meta: &MemMeta) -> SegStore<SimEnv> {
    let options = Options::default().with_index(Index::new(meta.clone(), PREFIX));
    let (store, report) = SegStore::open(env.clone(), Path::new(DIR), options)
        .await
        .unwrap();
    assert!(
        matches!(report.index, IndexOpen::FromMark { segment: 1, .. }),
        "{:?}",
        report.index
    );
    store
}

/// A store this version wrote, compressed, then a frame with a dictionary and a lying one
/// after it, and the index an earlier version would write for it: the machine, and the
/// metadata store that holds that index.
fn downgraded() -> (Machine, MemMeta) {
    let mut machine = Machine::new(1, DiskFaults::default());
    machine.run(|env| async move {
        let meta = MemMeta::new();
        let store = SegStore::open(
            env.clone(),
            Path::new(DIR),
            Options::default().with_index(Index::new(meta, PREFIX)),
        )
        .await
        .unwrap()
        .0;
        for object in objects() {
            object.put(&store).await.unwrap();
        }
        store.close().await;
    });
    let mut bytes = machine.file(&segment_path(1)).unwrap();
    assert!(machine.file(&segment_path(2)).is_none(), "one segment");
    bytes.extend_from_slice(&with_dictionary().1);
    bytes.extend_from_slice(&lying().1);
    let frames = frames_of(&bytes);
    let compressed = frames.iter().filter(|f| f.3 == Codec::Zstd).count();
    assert_eq!(compressed, 7, "the six texts and the lying frame");
    let pairs = index_of_layout_1(&frames);
    let meta = machine.run(move |env| async move {
        write_file(&env, segment_path(1), bytes).await.unwrap();
        let meta = MemMeta::new();
        let writes = pairs
            .into_iter()
            .map(|(key, value)| Write::Put(key, value))
            .collect();
        let outcome = meta.txn(Txn::new(Vec::new(), writes)).await.unwrap();
        assert!(matches!(outcome, Outcome::Committed { .. }), "{outcome:?}");
        meta
    });
    (machine, meta)
}

#[test]
fn objects_an_earlier_version_marked_foreign_are_found_by_contains() {
    let (mut machine, meta) = downgraded();
    machine.run(move |env| async move {
        let store = open(&env, &meta).await;
        for object in objects() {
            assert!(store.contains(object.id).await.unwrap(), "{object:?}");
        }
        assert!(!store.contains(with_dictionary().0.id).await.unwrap());
        assert!(!store.contains(lying().0.id).await.unwrap());
        store.close().await;
    });
}

#[test]
fn objects_an_earlier_version_marked_foreign_are_found_by_contains_many() {
    let (mut machine, meta) = downgraded();
    machine.run(move |env| async move {
        let store = open(&env, &meta).await;
        let mut ids: Vec<Hash> = objects().iter().map(|object| object.id).collect();
        let mut expected = vec![true; ids.len()];
        // Still foreign to this version, or never the object: not held.
        ids.extend([with_dictionary().0.id, lying().0.id]);
        expected.extend([false, false]);
        assert_eq!(store.contains_many(&ids).await.unwrap(), expected);
        store.close().await;
    });
}

#[test]
fn an_entry_past_the_mark_is_trusted_neither_by_contains_nor_by_contains_many() {
    // An entry that a transaction of an earlier session left past the mark, without the
    // state that would have moved the mark past it: of a frame the segment never kept.
    let (mut machine, meta) = downgraded();
    let end = machine.file(&segment_path(1)).unwrap().len() as u64;
    let ghost = Object::new(ObjectType::Content, &text(70, 1_000));
    let (id, kept) = (ghost.id, objects()[0].id);
    machine.run(move |env| async move {
        let mut entry = vec![0];
        for field in [1_u64, end, 100] {
            entry.extend_from_slice(&field.to_le_bytes());
        }
        let key = [PREFIX, b"o", id.as_bytes()].concat();
        let writes = vec![Write::Put(key, entry)];
        let outcome = meta.txn(Txn::new(Vec::new(), writes)).await.unwrap();
        assert!(matches!(outcome, Outcome::Committed { .. }), "{outcome:?}");
        let store = open(&env, &meta).await;
        assert!(!store.contains(id).await.unwrap());
        assert_eq!(
            store.contains_many(&[id, kept]).await.unwrap(),
            vec![false, true]
        );
        store.close().await;
    });
}

#[test]
fn objects_an_earlier_version_marked_foreign_are_got() {
    let (mut machine, meta) = downgraded();
    machine.run(move |env| async move {
        let store = open(&env, &meta).await;
        for object in objects() {
            assert_eq!(store.get(object.id).await.unwrap(), Some(object.stored()));
            // Now from the location kept for the session.
            assert_eq!(store.get(object.id).await.unwrap(), Some(object.stored()));
            assert!(store.contains(object.id).await.unwrap());
        }
        // Still foreign to this version: refused, as is a frame that gives other bytes.
        for refused in [with_dictionary().0, lying().0] {
            let got = store.get(refused.id).await;
            assert!(
                matches!(got, Err(StoreError::Unsupported { id }) if id == refused.id),
                "{got:?}"
            );
        }
        store.close().await;
    });
}

#[test]
fn a_put_of_an_object_an_earlier_version_marked_foreign_writes_nothing() {
    let (mut machine, meta) = downgraded();
    let before = machine.file(&segment_path(1)).unwrap();
    let index = meta.clone();
    machine.run(move |env| async move {
        let store = open(&env, &index).await;
        for object in objects() {
            assert_eq!(object.put(&store).await.unwrap(), Put::AlreadyPresent);
        }
        assert_eq!(store.held().checked_puts, objects().len() as u64);
        store.close().await;
    });
    assert!(
        machine.file(&segment_path(1)).unwrap() == before,
        "a frame was written"
    );
    // An object held only in a frame that fails its checks is written again, and read.
    let (lie, _) = lying();
    machine.run(move |env| async move {
        let store = open(&env, &meta).await;
        assert_eq!(lie.put(&store).await.unwrap(), Put::Stored);
        assert_eq!(store.get(lie.id).await.unwrap(), Some(lie.stored()));
        for object in objects() {
            assert_eq!(store.get(object.id).await.unwrap(), Some(object.stored()));
        }
        store.close().await;
    });
    assert!(machine.file(&segment_path(1)).unwrap().len() > before.len());
}
