//! Specification of `urd_types::frame`: the framing of objects in segments and on the wire.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use urd_types::Hash;
use urd_types::frame::{
    self, Codec, Frame, FrameError, HEADER_LEN, MAGIC, MAX_PAYLOAD_LEN, TRAILER_LEN,
};
use urd_types::object::ObjectType;

fn sample() -> Frame<'static> {
    Frame {
        id: Hash::from_bytes([0xaa; 32]),
        tag: 0x10,
        codec: Codec::None,
        raw_len: 3,
        payload: b"abc",
    }
}

fn encoded(frame: &Frame<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    frame::encode(frame, &mut out).unwrap();
    out
}

/// Recomputes the checksum after the test edited a frame's bytes.
fn reseal(bytes: &mut [u8]) {
    let end = bytes.len() - TRAILER_LEN;
    let crc = crc32c::crc32c(&bytes[..end]);
    bytes[end..].copy_from_slice(&crc.to_le_bytes());
}

#[test]
fn the_checksum_is_crc32c() {
    // The standard check value of CRC-32C (Castagnoli).
    assert_eq!(crc32c::crc32c(b"123456789"), 0xe306_9283);
}

#[test]
fn layout() {
    let bytes = encoded(&sample());
    assert_eq!(HEADER_LEN, 48);
    assert_eq!(TRAILER_LEN, 4);
    assert_eq!(bytes.len(), HEADER_LEN + 3 + TRAILER_LEN);
    assert_eq!(sample().encoded_len(), bytes.len());

    assert_eq!(MAGIC, *b"URD1");
    assert_eq!(bytes[0..4], MAGIC);
    assert_eq!(bytes[4..36], [0xaa; 32], "id");
    assert_eq!(bytes[36], 0x10, "tag");
    assert_eq!(bytes[37], 0, "codec");
    assert_eq!(bytes[38..40], [0, 0], "flags");
    assert_eq!(bytes[40..44], [3, 0, 0, 0], "raw length, little-endian");
    assert_eq!(bytes[44..48], [3, 0, 0, 0], "stored length, little-endian");
    assert_eq!(bytes[48..51], *b"abc", "payload");
    assert_eq!(
        bytes[51..55],
        crc32c::crc32c(&bytes[..51]).to_le_bytes(),
        "checksum of everything before it"
    );
}

#[test]
fn round_trips_and_reports_its_length() {
    let mut bytes = encoded(&sample());
    let zstd = Frame {
        id: Hash::from_bytes([0xbb; 32]),
        tag: 0x20,
        codec: Codec::Zstd,
        raw_len: 1000,
        payload: &[1, 2, 3, 4, 5],
    };
    frame::encode(&zstd, &mut bytes).unwrap();

    let (first, used) = frame::decode(&bytes).unwrap();
    assert_eq!(first, sample());
    assert_eq!(used, sample().encoded_len());
    let (second, rest) = frame::decode(&bytes[used..]).unwrap();
    assert_eq!(second, zstd);
    assert_eq!(used + rest, bytes.len());

    assert_eq!(first.object_type(), Some(ObjectType::Changeset));
    assert_eq!(second.object_type(), Some(ObjectType::Tree));
}

#[test]
fn every_truncation_is_incomplete() {
    let bytes = encoded(&sample());
    for len in 0..bytes.len() {
        let needed = if len < HEADER_LEN {
            HEADER_LEN
        } else {
            bytes.len()
        };
        assert_eq!(
            frame::decode(&bytes[..len]),
            Err(FrameError::Incomplete { needed }),
            "{len} bytes"
        );
    }
}

#[test]
fn every_bit_flip_is_detected() {
    let bytes = encoded(&sample());
    for i in 0..bytes.len() {
        for bit in 0..8 {
            let mut flipped = bytes.clone();
            flipped[i] ^= 1 << bit;
            let result = frame::decode(&flipped);
            assert!(result.is_err(), "byte {i} bit {bit}: {result:?}");
            if i < MAGIC.len() {
                assert_eq!(result, Err(FrameError::BadMagic));
            }
        }
    }
}

#[test]
fn rejects_what_is_not_a_frame() {
    assert_eq!(frame::decode(b"X"), Err(FrameError::BadMagic));
    assert_eq!(frame::decode(b"UX"), Err(FrameError::BadMagic));
    assert_eq!(
        frame::decode(b"UR"),
        Err(FrameError::Incomplete { needed: HEADER_LEN }),
        "the start of a magic may be a torn write"
    );
}

#[test]
fn rejects_lengths_over_the_limit_before_reading_the_payload() {
    let mut header = encoded(&sample())[..HEADER_LEN].to_vec();
    header[44..48].copy_from_slice(&(MAX_PAYLOAD_LEN + 1).to_le_bytes());
    assert_eq!(
        frame::decode(&header),
        Err(FrameError::TooLarge {
            len: u64::from(MAX_PAYLOAD_LEN) + 1
        })
    );

    let big = vec![0; MAX_PAYLOAD_LEN as usize + 1];
    let frame = Frame {
        payload: &big,
        raw_len: MAX_PAYLOAD_LEN + 1,
        ..sample()
    };
    assert_eq!(
        frame::encode(&frame, &mut Vec::new()),
        Err(FrameError::TooLarge {
            len: u64::from(MAX_PAYLOAD_LEN) + 1
        })
    );
}

#[test]
fn rejects_unknown_codecs_and_flags_even_with_a_valid_checksum() {
    let mut bytes = encoded(&sample());
    bytes[37] = 9;
    reseal(&mut bytes);
    assert_eq!(frame::decode(&bytes), Err(FrameError::UnknownCodec(9)));

    let mut bytes = encoded(&sample());
    bytes[38] = 1;
    reseal(&mut bytes);
    assert_eq!(frame::decode(&bytes), Err(FrameError::UnknownFlags(1)));
}

#[test]
fn uncompressed_payloads_have_equal_lengths() {
    let mut bytes = encoded(&sample());
    bytes[40] = 4;
    reseal(&mut bytes);
    assert_eq!(frame::decode(&bytes), Err(FrameError::LengthMismatch));

    let frame = Frame {
        raw_len: 4,
        ..sample()
    };
    assert_eq!(
        frame::encode(&frame, &mut Vec::new()),
        Err(FrameError::LengthMismatch)
    );
}

#[test]
fn unknown_tags_are_framed_like_any_other() {
    // A newer writer may store object types this reader doesn't know: they still frame.
    let frame = Frame {
        tag: 0x7f,
        ..sample()
    };
    let bytes = encoded(&frame);
    let (decoded, _) = frame::decode(&bytes).unwrap();
    assert_eq!(decoded.object_type(), None);
    assert_eq!(decoded.tag, 0x7f);
}
