//! An object's frame as the store holds it: the bytes of its segment, compressed or not,
//! for a server that sends objects as they are stored. A frame read is checked as far as
//! its checksum goes, and must be the frame of the id asked; its bytes are not hashed,
//! which is the reader's part.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod support;

use std::path::Path;

use support::{DIR, Machine, Object, segment_path};
use urd_env::sim::{DiskFaults, SimEnv};
use urd_env::{Env, File, Fs, OpenOptions};
use urd_meta::MemMeta;
use urd_segstore::{Corruption, Index, Options, SegStore, StoreError, segment};
use urd_types::Hash;
use urd_types::frame::{self, Codec, Frame, FrameError};
use urd_types::object::ObjectType;

/// Lines of text, `len` bytes of them: bytes that compress well.
fn text(seed: u64, len: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(len);
    let mut line = 0;
    while bytes.len() < len {
        bytes.extend_from_slice(format!("line {line} of object {seed}: some text\n").as_bytes());
        line += 1;
    }
    bytes.truncate(len);
    bytes
}

/// Objects of every type, that compress well and that don't, of lengths from none to
/// 300,000 bytes (compressed in the blocking pool).
fn objects() -> Vec<Object> {
    let types = [
        ObjectType::Content,
        ObjectType::Chunk,
        ObjectType::Changeset,
        ObjectType::FileChangeList,
        ObjectType::Tree,
        ObjectType::TreeShard,
    ];
    let mut objects = Vec::new();
    for (n, len) in (0_u64..).zip([0, 1, 100, 5_000, 60_000, 300_000]) {
        let ty = types[usize::try_from(n).unwrap() % types.len()];
        objects.push(Object::new(ty, &text(n, len)));
        objects.push(Object::numbered(100 + n, len));
    }
    objects
}

/// The segment `number` of the store on `machine`.
fn segment_file(machine: &Machine, number: u64) -> Vec<u8> {
    machine.file(&segment_path(number)).unwrap()
}

async fn open(env: &SimEnv, options: Options) -> SegStore<SimEnv> {
    SegStore::open(env.clone(), Path::new(DIR), options)
        .await
        .unwrap()
        .0
}

/// Checks that `got` is the frame of `object` as the store wrote it: a frame that decodes
/// whole, of the object's id and type, whose payload gives back its bytes, and which is
/// found as it is in the segment `segment`.
fn check_frame(got: &[u8], object: &Object, segment: &[u8]) {
    let (decoded, used) = frame::decode(got).unwrap();
    assert_eq!(used, got.len());
    assert_eq!(decoded.id, object.id);
    assert_eq!(decoded.tag, object.ty.tag());
    assert_eq!(&*decoded.unpack().unwrap(), &object.bytes[..]);
    assert!(
        segment.windows(got.len()).any(|window| window == got),
        "the frame of {} bytes is not the one written",
        object.bytes.len()
    );
}

#[test]
fn a_frame_is_the_bytes_the_segment_holds_compressed_or_not() {
    let objects = objects();
    let mut machine = Machine::new(1, DiskFaults::default());
    let meta = MemMeta::new();
    let all = objects.clone();
    let index = meta.clone();
    let (fresh, missing) = machine.run(move |env| async move {
        let store = open(&env, Options::default().with_index(Index::new(index, "o/"))).await;
        for object in &all {
            object.put(&store).await.unwrap();
        }
        let mut frames = Vec::new();
        for object in &all {
            frames.push(store.frame(object.id).await.unwrap().unwrap());
        }
        let missing = store.frame(Hash::from_bytes([7; 32])).await.unwrap();
        store.close().await;
        (frames, missing)
    });
    assert_eq!(missing, None);
    let segment = segment_file(&machine, 1);
    for (got, object) in fresh.iter().zip(&objects) {
        check_frame(got, object, &segment);
    }
    let codecs: Vec<Codec> = fresh
        .iter()
        .map(|got| frame::decode(got).unwrap().0.codec)
        .collect();
    assert!(codecs.contains(&Codec::Zstd) && codecs.contains(&Codec::None));

    // Opened again, the store finds the same frames through its index.
    machine.restart();
    let all = objects.clone();
    let again = machine.run(move |env| async move {
        let store = open(&env, Options::default().with_index(Index::new(meta, "o/"))).await;
        let mut frames = Vec::new();
        for object in &all {
            frames.push(store.frame(object.id).await.unwrap().unwrap());
        }
        store.close().await;
        frames
    });
    assert_eq!(again, fresh);
}

/// Puts `object`, writes `bytes` over the start of its frame, and reads its frame again.
fn frame_after_rewrite(object: &Object, bytes: Vec<u8>) -> Result<Option<Vec<u8>>, StoreError> {
    let mut machine = Machine::new(2, DiskFaults::default());
    let object = object.clone();
    machine.run(move |env| async move {
        let store = open(&env, Options::default()).await;
        object.put(&store).await.unwrap();
        let fs = env.fs().clone();
        env.blocking(move || {
            let file = fs.open(&segment_path(1), &OpenOptions::read_write())?;
            file.write_all_at(&bytes, segment::HEADER_LEN as u64)
        })
        .await
        .unwrap();
        store.frame(object.id).await
    })
}

#[test]
fn a_frame_that_fails_its_checksum_or_names_another_id_is_refused() {
    let object = Object::new(ObjectType::Content, &text(3, 2_000));
    // The frame the store writes: compressed at its default level.
    let mut written = Vec::new();
    let payload = frame::compress(&object.bytes, 3, usize::MAX).unwrap();
    frame::encode(
        &Frame {
            id: object.id,
            tag: object.ty.tag(),
            codec: Codec::Zstd,
            raw_len: u32::try_from(object.bytes.len()).unwrap(),
            payload: &payload,
        },
        &mut written,
    )
    .unwrap();
    // A byte of the payload flipped: the checksum fails.
    let mut flipped = written.clone();
    flipped[frame::HEADER_LEN + 3] ^= 0x40;
    match frame_after_rewrite(&object, flipped) {
        Err(StoreError::Corrupt { why, .. }) => {
            assert_eq!(why, Corruption::Frame(FrameError::Checksum));
        }
        other => panic!("not refused: {other:?}"),
    }
    // A frame of another object, of the same length, its checksum good.
    let other = Object::new(ObjectType::Content, &text(4, 2_000));
    let mut theirs = Vec::new();
    let mut padded = other.bytes.clone();
    padded.resize(written.len() - frame::HEADER_LEN - frame::TRAILER_LEN, 0);
    frame::encode(
        &Frame {
            id: other.id,
            tag: other.ty.tag(),
            codec: Codec::None,
            raw_len: u32::try_from(padded.len()).unwrap(),
            payload: &padded,
        },
        &mut theirs,
    )
    .unwrap();
    assert_eq!(theirs.len(), written.len());
    match frame_after_rewrite(&object, theirs) {
        Err(StoreError::Corrupt { why, .. }) => assert_eq!(why, Corruption::OtherFrame),
        other => panic!("not refused: {other:?}"),
    }
}

#[test]
fn a_frame_is_not_hashed_by_the_store() {
    // The frame of the object, whole, with other bytes of the same length, its checksum
    // made good: a get refuses it, as its bytes don't hash to the id, while the frame is
    // given as it is, for its reader to check.
    let object = Object::new(ObjectType::Content, &[0x55; 1_000]);
    let mut other_bytes = object.bytes.clone();
    other_bytes[10] = 0;
    let mut forged = Vec::new();
    frame::encode(
        &Frame {
            id: object.id,
            tag: object.ty.tag(),
            codec: Codec::None,
            raw_len: 1_000,
            payload: &other_bytes,
        },
        &mut forged,
    )
    .unwrap();
    let mut machine = Machine::new(3, DiskFaults::default());
    let kept = forged.clone();
    let (got, read) = machine.run(move |env| async move {
        let store = open(&env, Options::default().with_compression(None)).await;
        object.put(&store).await.unwrap();
        let fs = env.fs().clone();
        env.blocking(move || {
            let file = fs.open(&segment_path(1), &OpenOptions::read_write())?;
            file.write_all_at(&kept, segment::HEADER_LEN as u64)
        })
        .await
        .unwrap();
        (store.get(object.id).await, store.frame(object.id).await)
    });
    assert!(
        matches!(
            got,
            Err(StoreError::Corrupt {
                why: Corruption::Hash,
                ..
            })
        ),
        "{got:?}"
    );
    assert_eq!(read.unwrap(), Some(forged));
}
