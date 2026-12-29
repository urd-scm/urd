//! An object's frame as the store holds it: the bytes of its segment, compressed or not,
//! for a server that sends objects as they are stored. A frame read is checked as far as
//! its checksum goes, and must be the frame of the id asked; its bytes are not hashed,
//! which is the reader's part. A segment cut short under the store reads as corrupt.
//!
//! And the other way: an object put with a frame of it, as another store holds it, for a
//! client that keeps what it fetched without compressing it again. A compressed frame of
//! the object that saves bytes, a byte at least, is kept as it came, and what it saves is
//! counted; any other is not, and the object is stored as a put stores it.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::path::Path;

use support::{DIR, Machine, Object, segment_path};
use urd_env::sim::{DiskFaults, SimEnv};
use urd_env::{Env, File, Fs, OpenOptions};
use urd_meta::MemMeta;
use urd_segstore::{Corruption, Index, Options, Put, SegStore, StoreError, segment};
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

/// The frame of `object`, its payload compressed at `level`.
fn compressed(object: &Object, level: i32) -> Vec<u8> {
    let payload = frame::compress(&object.bytes, level, usize::MAX).unwrap();
    framed(
        object.id,
        object.ty.tag(),
        Codec::Zstd,
        &object.bytes,
        &payload,
    )
}

/// A frame of `id` and `tag` whose payload is `payload`, which gives back `raw`.
fn framed(id: Hash, tag: u8, codec: Codec, raw: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    frame::encode(
        &Frame {
            id,
            tag,
            codec,
            raw_len: u32::try_from(raw.len()).unwrap(),
            payload,
        },
        &mut bytes,
    )
    .unwrap();
    bytes
}

#[test]
fn a_compressed_frame_put_with_its_object_is_kept_as_it_came() {
    // At a level the store doesn't use, so that the frames kept are not the store's own.
    let objects = objects();
    let given: Vec<Vec<u8>> = objects
        .iter()
        .map(|object| compressed(object, 19))
        .collect();
    let mut machine = Machine::new(4, DiskFaults::default());
    let meta = MemMeta::new();
    let (all, frames, index) = (objects.clone(), given.clone(), meta.clone());
    let (puts, again, read, got) = machine.run(move |env| async move {
        let store = open(&env, Options::default().with_index(Index::new(index, "o/"))).await;
        let mut puts = Vec::new();
        for (object, frame) in all.iter().zip(&frames) {
            let put = store.put_frame(object.id, object.ty.tag(), &object.bytes, frame.clone());
            puts.push(put.await.unwrap());
        }
        let mut again = Vec::new();
        for (object, frame) in all.iter().zip(&frames) {
            let put = store.put_frame(object.id, object.ty.tag(), &object.bytes, frame.clone());
            again.push(put.await.unwrap());
        }
        let (mut read, mut got) = (Vec::new(), Vec::new());
        for object in &all {
            read.push(store.frame(object.id).await.unwrap().unwrap());
            got.push(store.get(object.id).await.unwrap().unwrap());
        }
        store.close().await;
        (puts, again, read, got)
    });
    // Each object stored once: two of them are the empty content.
    let mut seen = std::collections::BTreeSet::new();
    for (put, object) in puts.iter().zip(&objects) {
        let first = seen.insert(object.id);
        let expected = if first {
            Put::Stored
        } else {
            Put::AlreadyPresent
        };
        assert_eq!(*put, expected, "{puts:?}");
    }
    assert!(
        again.iter().all(|put| *put == Put::AlreadyPresent),
        "{again:?}"
    );
    // Kept as it came if it saves bytes; else the store's own frame, which gives back the
    // object.
    let segment = segment_file(&machine, 1);
    let mut kept = 0;
    for (((frame, object), stored), read) in given.iter().zip(&objects).zip(&got).zip(&read) {
        let saves = frame.len() < object.bytes.len() + frame::HEADER_LEN + frame::TRAILER_LEN;
        if saves {
            assert_eq!(read, frame);
            kept += 1;
        } else {
            assert_ne!(read, frame);
        }
        check_frame(read, object, &segment);
        assert_eq!(*stored, object.stored());
    }
    assert!(kept >= 4 && kept < objects.len(), "{kept} kept");

    // Opened again, the store finds the frames it was given through its index.
    machine.restart();
    let all = objects.clone();
    let reopened = machine.run(move |env| async move {
        let store = open(&env, Options::default().with_index(Index::new(meta, "o/"))).await;
        let mut frames = Vec::new();
        for object in &all {
            frames.push(store.frame(object.id).await.unwrap().unwrap());
        }
        store.close().await;
        frames
    });
    assert_eq!(reopened, read);
}

/// Puts `object` with `frame` into a new store opened with `options`, and gives the
/// answer, the frame the store then holds, and what a get gives.
fn put_with(
    seed: u64,
    options: Options,
    object: &Object,
    frame: Vec<u8>,
) -> (
    Result<Put, StoreError>,
    Option<Vec<u8>>,
    Option<urd_segstore::Stored>,
) {
    let mut machine = Machine::new(seed, DiskFaults::default());
    let object = object.clone();
    machine.run(move |env| async move {
        let store = open(&env, options).await;
        let put = store
            .put_frame(object.id, object.ty.tag(), &object.bytes, frame)
            .await;
        let read = store.frame(object.id).await.unwrap();
        let got = store.get(object.id).await.unwrap();
        store.close().await;
        (put, read, got)
    })
}

#[test]
fn an_uncompressed_frame_is_stored_as_a_put_stores_the_object() {
    let object = Object::new(ObjectType::Content, &text(5, 20_000));
    let plain = object.frame();
    // A store that compresses: the object is compressed, as a put would.
    let (put, read, got) = put_with(5, Options::default(), &object, plain.clone());
    assert_eq!(put.unwrap(), Put::Stored);
    let read = read.unwrap();
    let (decoded, _) = frame::decode(&read).unwrap();
    assert_eq!(decoded.codec, Codec::Zstd);
    assert_eq!(&*decoded.unpack().unwrap(), &object.bytes[..]);
    assert_eq!(got.unwrap(), object.stored());
    // A store that doesn't: the frame, as it is.
    let options = Options::default().with_compression(None);
    let (put, read, _) = put_with(6, options, &object, plain.clone());
    assert_eq!(put.unwrap(), Put::Stored);
    assert_eq!(read.unwrap(), plain);
}

#[test]
fn a_frame_that_is_not_of_the_object_is_not_kept() {
    let object = Object::new(ObjectType::Content, &text(6, 5_000));
    let other = Object::new(ObjectType::Content, &text(7, 5_000));
    let good = compressed(&object, 19);
    let mut flipped = good.clone();
    flipped[frame::HEADER_LEN + 5] ^= 0x10;
    let mut longer = good.clone();
    longer.push(0);
    // The object's id and length, the payload of another object.
    let payload = frame::compress(&other.bytes, 19, usize::MAX).unwrap();
    let forged = framed(
        object.id,
        object.ty.tag(),
        Codec::Zstd,
        &object.bytes,
        &payload,
    );
    // The object's id and payload, under another type.
    let payload = frame::compress(&object.bytes, 19, usize::MAX).unwrap();
    let retyped = framed(
        object.id,
        ObjectType::Chunk.tag(),
        Codec::Zstd,
        &object.bytes,
        &payload,
    );
    let cases = [
        ("another object's frame", compressed(&other, 19)),
        ("a checksum that fails", flipped),
        ("a byte after the frame", longer),
        ("the payload of another object", forged),
        ("another type", retyped),
        ("no bytes", Vec::new()),
        ("bytes that are no frame", b"not a frame at all".to_vec()),
    ];
    for (seed, (case, frame)) in (10..).zip(cases) {
        let (put, read, got) = put_with(seed, Options::default(), &object, frame.clone());
        assert_eq!(put.unwrap(), Put::Stored, "{case}");
        let read = read.unwrap();
        assert_ne!(read, frame, "{case}: kept");
        let (decoded, used) = frame::decode(&read).unwrap();
        assert_eq!(used, read.len(), "{case}");
        assert_eq!(decoded.id, object.id, "{case}");
        assert_eq!(&*decoded.unpack().unwrap(), &object.bytes[..], "{case}");
        assert_eq!(got.unwrap(), object.stored(), "{case}");
    }
}

#[test]
fn a_put_with_a_frame_checks_the_object_as_a_put_does() {
    let object = Object::new(ObjectType::Content, &text(8, 3_000));
    let frame = compressed(&object, 19);
    let mut machine = Machine::new(20, DiskFaults::default());
    let (wrong, unknown, read) = machine.run(move |env| async move {
        let store = open(&env, Options::default()).await;
        let mut other_bytes = object.bytes.clone();
        other_bytes[0] ^= 1;
        let wrong = store
            .put_frame(object.id, object.ty.tag(), &other_bytes, frame.clone())
            .await;
        let unknown = store
            .put_frame(object.id, 0xEE, &object.bytes, frame.clone())
            .await;
        let read = store.frame(object.id).await.unwrap();
        store.close().await;
        (wrong, unknown, read)
    });
    assert!(
        matches!(wrong, Err(StoreError::IdMismatch { .. })),
        "{wrong:?}"
    );
    assert!(
        matches!(unknown, Err(StoreError::UnknownTag(0xEE))),
        "{unknown:?}"
    );
    assert_eq!(read, None);
}

/// The frame of the content whose bytes are `raw` then `run` bytes `byte`, compressed by
/// hand, as zstd reads it: `raw` in a block as it is, the run in a block of one byte said
/// `run` times. Its payload is 13 bytes longer than `raw`: shorter than the content for a
/// run past 13, as long for a run of 13.
fn by_hand(raw: &[u8], byte: u8, run: u8) -> (Object, Vec<u8>) {
    let mut bytes = raw.to_vec();
    bytes.extend(std::iter::repeat_n(byte, usize::from(run)));
    // The magic number; one segment, whose length is said in one byte.
    let mut payload = vec![
        0x28,
        0xb5,
        0x2f,
        0xfd,
        0x20,
        u8::try_from(bytes.len()).unwrap(),
    ];
    // A block as it is, not the last: its length, shifted past the type and the last bit.
    let block = u32::try_from(raw.len()).unwrap() << 3;
    payload.extend_from_slice(&block.to_le_bytes()[..3]);
    payload.extend_from_slice(raw);
    // A block of one byte repeated, the last.
    let block = u32::from(run) << 3 | 1 << 1 | 1;
    payload.extend_from_slice(&block.to_le_bytes()[..3]);
    payload.push(byte);
    let object = Object::new(ObjectType::Content, &bytes);
    let frame = framed(object.id, object.ty.tag(), Codec::Zstd, &bytes, &payload);
    let (decoded, _) = frame::decode(&frame).unwrap();
    assert_eq!(&*decoded.unpack().unwrap(), &bytes[..], "zstd reads it");
    assert_eq!(payload.len(), raw.len() + 13);
    (object, frame)
}

#[test]
fn a_frame_kept_must_save_a_byte() {
    let raw = text(11, 150);
    for (seed, run, kept) in [(40, 14, true), (41, 13, false)] {
        let (object, frame) = by_hand(&raw, b'x', run);
        let (put, read, got) = put_with(seed, Options::default(), &object, frame.clone());
        assert_eq!(put.unwrap(), Put::Stored);
        assert_eq!(read.unwrap() == frame, kept, "a run of {run}");
        assert_eq!(got.unwrap(), object.stored());
    }
}

#[test]
fn what_a_frame_kept_saves_is_counted() {
    let object = Object::new(ObjectType::Content, &text(12, 20_000));
    let frame = compressed(&object, 19);
    let saved = object.bytes.len() + frame::HEADER_LEN + frame::TRAILER_LEN - frame.len();
    let mut machine = Machine::new(42, DiskFaults::default());
    let given = frame.clone();
    let (before, after, read) = machine.run(move |env| async move {
        // A store that compresses nothing of its own.
        let store = open(&env, Options::default().with_compression(None)).await;
        // Its segment started by another object.
        Object::numbered(1, 100).put(&store).await.unwrap();
        let before = store.stats();
        let put = store
            .put_frame(object.id, object.ty.tag(), &object.bytes, given)
            .await;
        assert_eq!(put.unwrap(), Put::Stored);
        let after = store.stats();
        let read = store.frame(object.id).await.unwrap().unwrap();
        store.close().await;
        (before, after, read)
    });
    assert_eq!(read, frame);
    assert_eq!(after.bytes - before.bytes, frame.len() as u64);
    assert_eq!(
        (after.whole - after.bytes) - (before.whole - before.bytes),
        saved as u64
    );
}

#[test]
fn a_segment_cut_short_under_an_open_store_reads_as_corrupt() {
    let objects = [Object::numbered(1, 300), Object::numbered(2, 300)];
    let mut machine = Machine::new(43, DiskFaults::default());
    let (got, read, first) = machine.run(move |env| async move {
        let store = open(&env, Options::default().with_compression(None)).await;
        for object in &objects {
            object.put(&store).await.unwrap();
        }
        // The second frame loses its last bytes.
        let fs = env.fs().clone();
        let len = (segment::HEADER_LEN + 2 * objects[0].frame().len() - 10) as u64;
        env.blocking(move || {
            let file = fs.open(&segment_path(1), &OpenOptions::read_write())?;
            file.set_len(len)?;
            file.sync_data()
        })
        .await
        .unwrap();
        let got = store.get(objects[1].id).await;
        let read = store.frame(objects[1].id).await;
        let first = store.get(objects[0].id).await;
        store.close().await;
        (got, read, first)
    });
    for answer in [got.map(|_| ()), read.map(|_| ())] {
        assert!(
            matches!(
                answer,
                Err(StoreError::Corrupt {
                    why: Corruption::Truncated,
                    ..
                })
            ),
            "{answer:?}"
        );
    }
    assert!(first.unwrap().is_some());
}
