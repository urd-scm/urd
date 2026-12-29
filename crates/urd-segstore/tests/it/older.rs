//! A store written by a version that stored every object whole, kept as a fixture: its
//! segments (`fixtures/whole.segments`) and the keys of its index (`fixtures/whole.index`),
//! as that version left them after a clean close. Every later version must open it from its
//! index's mark, and read every object the same.
//!
//! `writes_the_fixture`, ignored, made the fixture; it is kept to show how. A store that
//! compresses nothing still writes the fixture's segments byte for byte.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::path::Path;

use support::{DIR, Machine, Object, segment_path, write_file};
use urd_env::sim::{DiskFaults, SimEnv};
use urd_meta::{KeyRange, MemMeta, MetaBackend, Outcome, Txn, Write};
use urd_segstore::{Index, IndexOpen, Options, Rebuild, Recovery, SegStore};
use urd_types::frame::{self, Codec};
use urd_types::object::ObjectType;

/// The segments of the fixture: for each, its number and its length (`u64`, little-endian),
/// then its bytes.
const SEGMENTS: &[u8] = include_bytes!("../fixtures/whole.segments");

/// The keys of the fixture's index: for each, the length of the key (`u32`, little-endian),
/// the key, the length of the value, the value.
const INDEX: &[u8] = include_bytes!("../fixtures/whole.index");

/// The prefix of the index's keys.
const PREFIX: &[u8] = b"objects/";

/// The size of the fixture's segments: small, so that it holds several.
const SEGMENT_SIZE: u64 = 8 << 10;

/// Lines of text, `len` bytes of them: bytes that compress well.
fn text(seed: usize, len: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(len);
    let mut line = 0;
    while bytes.len() < len {
        bytes.extend_from_slice(format!("line {line} of object {seed}: some text\n").as_bytes());
        line += 1;
    }
    bytes.truncate(len);
    bytes
}

/// The objects of the fixture, in the order they were put: of every type, of several
/// lengths, some that compress well and some that don't.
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
    for (t, &ty) in types.iter().enumerate() {
        for (l, len) in [0, 1, 200, 3000].into_iter().enumerate() {
            let seed = t * 10 + l;
            objects.push(Object::new(ty, &text(seed, len)));
            if len > 0 {
                let numbered = Object::numbered(seed as u64, len);
                objects.push(Object::new(ty, &numbered.bytes));
            }
        }
    }
    objects
}

/// Splits `bytes` into records of a length of `width` bytes, little-endian, then as many
/// bytes.
fn records(mut bytes: &[u8], width: usize) -> Vec<&[u8]> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let mut len = [0; 8];
        len[..width].copy_from_slice(&bytes[..width]);
        let len = usize::try_from(u64::from_le_bytes(len)).unwrap();
        out.push(&bytes[width..width + len]);
        bytes = &bytes[width + len..];
    }
    out
}

/// The segments of the fixture: their numbers and bytes.
fn segments() -> Vec<(u64, Vec<u8>)> {
    let mut out = Vec::new();
    let mut bytes = SEGMENTS;
    while !bytes.is_empty() {
        let number = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        let len = usize::try_from(u64::from_le_bytes(bytes[8..16].try_into().unwrap())).unwrap();
        out.push((number, bytes[16..16 + len].to_vec()));
        bytes = &bytes[16 + len..];
    }
    out
}

/// Writes the fixture's segments to the store's directory.
async fn write_segments(env: &SimEnv) {
    for (number, bytes) in segments() {
        write_file(env, segment_path(number), bytes).await.unwrap();
    }
}

/// A metadata store that holds the fixture's index.
async fn fixture_index() -> MemMeta {
    let meta = MemMeta::new();
    let pairs = records(INDEX, 4);
    let writes = pairs
        .chunks(2)
        .map(|pair| Write::Put(pair[0].to_vec(), pair[1].to_vec()))
        .collect();
    let outcome = meta.txn(Txn::new(Vec::new(), writes)).await.unwrap();
    assert!(matches!(outcome, Outcome::Committed { .. }), "{outcome:?}");
    meta
}

fn indexed(meta: &MemMeta) -> Options {
    Options::default()
        .with_segment_size(SEGMENT_SIZE)
        .with_index(Index::new(meta.clone(), PREFIX))
}

/// Checks that `store` returns every object of the fixture, with its bytes, and counts them.
async fn check(store: &SegStore<SimEnv>) {
    let objects = objects();
    for object in &objects {
        assert_eq!(
            store.get(object.id).await.unwrap(),
            Some(object.stored()),
            "{object:?}"
        );
        assert!(store.contains(object.id).await.unwrap());
    }
    let stats = store.stats();
    assert_eq!(stats.objects, objects.len() as u64);
    assert_eq!(stats.segments, segments().len() as u64);
    let bytes: usize = segments().iter().map(|(_, bytes)| bytes.len()).sum();
    assert_eq!(stats.bytes, bytes as u64);
}

/// Where the fixture's index has its mark: the end of the last segment.
fn end() -> IndexOpen {
    let (number, bytes) = segments().pop().unwrap();
    IndexOpen::FromMark {
        segment: number,
        offset: bytes.len() as u64,
    }
}

#[test]
fn a_store_written_whole_opens_from_its_mark_and_reads_the_same() {
    let mut machine = Machine::new(1, DiskFaults::default());
    let report = machine.run(|env| async move {
        write_segments(&env).await;
        let meta = fixture_index().await;
        let (store, report) = SegStore::open(env.clone(), Path::new(DIR), indexed(&meta))
            .await
            .unwrap();
        check(&store).await;
        store.close().await;
        report
    });
    assert_eq!(report.index, end());
    assert_eq!((report.scanned, report.damaged.len()), (0, 0));
}

#[test]
fn a_store_written_whole_reads_the_same_with_a_level_per_type() {
    let mut machine = Machine::new(6, DiskFaults::default());
    let report = machine.run(|env| async move {
        write_segments(&env).await;
        let meta = fixture_index().await;
        let options = indexed(&meta)
            .with_compression_of(ObjectType::Tree, Some(1))
            .with_compression_of(ObjectType::TreeShard, Some(1))
            .with_compression_of(ObjectType::Content, None);
        let (store, report) = SegStore::open(env.clone(), Path::new(DIR), options)
            .await
            .unwrap();
        check(&store).await;
        store.close().await;
        report
    });
    assert_eq!(report.index, end());
    assert_eq!((report.scanned, report.damaged.len()), (0, 0));
}

#[test]
fn a_store_written_whole_reads_the_same_when_opened_for_reading() {
    let mut machine = Machine::new(2, DiskFaults::default());
    let report = machine.run(|env| async move {
        write_segments(&env).await;
        let meta = fixture_index().await;
        let (store, report) = SegStore::open_reading(env.clone(), Path::new(DIR), indexed(&meta))
            .await
            .unwrap();
        check(&store).await;
        store.close().await;
        report
    });
    assert_eq!(report.index, end());
}

#[test]
fn a_store_written_whole_reads_the_same_when_every_segment_is_scanned() {
    let mut machine = Machine::new(3, DiskFaults::default());
    let reports: Vec<Recovery> = machine.run(|env| async move {
        write_segments(&env).await;
        let mut reports = Vec::new();
        // Without an index, then with one that is missing, which the opening writes.
        let meta = MemMeta::new();
        for options in [
            Options::default().with_segment_size(SEGMENT_SIZE),
            indexed(&meta),
        ] {
            let (store, report) = SegStore::open(env.clone(), Path::new(DIR), options)
                .await
                .unwrap();
            check(&store).await;
            store.close().await;
            reports.push(report);
        }
        reports
    });
    let frames = objects().len() as u64;
    for report in &reports {
        assert_eq!((report.frames, report.foreign), (frames, 0));
        assert_eq!(report.damaged, []);
    }
    assert_eq!(reports[0].index, IndexOpen::Unindexed);
    assert_eq!(reports[1].index, IndexOpen::Rebuild(Rebuild::Missing));
}

/// The segments and the keys of the index of a new store, with its index in memory, into
/// which the fixture's objects were put with `options`, then closed: as the fixture holds
/// them.
fn store_of_the_fixture(options: Options) -> (Vec<u8>, Vec<u8>) {
    let mut machine = Machine::new(1, DiskFaults::default());
    let index = machine.run(|env| async move {
        let meta = MemMeta::new();
        let options = options.with_index(Index::new(meta.clone(), PREFIX));
        let (store, _) = SegStore::open(env.clone(), Path::new(DIR), options)
            .await
            .unwrap();
        for object in objects() {
            object.put(&store).await.unwrap();
        }
        store.close().await;
        meta.scan(KeyRange::prefix(PREFIX), usize::MAX)
            .await
            .unwrap()
            .value
    });
    let mut segments = Vec::new();
    for number in 1.. {
        let Some(bytes) = machine.file(&segment_path(number)) else {
            break;
        };
        segments.extend_from_slice(&number.to_le_bytes());
        segments.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        segments.extend_from_slice(&bytes);
    }
    let mut keys = Vec::new();
    for (key, entry) in index {
        for part in [&key, &entry.value] {
            keys.extend_from_slice(&u32::try_from(part.len()).unwrap().to_le_bytes());
            keys.extend_from_slice(part);
        }
    }
    (segments, keys)
}

/// The options the fixture was made with: those of the version that made it.
fn options_of_the_fixture() -> Options {
    Options::default()
        .with_segment_size(SEGMENT_SIZE)
        .with_compression(None)
}

#[test]
fn a_store_that_compresses_nothing_writes_the_fixtures_segments_byte_for_byte() {
    let (segments, _) = store_of_the_fixture(options_of_the_fixture());
    assert!(
        segments == SEGMENTS,
        "the segments differ from the fixture's"
    );
}

#[test]
fn objects_written_compressed_beside_those_of_the_fixture_read_with_them() {
    let new: Vec<Object> = (0..8)
        .map(|n| Object::new(ObjectType::Content, &text(100 + n, 4_000)))
        .collect();
    let mut machine = Machine::new(4, DiskFaults::default());
    let added = new.clone();
    let meta = machine.run(|env| async move {
        write_segments(&env).await;
        let meta = fixture_index().await;
        let (store, report) = SegStore::open(env.clone(), Path::new(DIR), indexed(&meta))
            .await
            .unwrap();
        assert_eq!(report.index, end());
        for object in &added {
            object.put(&store).await.unwrap();
        }
        store.close().await;
        meta
    });
    // The last segment of the fixture holds frames whole, then frames compressed.
    let (last, before) = segments().pop().unwrap();
    let after = machine.file(&segment_path(last)).unwrap();
    assert!(after.len() > before.len());
    assert_eq!(after[..before.len()], before[..]);
    let mut at = before.len();
    let mut compressed = 0;
    while at < after.len() {
        let (frame, used) = frame::decode(&after[at..]).unwrap();
        assert_eq!(frame.codec, Codec::Zstd);
        compressed += 1;
        at += used;
    }
    assert!(compressed > 0);
    // Read from the mark, with every segment scanned, and with the index made again.
    let all: Vec<Object> = objects().into_iter().chain(new).collect();
    let mut stats = Vec::new();
    for how in 0..3 {
        let (all, meta) = (all.clone(), meta.clone());
        stats.push(machine.run(move |env| async move {
            let options = match how {
                0 => indexed(&meta),
                1 => Options::default().with_segment_size(SEGMENT_SIZE),
                _ => {
                    Index::new(meta.clone(), PREFIX).remove().await.unwrap();
                    indexed(&meta)
                }
            };
            let (store, _) = SegStore::open(env.clone(), Path::new(DIR), options)
                .await
                .unwrap();
            for object in &all {
                assert_eq!(store.get(object.id).await.unwrap(), Some(object.stored()));
            }
            let stats = store.stats();
            store.close().await;
            stats
        }));
    }
    assert!(stats.iter().all(|s| *s == stats[0]), "{stats:?}");
    assert_eq!(stats[0].objects, all.len() as u64);
    assert!(stats[0].whole > stats[0].bytes, "{:?}", stats[0]);
}

#[test]
fn the_stats_of_a_store_written_whole_say_that_nothing_is_compressed() {
    let mut machine = Machine::new(5, DiskFaults::default());
    let stats = machine.run(|env| async move {
        write_segments(&env).await;
        let meta = fixture_index().await;
        let (store, _) = SegStore::open(env.clone(), Path::new(DIR), indexed(&meta))
            .await
            .unwrap();
        let stats = store.stats();
        store.close().await;
        stats
    });
    assert_eq!(stats.whole, stats.bytes);
}

/// Makes the fixture: puts the objects in a new store with its index in memory, closes it,
/// and writes its segments and the keys of its index under `tests/fixtures`.
#[test]
#[ignore = "makes the fixture, once: run by hand"]
#[allow(
    clippy::disallowed_methods,
    reason = "writes the fixture into the source tree"
)]
fn writes_the_fixture() {
    let (segments, keys) = store_of_the_fixture(options_of_the_fixture());
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("whole.segments"), segments).unwrap();
    std::fs::write(dir.join("whole.index"), keys).unwrap();
}
