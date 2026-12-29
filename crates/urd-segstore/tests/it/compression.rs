//! Objects stored compressed: a put writes a frame of zstd when that saves an eighth of its
//! bytes, a get gives back the object, an opening counts such frames only once they
//! decompress to bytes that hash to their id, and the stats give the bytes stored and the
//! bytes they hold.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::path::Path;

use proptest::prelude::*;
use support::{DIR, Machine, Object, segment_bytes, segment_path, write_file};
use urd_env::sim::{DiskFaults, SimEnv};
use urd_env::{Env, File, Fs, OpenOptions};
use urd_meta::MemMeta;
use urd_segstore::{
    Corruption, Index, IndexOpen, Options, Rebuild, Recovery, SegStore, Stats, StoreError, scan,
    segment,
};
use urd_types::Hash;
use urd_types::frame::{self, Codec, Frame, MAX_PAYLOAD_LEN, PayloadError};
use urd_types::object::ObjectType;

/// The prefix of the index's keys.
const PREFIX: &[u8] = b"objects/";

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

/// `len` bytes that don't compress.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    Object::numbered(seed, len).bytes
}

/// The objects most tests put: of every type, of lengths from none to 1 MiB, that
/// compress well, not at all, or about by an eighth.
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
    let mut seed = 0;
    // The last two are compressed in the blocking pool.
    for len in [0, 1, 10, 60, 100, 1_000, 10_000, 100_000, 200_000, 1 << 20] {
        for bytes in [
            text(seed, len),
            noise(seed, len),
            // Noise and text, each half: near the threshold.
            [
                noise(seed, len.saturating_sub(len / 8 + 1)),
                text(seed, len / 8 + 1),
            ]
            .concat(),
            [noise(seed, len - len / 6), text(seed, len / 6)].concat(),
        ] {
            let ty = types[usize::try_from(seed).unwrap() % types.len()];
            let object = Object::new(ty, &bytes[..len.min(bytes.len())]);
            if !objects.contains(&object) {
                objects.push(object);
            }
            seed += 1;
        }
    }
    objects
}

/// Whether a put stores `bytes` compressed at `level`: if that saves at least an eighth.
fn worth(bytes: &[u8], level: i32) -> Option<Vec<u8>> {
    frame::compress(bytes, level, bytes.len() - bytes.len().div_ceil(8))
}

/// A frame as it lies in a segment.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OnDisk {
    segment: u64,
    offset: u64,
    id: Hash,
    tag: u8,
    codec: Codec,
    raw_len: u32,
    payload: Vec<u8>,
}

impl OnDisk {
    fn len(&self) -> u64 {
        (frame::HEADER_LEN + frame::TRAILER_LEN + self.payload.len()) as u64
    }

    /// What its frame saves against the object stored whole.
    fn saved(&self) -> u64 {
        u64::from(self.raw_len) + (frame::HEADER_LEN + frame::TRAILER_LEN) as u64 - self.len()
    }
}

/// Every frame of every segment of the store on `machine`, in order, which must all decode.
fn on_disk(machine: &Machine) -> (Vec<OnDisk>, u64) {
    let mut frames = Vec::new();
    let mut bytes_total = 0;
    for number in 1.. {
        let Some(bytes) = machine.file(&segment_path(number)) else {
            break;
        };
        bytes_total += bytes.len() as u64;
        let mut at = segment::HEADER_LEN;
        while at < bytes.len() {
            let (found, used) = frame::decode(&bytes[at..]).unwrap();
            frames.push(OnDisk {
                segment: number,
                offset: at as u64,
                id: found.id,
                tag: found.tag,
                codec: found.codec,
                raw_len: found.raw_len,
                payload: found.payload.to_vec(),
            });
            at += used;
        }
    }
    (frames, bytes_total)
}

/// The stats that `frames` and the segments' `bytes` call for.
fn expected_stats(frames: &[OnDisk], bytes: u64, objects: u64, segments: u64) -> Stats {
    Stats {
        objects,
        segments,
        bytes,
        whole: bytes + frames.iter().map(OnDisk::saved).sum::<u64>(),
    }
}

/// Checks that every object of `objects` has one frame on disk, compressed at `level` if and
/// only if that saves an eighth, or whole without a level, and that the id is the hash of
/// its bytes whole.
fn check_frames(frames: &[OnDisk], objects: &[Object], level: Option<i32>) {
    check_frames_by_type(frames, objects, |_| level);
}

/// Checks that every object of `objects` has one frame on disk, compressed at the level
/// `level_of` gives its type if and only if that saves an eighth, or whole where it gives
/// none, and that the id is the hash of its bytes whole.
fn check_frames_by_type(
    frames: &[OnDisk],
    objects: &[Object],
    level_of: impl Fn(ObjectType) -> Option<i32>,
) {
    assert_eq!(frames.len(), objects.len());
    for object in objects {
        let frame = frames.iter().find(|frame| frame.id == object.id).unwrap();
        assert_eq!(frame.tag, object.ty.tag());
        assert_eq!(frame.raw_len as usize, object.bytes.len());
        let level = level_of(object.ty);
        if let Some(payload) = level.and_then(|level| worth(&object.bytes, level)) {
            assert_eq!(frame.codec, Codec::Zstd, "{} bytes", object.bytes.len());
            assert_eq!(frame.payload, payload);
        } else {
            assert_eq!(frame.codec, Codec::None, "{} bytes", object.bytes.len());
            assert_eq!(frame.payload, object.bytes);
        }
    }
}

async fn open(env: &SimEnv, options: Options) -> (SegStore<SimEnv>, Recovery) {
    SegStore::open(env.clone(), Path::new(DIR), options)
        .await
        .unwrap()
}

fn indexed(meta: &MemMeta) -> Options {
    Options::default().with_index(Index::new(meta.clone(), PREFIX))
}

async fn check_all(store: &SegStore<SimEnv>, objects: &[Object]) {
    for object in objects {
        assert_eq!(
            store.get(object.id).await.unwrap(),
            Some(object.stored()),
            "{} bytes",
            object.bytes.len()
        );
        assert!(store.contains(object.id).await.unwrap());
    }
}

#[test]
fn the_default_level_is_zstds_own_default() {
    assert_eq!(
        Options::default().compression(),
        Some(Options::DEFAULT_ZSTD_LEVEL)
    );
    assert_eq!(Options::DEFAULT_ZSTD_LEVEL, 3);
    assert_eq!(
        Options::default().with_compression(None).compression(),
        None
    );
}

#[test]
fn a_put_compresses_an_object_when_that_saves_an_eighth_of_its_bytes() {
    let objects = objects();
    let mut machine = Machine::new(1, DiskFaults::default());
    let all = objects.clone();
    let stats = machine.run(move |env| async move {
        let (store, _) = open(&env, Options::default()).await;
        for object in &all {
            object.put(&store).await.unwrap();
        }
        check_all(&store, &all).await;
        let stats = store.stats();
        store.close().await;
        stats
    });
    let (frames, bytes) = on_disk(&machine);
    check_frames(&frames, &objects, Some(Options::DEFAULT_ZSTD_LEVEL));
    let compressed = frames.iter().filter(|f| f.codec == Codec::Zstd).count();
    let whole = frames.iter().filter(|f| f.codec == Codec::None).count();
    assert!(compressed >= 5 && whole >= 5, "{compressed} and {whole}");
    let objects = objects.len() as u64;
    assert_eq!(stats, expected_stats(&frames, bytes, objects, 1));
    // The text of 100,000 bytes alone saves most of itself.
    assert!(stats.whole > stats.bytes + 90_000, "{stats:?}");
}

#[test]
fn an_object_that_saves_one_byte_less_than_an_eighth_is_stored_whole() {
    // A short run of zeros compresses to a few bytes, whatever its length. Find the
    // shortest whose saving is an eighth of its length rounded down, short of the eighth
    // rounded up: its frame must be whole. One zero more saves an eighth rounded up.
    let saved = |len: usize| {
        let payload = frame::compress(&vec![0; len], Options::DEFAULT_ZSTD_LEVEL, usize::MAX);
        len.saturating_sub(payload.unwrap().len())
    };
    let len = (9..200)
        .find(|&len| len % 8 != 0 && saved(len) == len / 8)
        .unwrap();
    assert!(saved(len + 1) >= (len + 1).div_ceil(8), "{len} zeros");
    let short = Object::new(ObjectType::Content, &vec![0; len]);
    let enough = Object::new(ObjectType::Content, &vec![0; len + 1]);
    let mut machine = Machine::new(10, DiskFaults::default());
    let all = vec![short.clone(), enough.clone()];
    machine.run(move |env| async move {
        let (store, _) = open(&env, Options::default()).await;
        for object in &all {
            object.put(&store).await.unwrap();
        }
        check_all(&store, &all).await;
        store.close().await;
    });
    let (frames, _) = on_disk(&machine);
    let codec = |object: &Object| frames.iter().find(|f| f.id == object.id).unwrap().codec;
    assert_eq!(codec(&short), Codec::None);
    assert_eq!(codec(&enough), Codec::Zstd);
}

#[test]
fn a_put_compresses_at_the_level_of_its_options() {
    let objects = objects();
    for level in [1, 19, -5] {
        let mut machine = Machine::new(2, DiskFaults::default());
        let all = objects.clone();
        machine.run(move |env| async move {
            let options = Options::default().with_compression(Some(level));
            let (store, _) = open(&env, options).await;
            for object in &all {
                object.put(&store).await.unwrap();
            }
            check_all(&store, &all).await;
            store.close().await;
        });
        let (frames, _) = on_disk(&machine);
        check_frames(&frames, &objects, Some(level));
    }
}

/// Every type of object.
const TYPES: [ObjectType; 6] = [
    ObjectType::Content,
    ObjectType::Chunk,
    ObjectType::Changeset,
    ObjectType::FileChangeList,
    ObjectType::Tree,
    ObjectType::TreeShard,
];

/// The levels of a store whose types differ: tree nodes at zstd's fastest positive level,
/// shards at a negative one, chunks whole, lists of file changes at a slow level, and the
/// rest at the default.
fn level_by_type(ty: ObjectType) -> Option<i32> {
    match ty {
        ObjectType::Tree => Some(1),
        ObjectType::TreeShard => Some(-5),
        ObjectType::Chunk => None,
        ObjectType::FileChangeList => Some(19),
        _ => Some(Options::DEFAULT_ZSTD_LEVEL),
    }
}

/// The options that give each type the level of [`level_by_type`].
fn by_type(options: Options) -> Options {
    options
        .with_compression_of(ObjectType::Tree, Some(1))
        .with_compression_of(ObjectType::TreeShard, Some(-5))
        .with_compression_of(ObjectType::Chunk, None)
        .with_compression_of(ObjectType::FileChangeList, Some(19))
}

#[test]
fn a_type_without_a_level_of_its_own_is_compressed_at_the_default_level() {
    for ty in TYPES {
        assert_eq!(
            Options::default().compression_of(ty),
            Some(Options::DEFAULT_ZSTD_LEVEL)
        );
        assert_eq!(
            Options::default().with_compression(None).compression_of(ty),
            None
        );
        assert_eq!(
            by_type(Options::default()).compression_of(ty),
            level_by_type(ty)
        );
    }
    // The default level changes the types without a level of their own, and only them,
    // whichever is given first.
    let options = Options::default().with_compression_of(ObjectType::Tree, Some(1));
    for options in [
        options.clone().with_compression(Some(7)),
        Options::default()
            .with_compression(Some(7))
            .with_compression_of(ObjectType::Tree, Some(1)),
    ] {
        assert_eq!(options.compression(), Some(7));
        assert_eq!(options.compression_of(ObjectType::Tree), Some(1));
        assert_eq!(options.compression_of(ObjectType::TreeShard), Some(7));
        assert_eq!(options.compression_of(ObjectType::Content), Some(7));
    }
    // One type compressed in a store that stores the others whole, and one stored whole in
    // a store that compresses the others.
    let options = Options::default()
        .with_compression(None)
        .with_compression_of(ObjectType::Tree, Some(1));
    assert_eq!(options.compression_of(ObjectType::Tree), Some(1));
    assert_eq!(options.compression_of(ObjectType::Content), None);
    let options = Options::default().with_compression_of(ObjectType::Content, None);
    assert_eq!(options.compression_of(ObjectType::Content), None);
    assert_eq!(options.compression_of(ObjectType::Tree), Some(3));
    // The last level given for a type is its level.
    let options = options.with_compression_of(ObjectType::Content, Some(5));
    assert_eq!(options.compression_of(ObjectType::Content), Some(5));
}

#[test]
fn a_put_compresses_each_type_at_the_level_of_its_type() {
    let objects = objects();
    // The levels differ enough to tell apart: for each type with a level of its own, some
    // object compressed at it is not what the default level gives.
    for ty in TYPES {
        let level = level_by_type(ty);
        if level == Some(Options::DEFAULT_ZSTD_LEVEL) {
            continue;
        }
        let differs = objects
            .iter()
            .filter(|object| object.ty == ty)
            .any(|object| {
                level.and_then(|level| worth(&object.bytes, level))
                    != worth(&object.bytes, Options::DEFAULT_ZSTD_LEVEL)
            });
        assert!(
            differs,
            "{ty:?}: no object tells its level from the default"
        );
    }
    let mut machine = Machine::new(11, DiskFaults::default());
    let all = objects.clone();
    let stats = machine.run(move |env| async move {
        let (store, _) = open(&env, by_type(Options::default())).await;
        for object in &all {
            object.put(&store).await.unwrap();
        }
        check_all(&store, &all).await;
        let stats = store.stats();
        store.close().await;
        stats
    });
    let (frames, bytes) = on_disk(&machine);
    check_frames_by_type(&frames, &objects, level_by_type);
    assert_eq!(
        stats,
        expected_stats(&frames, bytes, objects.len() as u64, 1)
    );
}

#[test]
fn a_store_written_at_a_level_per_type_reads_every_object_however_it_is_opened() {
    let objects = objects();
    let meta = MemMeta::new();
    let mut machine = Machine::new(12, DiskFaults::default());
    let (all, index) = (objects.clone(), meta.clone());
    let first = machine.run(move |env| async move {
        let options = by_type(indexed(&index).with_segment_size(64 << 10));
        let (store, _) = open(&env, options).await;
        for object in &all {
            object.put(&store).await.unwrap();
        }
        let stats = store.stats();
        store.close().await;
        stats
    });
    let (frames, bytes) = on_disk(&machine);
    check_frames_by_type(&frames, &objects, level_by_type);
    let segments = frames.last().unwrap().segment;
    assert!(segments > 2, "{segments} segments");
    assert_eq!(
        first,
        expected_stats(&frames, bytes, objects.len() as u64, segments)
    );
    // Opened with the default options, whose one level is not the level of any of them.
    for how in [
        How::Indexed,
        How::Reading,
        How::Unindexed,
        How::IndexRemoved,
        How::Indexed,
    ] {
        let (stats, _) = reopen(&mut machine, &objects, &meta, how);
        assert_eq!(stats, first, "{how:?}");
    }
}

#[test]
fn a_store_written_at_one_level_reads_the_same_with_a_level_per_type() {
    let objects = objects();
    let (before, after) = objects.split_at(objects.len() / 2);
    let meta = MemMeta::new();
    let mut machine = Machine::new(13, DiskFaults::default());
    // Written as the earlier versions write: every type at the default level.
    let (first, index) = (before.to_vec(), meta.clone());
    machine.run(move |env| async move {
        let (store, _) = open(&env, indexed(&index)).await;
        for object in &first {
            object.put(&store).await.unwrap();
        }
        store.close().await;
    });
    let (frames, _) = on_disk(&machine);
    check_frames(&frames, before, Some(Options::DEFAULT_ZSTD_LEVEL));
    // Opened with a level per type: what is there reads, and is found there; what comes
    // next is written at the level of its type, beside it.
    let (first, second, index) = (before.to_vec(), after.to_vec(), meta.clone());
    machine.run(move |env| async move {
        let (store, _) = open(&env, by_type(indexed(&index))).await;
        check_all(&store, &first).await;
        for object in &first {
            assert_eq!(
                object.put(&store).await.unwrap(),
                urd_segstore::Put::AlreadyPresent
            );
        }
        for object in &second {
            object.put(&store).await.unwrap();
        }
        check_all(&store, &first).await;
        check_all(&store, &second).await;
        store.close().await;
    });
    let (frames, bytes) = on_disk(&machine);
    let (old, new) = frames.split_at(before.len());
    check_frames(old, before, Some(Options::DEFAULT_ZSTD_LEVEL));
    check_frames_by_type(new, after, level_by_type);
    let expected = expected_stats(&frames, bytes, objects.len() as u64, 1);
    for how in [How::Indexed, How::Unindexed, How::IndexRemoved] {
        let (stats, _) = reopen(&mut machine, &objects, &meta, how);
        assert_eq!(stats, expected, "{how:?}");
    }
}

#[test]
fn a_store_without_compression_writes_every_object_whole() {
    let objects = objects();
    let mut machine = Machine::new(3, DiskFaults::default());
    let all = objects.clone();
    let stats = machine.run(move |env| async move {
        let (store, _) = open(&env, Options::default().with_compression(None)).await;
        for object in &all {
            object.put(&store).await.unwrap();
        }
        check_all(&store, &all).await;
        let stats = store.stats();
        store.close().await;
        stats
    });
    let (frames, bytes) = on_disk(&machine);
    check_frames(&frames, &objects, None);
    assert_eq!(stats.whole, stats.bytes);
    assert_eq!(stats.bytes, bytes);
}

/// Opens the store of `machine` as `how` says, checks that it gives every object of
/// `objects`, and returns its stats and its report.
fn reopen(
    machine: &mut Machine,
    objects: &[Object],
    meta: &MemMeta,
    how: How,
) -> (Stats, Recovery) {
    let (all, meta) = (objects.to_vec(), meta.clone());
    machine.run(move |env| async move {
        let options = match how {
            How::Unindexed => Options::default(),
            How::Indexed | How::Reading => indexed(&meta),
            How::IndexRemoved => {
                Index::new(meta.clone(), PREFIX).remove().await.unwrap();
                indexed(&meta)
            }
        };
        let (store, report) = if how == How::Reading {
            SegStore::open_reading(env.clone(), Path::new(DIR), options)
                .await
                .unwrap()
        } else {
            open(&env, options).await
        };
        check_all(&store, &all).await;
        let stats = store.stats();
        store.close().await;
        (stats, report)
    })
}

/// How a test opens a store again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    /// Without an index: every segment is scanned.
    Unindexed,
    /// With its index, as it was left.
    Indexed,
    /// With its index, for reading.
    Reading,
    /// With its index removed first: a rebuild.
    IndexRemoved,
}

#[test]
fn the_stats_agree_after_a_reopen_and_a_rebuild() {
    let objects = objects();
    let meta = MemMeta::new();
    let mut machine = Machine::new(4, DiskFaults::default());
    let (all, index) = (objects.clone(), meta.clone());
    let first = machine.run(move |env| async move {
        let options = indexed(&index).with_segment_size(64 << 10);
        let (store, _) = open(&env, options).await;
        for object in &all {
            object.put(&store).await.unwrap();
        }
        let stats = store.stats();
        store.close().await;
        stats
    });
    let (frames, bytes) = on_disk(&machine);
    let segments = frames.last().unwrap().segment;
    assert!(segments > 2, "{segments} segments");
    assert_eq!(
        first,
        expected_stats(&frames, bytes, objects.len() as u64, segments)
    );
    for how in [
        How::Indexed,
        How::Reading,
        How::Unindexed,
        How::IndexRemoved,
        How::Indexed,
    ] {
        let (stats, report) = reopen(&mut machine, &objects, &meta, how);
        assert_eq!(stats, first, "{how:?}");
        match how {
            How::Indexed | How::Reading => {
                assert!(
                    matches!(report.index, IndexOpen::FromMark { .. }),
                    "{how:?}"
                );
                assert_eq!(report.scanned, 0, "{how:?}");
            }
            How::Unindexed => assert_eq!(report.frames, objects.len() as u64),
            How::IndexRemoved => {
                assert_eq!(report.index, IndexOpen::Rebuild(Rebuild::Missing));
                assert_eq!(report.frames, objects.len() as u64);
            }
        }
    }
}

#[test]
fn the_stats_agree_after_a_crash_with_frames_past_the_mark() {
    let objects = objects();
    let (before, after) = objects.split_at(objects.len() / 2);
    let meta = MemMeta::new();
    let mut machine = Machine::new(5, DiskFaults::default());
    let (first, index) = (before.to_vec(), meta.clone());
    machine.run(move |env| async move {
        let (store, _) = open(&env, indexed(&index)).await;
        for object in &first {
            object.put(&store).await.unwrap();
        }
        store.close().await;
    });
    // The second half is durable, but its entries are never written.
    let (second, index) = (after.to_vec(), meta.clone());
    let lag = machine.run(move |env| async move {
        let (store, _) = open(&env, indexed(&index).with_index_lag(u64::MAX)).await;
        for object in &second {
            object.put(&store).await.unwrap();
        }
        store.stats()
    });
    machine.crash();
    let (frames, bytes) = on_disk(&machine);
    let expected = expected_stats(&frames, bytes, objects.len() as u64, 1);
    assert_eq!(lag, expected);
    let (stats, report) = reopen(&mut machine, &objects, &meta, How::Indexed);
    assert!(report.scanned > 0, "{report:?}");
    assert_eq!(stats, expected);
    // And once the entries of the second half are written, from the mark they wrote.
    let (stats, report) = reopen(&mut machine, &objects, &meta, How::Indexed);
    assert_eq!(report.scanned, 0, "{report:?}");
    assert_eq!(stats, expected);
}

/// A frame of `object` compressed, with any raw length, its checksum good.
fn compressed_frame(object: &Object, raw_len: u32, payload: &[u8]) -> Vec<u8> {
    let frame = Frame {
        id: object.id,
        tag: object.ty.tag(),
        codec: Codec::Zstd,
        raw_len,
        payload,
    };
    let mut out = Vec::new();
    frame::encode(&frame, &mut out).unwrap();
    out
}

/// A payload of `bytes` compressed in which one byte is changed so that it still
/// decompresses, to other bytes of the same length.
fn payload_of_other_bytes(bytes: &[u8]) -> Vec<u8> {
    let payload = frame::compress(bytes, 3, usize::MAX).unwrap();
    let raw_len = u32::try_from(bytes.len()).unwrap();
    for at in (0..payload.len()).rev() {
        let mut changed = payload.clone();
        changed[at] ^= 0x01;
        let frame = Frame {
            id: Hash::from_bytes([0; 32]),
            tag: 1,
            codec: Codec::Zstd,
            raw_len,
            payload: &changed,
        };
        if frame.unpack().is_ok_and(|other| other != bytes) {
            return changed;
        }
    }
    panic!("no byte changes the bytes only");
}

/// An object that compresses, whose compressed payload holds some bytes as they are.
fn sample() -> Object {
    Object::new(
        ObjectType::Content,
        &[noise(1, 200), text(1, 2_000)].concat(),
    )
}

/// Puts `object`, writes `frames` over its frame one after the other, and gets it after
/// each.
fn get_after_rewrites(
    object: &Object,
    frames: Vec<Vec<u8>>,
) -> Vec<Result<Option<urd_segstore::Stored>, StoreError>> {
    let mut machine = Machine::new(6, DiskFaults::default());
    let object = object.clone();
    machine.run(move |env| async move {
        let (store, _) = open(&env, Options::default()).await;
        object.put(&store).await.unwrap();
        let mut got = Vec::new();
        for frame in frames {
            let fs = env.fs().clone();
            env.blocking(move || {
                let file = fs.open(&segment_path(1), &OpenOptions::read_write())?;
                file.write_all_at(&frame, segment::HEADER_LEN as u64)
            })
            .await
            .unwrap();
            got.push(store.get(object.id).await);
        }
        got
    })
}

fn corrupt_because(got: &Result<Option<urd_segstore::Stored>, StoreError>) -> Corruption {
    match got {
        Err(StoreError::Corrupt { why, .. }) => *why,
        other => panic!("not corrupt: {other:?}"),
    }
}

#[test]
fn a_get_refuses_a_compressed_frame_that_does_not_give_back_its_object() {
    let object = sample();
    let payload = worth(&object.bytes, 3).unwrap();
    let raw_len = u32::try_from(object.bytes.len()).unwrap();
    // The same length as the frame written, so that the store reads it whole.
    let mut cut = payload[..payload.len() - 10].to_vec();
    cut.resize(payload.len(), 0);
    let frames = vec![
        compressed_frame(&object, raw_len, &payload),
        compressed_frame(&object, raw_len + 1, &payload),
        compressed_frame(&object, raw_len - 1, &payload),
        compressed_frame(&object, MAX_PAYLOAD_LEN + 1, &payload),
        compressed_frame(&object, raw_len, &cut),
        compressed_frame(&object, raw_len, &payload_of_other_bytes(&object.bytes)),
    ];
    let got = get_after_rewrites(&object, frames);
    assert_eq!(got[0].as_ref().unwrap(), &Some(object.stored()));
    assert_eq!(
        corrupt_because(&got[1]),
        Corruption::Payload(PayloadError::LengthMismatch)
    );
    assert_eq!(
        corrupt_because(&got[2]),
        Corruption::Payload(PayloadError::LengthMismatch)
    );
    assert_eq!(
        corrupt_because(&got[3]),
        Corruption::Payload(PayloadError::TooLarge {
            len: u64::from(MAX_PAYLOAD_LEN) + 1
        })
    );
    assert!(
        matches!(corrupt_because(&got[4]), Corruption::Payload(_)),
        "{:?}",
        got[4]
    );
    assert_eq!(corrupt_because(&got[5]), Corruption::Hash);
}

#[test]
fn a_get_refuses_a_frame_compressed_with_a_dictionary_where_the_index_names_an_object() {
    let object = sample();
    let payload = worth(&object.bytes, 3).unwrap();
    let raw_len = u32::try_from(object.bytes.len()).unwrap();
    let with_dictionary = {
        let frame = Frame {
            id: object.id,
            tag: object.ty.tag(),
            codec: Codec::ZstdDict,
            raw_len,
            payload: &payload,
        };
        let mut out = Vec::new();
        frame::encode(&frame, &mut out).unwrap();
        out
    };
    let got = get_after_rewrites(&object, vec![with_dictionary]);
    assert_eq!(corrupt_because(&got[0]), Corruption::OtherFrame);
}

#[test]
fn an_opening_counts_a_compressed_frame_only_once_it_decompresses_to_its_object() {
    let (good, other) = (sample(), Object::new(ObjectType::Tree, &text(2, 5_000)));
    let payload = worth(&good.bytes, 3).unwrap();
    let raw_len = u32::try_from(good.bytes.len()).unwrap();
    let bad = [
        compressed_frame(&good, raw_len + 1, &payload),
        compressed_frame(&good, raw_len - 1, &payload),
        compressed_frame(&good, MAX_PAYLOAD_LEN + 1, &payload),
        compressed_frame(&good, raw_len, &payload[..payload.len() - 1]),
        compressed_frame(&good, raw_len, &payload_of_other_bytes(&good.bytes)),
    ];
    let other_frame = compressed_frame(&other, 5_000, &worth(&other.bytes, 3).unwrap());
    for (seed, bad) in (0..).zip(bad) {
        // Scanned alone, the frame is damage: never an object, never foreign.
        let found = scan::scan(&bad);
        assert_eq!((found.objects.len(), found.foreign.len()), (0, 0), "{seed}");
        // In a segment, before a good one: damage, and the good one counts.
        let bytes = segment_bytes(1, &[&bad, &other_frame]);
        let mut machine = Machine::new(seed, DiskFaults::default());
        let (good, other) = (good.clone(), other.clone());
        let report = machine.run(move |env| async move {
            write_file(&env, segment_path(1), bytes).await.unwrap();
            let (store, report) = open(&env, Options::default()).await;
            assert_eq!(store.get(good.id).await.unwrap(), None);
            assert_eq!(store.get(other.id).await.unwrap(), Some(other.stored()));
            store.close().await;
            report
        });
        assert_eq!((report.frames, report.foreign), (1, 0), "{seed}");
        assert_eq!(report.damaged.len(), 1, "{seed}");
    }
}

#[test]
fn the_scan_finds_compressed_frames_with_the_length_of_their_object() {
    let (a, b) = (sample(), Object::numbered(7, 300));
    let a_frame = compressed_frame(
        &a,
        u32::try_from(a.bytes.len()).unwrap(),
        &worth(&a.bytes, 3).unwrap(),
    );
    let bytes = [a_frame.clone(), b.frame()].concat();
    let found = scan::scan(&bytes);
    assert_eq!(found.damaged, []);
    assert_eq!(found.foreign, []);
    let found: Vec<(u64, u64, Hash, u32)> = found
        .objects
        .iter()
        .map(|f| (f.offset, f.len, f.id, f.raw_len))
        .collect();
    assert_eq!(
        found,
        [
            (0, a_frame.len() as u64, a.id, 2_200),
            (a_frame.len() as u64, b.frame().len() as u64, b.id, 300)
        ]
    );
}

#[test]
fn objects_compressed_survive_a_crash_and_the_frames_written_before_it_read() {
    // A put is durable whatever its codec: after a power cut, every acknowledged object
    // reads, compressed or not.
    let objects = objects();
    let mut machine = Machine::new(8, DiskFaults::default());
    let all = objects.clone();
    machine.run(move |env| async move {
        let (store, _) = open(&env, Options::default().with_segment_size(32 << 10)).await;
        for object in &all {
            object.put(&store).await.unwrap();
        }
    });
    machine.crash();
    let meta = MemMeta::new();
    let (stats, report) = reopen(&mut machine, &objects, &meta, How::Unindexed);
    assert_eq!(report.damaged, []);
    let (frames, bytes) = on_disk(&machine);
    let segments = frames.last().unwrap().segment;
    assert_eq!(
        stats,
        expected_stats(&frames, bytes, objects.len() as u64, segments)
    );
}

/// An object for the round trips: of any type, of up to 70,000 bytes, that compress well,
/// not at all, or in part.
fn any_object() -> impl Strategy<Value = Object> {
    let types = prop_oneof![
        Just(ObjectType::Content),
        Just(ObjectType::Chunk),
        Just(ObjectType::Changeset),
        Just(ObjectType::FileChangeList),
        Just(ObjectType::Tree),
        Just(ObjectType::TreeShard),
    ];
    let bytes = prop_oneof![
        (any::<u64>(), 0..70_000_usize).prop_map(|(seed, len)| text(seed, len)),
        (any::<u64>(), 0..70_000_usize).prop_map(|(seed, len)| noise(seed, len)),
        (any::<u64>(), 0..5_000_usize, 0..5_000_usize).prop_map(|(seed, a, b)| [
            noise(seed, a),
            text(seed, b)
        ]
        .concat()),
        proptest::collection::vec(any::<u8>(), 0..300),
    ];
    (types, bytes).prop_map(|(ty, bytes)| Object::new(ty, &bytes))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn objects_of_every_type_and_size_read_back_after_a_reopen_and_a_rebuild(
        objects in proptest::collection::vec(any_object(), 1..24),
        level in prop_oneof![Just(None), (-3..12_i32).prop_map(Some)],
    ) {
        let mut unique: Vec<Object> = Vec::new();
        for object in objects {
            if !unique.iter().any(|known| known.id == object.id) {
                unique.push(object);
            }
        }
        let objects = unique;
        let meta = MemMeta::new();
        let mut machine = Machine::new(9, DiskFaults::default());
        let (all, index) = (objects.clone(), meta.clone());
        let first = machine.run(move |env| async move {
            let options = indexed(&index)
                .with_segment_size(48 << 10)
                .with_compression(level);
            let (store, _) = open(&env, options).await;
            for object in &all {
                object.put(&store).await.unwrap();
            }
            check_all(&store, &all).await;
            let stats = store.stats();
            store.close().await;
            stats
        });
        let (frames, bytes) = on_disk(&machine);
        check_frames(&frames, &objects, level);
        let segments = frames.last().map_or(0, |frame| frame.segment);
        prop_assert_eq!(
            first,
            expected_stats(&frames, bytes, objects.len() as u64, segments)
        );
        for how in [How::Indexed, How::Reading, How::Unindexed, How::IndexRemoved] {
            let (stats, _) = reopen(&mut machine, &objects, &meta, how);
            prop_assert_eq!(stats, first, "{:?}", how);
        }
    }
}
