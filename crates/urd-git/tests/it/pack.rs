//! Specification of `urd_git::pack`: the header of a pack, the header of an entry for each
//! kind and for sizes at the edges of each byte of its length, an entry's bytes compressed
//! with zlib, an entry that is a delta of an object named by its id, the trailer over every
//! byte before it, and an output that fails.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use proptest::collection::vec;
use proptest::prelude::*;
use sha1_checked::{Digest as _, Sha1};
use urd_git::delta::{apply, delta};
use urd_git::oid::{Kind, Oid, oid};
use urd_git::pack::{
    Checksum, Deflater, EntryHeader, HEADER_LEN, Level, PackError, REF_DELTA, TRAILER_LEN, Writer,
    header, type_code,
};

/// The type and the size of an entry's header, read as git reads it: the type in bits 4 to 6
/// of the first byte, the size in its low 4 bits, then 7 bits a byte, least significant
/// first, while the high bit of a byte is set. Gives the type, the size, and the bytes read.
fn read_header(bytes: &[u8]) -> (u8, u64, usize) {
    let mut at = 0;
    let mut byte = bytes[at];
    let kind = (byte >> 4) & 7;
    let mut size = u64::from(byte & 0x0f);
    let mut shift = 4;
    while byte & 0x80 != 0 {
        at += 1;
        byte = bytes[at];
        size |= u64::from(byte & 0x7f) << shift;
        shift += 7;
    }
    (kind, size, at + 1)
}

/// The bytes of `compressed`, a zlib stream, inflated.
fn inflate(compressed: &[u8]) -> Vec<u8> {
    miniz_oxide::inflate::decompress_to_vec_zlib(compressed).unwrap()
}

const KINDS: [Kind; 4] = [Kind::Commit, Kind::Tree, Kind::Blob, Kind::Tag];

#[test]
fn the_header_of_a_pack() {
    assert_eq!(header(0), *b"PACK\0\0\0\x02\0\0\0\0");
    assert_eq!(header(3), *b"PACK\0\0\0\x02\0\0\0\x03");
    assert_eq!(header(0x0102_0304), *b"PACK\0\0\0\x02\x01\x02\x03\x04");
    assert_eq!(header(u32::MAX), *b"PACK\0\0\0\x02\xff\xff\xff\xff");
    assert_eq!(HEADER_LEN, 12);
    assert_eq!(TRAILER_LEN, 20);
}

#[test]
fn the_type_of_each_kind_is_git_s() {
    // Git's `enum object_type`: OBJ_COMMIT 1, OBJ_TREE 2, OBJ_BLOB 3, OBJ_TAG 4.
    assert_eq!(type_code(Kind::Commit), 1);
    assert_eq!(type_code(Kind::Tree), 2);
    assert_eq!(type_code(Kind::Blob), 3);
    assert_eq!(type_code(Kind::Tag), 4);
}

#[test]
fn an_entry_s_header_at_the_edges_of_each_byte() {
    // The type in bits 4 to 6, the low 4 bits of the size, then 7 bits a byte; the high bit
    // says that a byte follows.
    let cases: [(Kind, u64, &[u8]); 14] = [
        (Kind::Commit, 0, &[0x10]),
        (Kind::Tree, 1, &[0x21]),
        (Kind::Blob, 15, &[0x3f]),
        (Kind::Tag, 16, &[0xc0, 0x01]),
        (Kind::Commit, 17, &[0x91, 0x01]),
        (Kind::Tree, (1 << 11) - 1, &[0xaf, 0x7f]),
        (Kind::Blob, 1 << 11, &[0xb0, 0x80, 0x01]),
        (Kind::Tag, (1 << 18) - 1, &[0xcf, 0xff, 0x7f]),
        (Kind::Commit, 1 << 18, &[0x90, 0x80, 0x80, 0x01]),
        (Kind::Tree, (1 << 25) - 1, &[0xaf, 0xff, 0xff, 0x7f]),
        (Kind::Blob, 1 << 25, &[0xb0, 0x80, 0x80, 0x80, 0x01]),
        (Kind::Blob, (1 << 32) - 1, &[0xbf, 0xff, 0xff, 0xff, 0x7f]),
        (Kind::Blob, 1 << 32, &[0xb0, 0x80, 0x80, 0x80, 0x80, 0x01]),
        (
            Kind::Blob,
            u64::MAX,
            &[0xbf, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x0f],
        ),
    ];
    for (kind, size, expected) in cases {
        let header = EntryHeader::new(kind, size);
        assert_eq!(header.as_bytes(), expected, "{kind} of {size} bytes");
        assert_eq!(
            read_header(expected),
            (type_code(kind), size, expected.len())
        );
    }
    // Each edge: the last size of n bytes, and the first of n + 1.
    for bytes in 1..10_u32 {
        let first_beyond = 1_u64 << (4 + 7 * (bytes - 1));
        for kind in KINDS {
            assert_eq!(
                EntryHeader::new(kind, first_beyond - 1).as_bytes().len(),
                bytes as usize,
                "{kind} of {} bytes",
                first_beyond - 1
            );
            assert_eq!(
                EntryHeader::new(kind, first_beyond).as_bytes().len(),
                bytes as usize + 1,
                "{kind} of {first_beyond} bytes"
            );
        }
    }
}

proptest! {
    #[test]
    fn an_entry_s_header_reads_back(kind in 0..4_usize, size in any::<u64>()) {
        let kind = KINDS[kind];
        let header = EntryHeader::new(kind, size);
        let bytes = header.as_bytes();
        prop_assert_eq!(read_header(bytes), (type_code(kind), size, bytes.len()));
        // The last byte, and only it, has its high bit clear.
        for (at, byte) in bytes.iter().enumerate() {
            prop_assert_eq!(byte & 0x80 == 0, at + 1 == bytes.len());
        }
    }

    #[test]
    fn an_entry_is_its_header_then_its_bytes_in_zlib(
        kind in 0..4_usize,
        bytes in vec(any::<u8>(), 0..5000),
        level in 0..=9_u8,
    ) {
        let kind = KINDS[kind];
        let mut deflater = Deflater::new(Level::new(level).unwrap());
        let mut out = Vec::new();
        let written = deflater.entry(kind, &bytes, &mut out).unwrap();
        prop_assert_eq!(written, out.len() as u64);
        let (code, size, len) = read_header(&out);
        prop_assert_eq!(code, type_code(kind));
        prop_assert_eq!(size, bytes.len() as u64);
        // zlib: the first two bytes say the method, and the check of the first byte.
        prop_assert_eq!(out[len] & 0x0f, 8);
        prop_assert_eq!((u16::from(out[len]) << 8 | u16::from(out[len + 1])) % 31, 0);
        prop_assert_eq!(inflate(&out[len..]), bytes.clone());
        // The deflater is used again for the next entry, as it was the first time.
        let mut again = Vec::new();
        deflater.entry(kind, &bytes, &mut again).unwrap();
        prop_assert_eq!(again, out);
    }
}

#[test]
fn repetitive_bytes_are_compressed() {
    let bytes = b"the same line again\n".repeat(1000);
    let mut out = Vec::new();
    Deflater::new(Level::FAST)
        .entry(Kind::Blob, &bytes, &mut out)
        .unwrap();
    assert!(out.len() < bytes.len() / 10, "{} bytes", out.len());
    let mut stored = Vec::new();
    Deflater::new(Level::new(0).unwrap())
        .entry(Kind::Blob, &bytes, &mut stored)
        .unwrap();
    assert!(stored.len() > bytes.len(), "level 0 stores the bytes");
    assert_eq!(inflate(&stored[3..]), bytes);
}

#[test]
fn levels_are_those_of_zlib() {
    for level in 0..=9 {
        assert_eq!(Level::new(level).map(Level::get), Some(level));
    }
    assert!(Level::new(10).is_none());
    assert_eq!(Level::FAST, Level::new(1).unwrap());
    assert_eq!(Level::DEFAULT, Level::new(6).unwrap());
}

#[test]
fn a_pack_is_its_header_its_entries_and_its_trailer() {
    let objects: [(Kind, &[u8]); 4] = [
        (Kind::Blob, b"hello\n"),
        (Kind::Tree, b""),
        (Kind::Blob, &[0; 3000]),
        (Kind::Tag, b"object 0123\n"),
    ];
    let mut writer = Writer::new(Vec::new(), 4, Level::DEFAULT).unwrap();
    for (kind, bytes) in objects {
        writer.object(kind, bytes).unwrap();
    }
    let (pack, trailer) = writer.finish().unwrap();
    assert_eq!(&pack[..HEADER_LEN], &header(4));
    let body = &pack[..pack.len() - TRAILER_LEN];
    let expected: [u8; 20] = Sha1::digest(body).into();
    assert_eq!(trailer, expected);
    assert_eq!(&pack[pack.len() - TRAILER_LEN..], &expected);
    // The entries, one after the other, each the entry the deflater writes.
    let mut deflater = Deflater::new(Level::DEFAULT);
    let mut entries = Vec::new();
    for (kind, bytes) in objects {
        deflater.entry(kind, bytes, &mut entries).unwrap();
    }
    assert_eq!(&body[HEADER_LEN..], entries.as_slice());
}

#[test]
fn a_delta_entry_is_its_header_the_base_s_id_and_the_delta_compressed() {
    // Git's OBJ_REF_DELTA.
    assert_eq!(REF_DELTA, 7);
    let base = b"the same line again\n".repeat(100);
    let mut target = base.clone();
    target.extend_from_slice(b"and one more\n");
    let made = delta(&base, &target, usize::MAX).unwrap();
    let base_id = oid(Kind::Blob, &base).unwrap();
    let mut deflater = Deflater::new(Level::DEFAULT);
    let mut entry = Vec::new();
    let written = deflater.ref_delta(base_id, &made, &mut entry).unwrap();
    assert_eq!(written, entry.len() as u64);
    // The size in the header is the delta's, not the object's.
    let (kind, size, at) = read_header(&entry);
    assert_eq!((kind, size), (REF_DELTA, made.len() as u64));
    assert_eq!(EntryHeader::ref_delta(size).as_bytes(), &entry[..at]);
    assert_eq!(
        Oid::from_sha1(entry[at..at + 20].try_into().unwrap()),
        base_id
    );
    let back = inflate(&entry[at + 20..]);
    assert_eq!(apply(&base, &back).unwrap(), target);
    // A pack written whole holds it the same.
    let mut writer = Writer::new(Vec::new(), 2, Level::DEFAULT).unwrap();
    writer.object(Kind::Blob, &base).unwrap();
    writer.ref_delta(base_id, &made).unwrap();
    let (pack, _) = writer.finish().unwrap();
    assert!(
        pack.windows(entry.len())
            .any(|window| window == entry.as_slice())
    );
}

#[test]
fn a_pack_holds_as_many_entries_as_its_header_says() {
    let mut writer = Writer::new(Vec::new(), 2, Level::FAST).unwrap();
    writer.object(Kind::Blob, b"one").unwrap();
    match writer.finish() {
        Err(PackError::Count {
            expected: 2,
            written: 1,
        }) => {}
        other => panic!("{other:?}"),
    }
    let mut writer = Writer::new(Vec::new(), 1, Level::FAST).unwrap();
    writer.object(Kind::Blob, b"one").unwrap();
    match writer.object(Kind::Blob, b"two") {
        Err(PackError::Count {
            expected: 1,
            written: 2,
        }) => {}
        other => panic!("{other:?}"),
    }
    let (pack, _) = Writer::new(Vec::new(), 0, Level::FAST)
        .unwrap()
        .finish()
        .unwrap();
    assert_eq!(pack.len(), HEADER_LEN + TRAILER_LEN);
}

/// An output that takes `left` bytes more, then fails.
struct Full {
    left: usize,
}

impl std::io::Write for Full {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.left == 0 {
            return Err(std::io::Error::other("the disk is full"));
        }
        let taken = bytes.len().min(self.left);
        self.left -= taken;
        Ok(taken)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn an_output_that_fails_is_said_and_is_the_error_s_source() {
    let mut writer = Writer::new(Full { left: HEADER_LEN }, 1, Level::FAST).unwrap();
    let error = writer.object(Kind::Blob, b"one").unwrap_err();
    assert!(matches!(error, PackError::Io(_)), "{error:?}");
    assert!(error.to_string().contains("the disk is full"), "{error}");
    let source = std::error::Error::source(&error)
        .and_then(|source| source.downcast_ref::<std::io::Error>())
        .unwrap();
    assert_eq!(source.to_string(), "the disk is full");
    // A pack that would not hold what its header says has no source but itself.
    let count = PackError::Count {
        expected: 1,
        written: 2,
    };
    assert!(std::error::Error::source(&count).is_none());
}

#[test]
fn the_checksum_is_the_sha1_of_the_bytes_given_in_any_pieces() {
    let bytes: Vec<u8> = (0..10_000_u32).map(|n| (n % 251) as u8).collect();
    let expected: [u8; 20] = Sha1::digest(&bytes).into();
    let mut whole = Checksum::new();
    whole.update(&bytes);
    assert_eq!(whole.finish().unwrap(), expected);
    let mut pieces = Checksum::new();
    for piece in bytes.chunks(77) {
        pieces.update(piece);
    }
    assert_eq!(pieces.finish().unwrap(), expected);
}
