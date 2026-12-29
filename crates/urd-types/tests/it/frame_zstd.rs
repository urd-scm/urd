//! Specification of compressed payloads: `frame::compress` makes the payload of a frame of
//! `Codec::Zstd`, and `Frame::unpack` gives back the object's bytes, bounded by the frame's
//! raw length, from bytes anyone may have written.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::borrow::Cow;

use proptest::collection::vec;
use proptest::prelude::*;
use urd_types::Hash;
use urd_types::frame::{self, Codec, Frame, MAX_PAYLOAD_LEN, PayloadError};

/// The level of the tests: zstd's default.
const LEVEL: i32 = 3;

/// Lines of text, `len` bytes of them: bytes that compress well.
fn text(len: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(len);
    let mut line = 0;
    while bytes.len() < len {
        bytes.extend_from_slice(format!("line {line}: the same words again\n").as_bytes());
        line += 1;
    }
    bytes.truncate(len);
    bytes
}

/// `len` bytes that zstd can't compress.
fn noise(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[0]
        })
        .collect()
}

/// A frame of `codec` whose raw length is `raw_len`, holding `payload`.
fn framed(codec: Codec, raw_len: u32, payload: &[u8]) -> Frame<'_> {
    Frame {
        id: Hash::from_bytes([7; 32]),
        tag: 0x01,
        codec,
        raw_len,
        payload,
    }
}

/// The payload of `bytes` compressed, with no limit.
fn packed(bytes: &[u8]) -> Vec<u8> {
    frame::compress(bytes, LEVEL, usize::MAX).unwrap()
}

fn raw_len(bytes: &[u8]) -> u32 {
    u32::try_from(bytes.len()).unwrap()
}

#[test]
fn an_uncompressed_payload_is_the_object_itself() {
    let frame = framed(Codec::None, 3, b"abc");
    let unpacked = frame.unpack().unwrap();
    assert!(matches!(unpacked, Cow::Borrowed(b"abc")), "{unpacked:?}");
}

#[test]
fn a_compressed_payload_gives_back_the_object() {
    let bytes = text(10_000);
    let payload = packed(&bytes);
    assert!(payload.len() < bytes.len() / 4, "{} bytes", payload.len());
    let frame = framed(Codec::Zstd, raw_len(&bytes), &payload);
    assert_eq!(frame.unpack().unwrap(), bytes);
}

#[test]
fn a_compressed_payload_is_one_zstd_frame_that_records_its_length() {
    let bytes = text(5_000);
    let payload = packed(&bytes);
    assert_eq!(
        payload[..4],
        [0x28, 0xb5, 0x2f, 0xfd],
        "zstd's magic number"
    );
    // Any zstd decoder reads it, with the length it records.
    assert_eq!(
        zstd::bulk::decompress(&payload, bytes.len()).unwrap(),
        bytes
    );
    assert_eq!(
        zstd::zstd_safe::get_frame_content_size(&payload).unwrap(),
        Some(bytes.len() as u64)
    );
}

#[test]
fn compress_gives_nothing_past_its_limit() {
    let bytes = noise(4_000);
    assert_eq!(frame::compress(&bytes, LEVEL, bytes.len() - 1), None);
    let bytes = text(4_000);
    let payload = packed(&bytes);
    assert_eq!(frame::compress(&bytes, LEVEL, payload.len() - 1), None);
    assert_eq!(
        frame::compress(&bytes, LEVEL, payload.len()),
        Some(payload.clone())
    );
    // Nothing at all fits in nothing.
    assert_eq!(frame::compress(b"", LEVEL, 0), None);
}

#[test]
fn higher_levels_save_more_or_as_much() {
    let bytes = text(50_000);
    let fast = packed(&bytes);
    let small = frame::compress(&bytes, 19, usize::MAX).unwrap();
    assert!(
        small.len() <= fast.len(),
        "{} > {}",
        small.len(),
        fast.len()
    );
    let frame = framed(Codec::Zstd, raw_len(&bytes), &small);
    assert_eq!(frame.unpack().unwrap(), bytes);
}

#[test]
fn a_raw_length_above_the_limit_is_refused_before_anything_is_decompressed() {
    let payload = packed(&text(100));
    let frame = framed(Codec::Zstd, MAX_PAYLOAD_LEN + 1, &payload);
    assert_eq!(
        frame.unpack(),
        Err(PayloadError::TooLarge {
            len: u64::from(MAX_PAYLOAD_LEN) + 1
        })
    );
    let frame = framed(Codec::Zstd, u32::MAX, &payload);
    assert_eq!(
        frame.unpack(),
        Err(PayloadError::TooLarge {
            len: u64::from(u32::MAX)
        })
    );
}

#[test]
fn data_that_decompresses_to_more_or_fewer_bytes_than_the_raw_length_is_refused() {
    let bytes = text(1_000);
    let payload = packed(&bytes);
    for raw_len in [0, 1, 999, 1_001, 2_000] {
        let frame = framed(Codec::Zstd, raw_len, &payload);
        assert_eq!(
            frame.unpack(),
            Err(PayloadError::LengthMismatch),
            "raw length {raw_len}"
        );
    }
}

/// A zstd frame of `bytes` that does not record its length.
fn without_its_length(bytes: &[u8]) -> Vec<u8> {
    use zstd::zstd_safe::{CCtx, CParameter};
    let mut context = CCtx::create();
    context
        .set_parameter(CParameter::ContentSizeFlag(false))
        .unwrap();
    let mut out = Vec::with_capacity(zstd::zstd_safe::compress_bound(bytes.len()));
    context.compress2(&mut out, bytes).unwrap();
    assert_eq!(zstd::zstd_safe::get_frame_content_size(&out).unwrap(), None);
    out
}

#[test]
fn data_that_does_not_record_its_length_is_read_only_up_to_the_raw_length() {
    let bytes = text(1_000);
    let payload = without_its_length(&bytes);
    let frame = framed(Codec::Zstd, raw_len(&bytes), &payload);
    assert_eq!(frame.unpack().unwrap(), bytes);
    for raw_len in [0, 1, 999, 1_001] {
        let frame = framed(Codec::Zstd, raw_len, &payload);
        let unpacked = frame.unpack();
        assert!(
            matches!(
                unpacked,
                Err(PayloadError::LengthMismatch | PayloadError::Malformed)
            ),
            "raw length {raw_len}: {unpacked:?}"
        );
    }
}

#[test]
fn zstd_data_cut_short_is_refused() {
    let bytes = text(3_000);
    let payload = packed(&bytes);
    for len in 0..payload.len() {
        let frame = framed(Codec::Zstd, raw_len(&bytes), &payload[..len]);
        let unpacked = frame.unpack();
        assert!(unpacked.is_err(), "{len} bytes: {unpacked:?}");
    }
}

#[test]
fn zstd_data_with_a_byte_changed_never_reads_past_its_raw_length() {
    // A byte changed may still decompress, to other bytes of the same length: a store then
    // finds that they don't hash to the frame's id.
    let bytes = [noise(300), text(3_000)].concat();
    let payload = packed(&bytes);
    let mut changed_bytes = 0;
    for at in 0..payload.len() {
        for bit in 0..8 {
            let mut broken = payload.clone();
            broken[at] ^= 1 << bit;
            let frame = framed(Codec::Zstd, raw_len(&bytes), &broken);
            match frame.unpack() {
                Ok(unpacked) => {
                    assert_eq!(unpacked.len(), bytes.len(), "byte {at} bit {bit}");
                    if unpacked != bytes {
                        changed_bytes += 1;
                    }
                }
                Err(error) => assert!(
                    matches!(
                        error,
                        PayloadError::LengthMismatch | PayloadError::Malformed
                    ),
                    "byte {at} bit {bit}: {error:?}"
                ),
            }
        }
    }
    assert!(changed_bytes > 0, "no change gave other bytes");
}

#[test]
fn a_payload_compressed_with_a_dictionary_is_unsupported() {
    let payload = packed(&text(100));
    let frame = framed(Codec::ZstdDict, 100, &payload);
    assert_eq!(
        frame.unpack(),
        Err(PayloadError::Unsupported(Codec::ZstdDict))
    );
}

#[test]
fn an_empty_object_compresses_and_unpacks() {
    let payload = packed(b"");
    let frame = framed(Codec::Zstd, 0, &payload);
    assert_eq!(frame.unpack().unwrap(), b"".as_slice());
}

#[test]
fn errors_say_what_is_wrong() {
    assert_eq!(
        PayloadError::TooLarge { len: 70_000_000 }.to_string(),
        format!("a raw length of 70000000 bytes, more than the limit of {MAX_PAYLOAD_LEN}")
    );
    assert_eq!(
        PayloadError::Unsupported(Codec::ZstdDict).to_string(),
        "a payload compressed with a dictionary, which this version can't read"
    );
    assert_eq!(
        PayloadError::Malformed.to_string(),
        "the payload is no zstd data this version can decompress"
    );
    assert_eq!(
        PayloadError::LengthMismatch.to_string(),
        "the payload decompresses to more or fewer bytes than the raw length"
    );
}

/// Bytes that compress or don't: text, noise, runs of one byte, or a mix.
fn object() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        (0..20_000_usize).prop_map(text),
        (0..20_000_usize).prop_map(noise),
        (0..20_000_usize, any::<u8>()).prop_map(|(len, byte)| vec![byte; len]),
        vec(any::<u8>(), 0..2_000),
        (0..5_000_usize, 0..5_000_usize).prop_map(|(a, b)| [noise(a), text(b)].concat()),
    ]
}

proptest! {
    #[test]
    fn what_compress_gives_unpacks_to_the_same_bytes(bytes in object(), limit in any::<usize>()) {
        if let Some(payload) = frame::compress(&bytes, LEVEL, limit) {
            prop_assert!(payload.len() <= limit);
            let frame = framed(Codec::Zstd, raw_len(&bytes), &payload);
            prop_assert_eq!(frame.unpack().unwrap(), bytes.as_slice());
            // And as a frame among others, encoded and decoded.
            let mut encoded = Vec::new();
            frame::encode(&frame, &mut encoded).unwrap();
            let (decoded, used) = frame::decode(&encoded).unwrap();
            prop_assert_eq!(used, encoded.len());
            prop_assert_eq!(decoded.unpack().unwrap(), bytes.as_slice());
        }
    }

    #[test]
    fn unpack_never_panics_and_never_gives_another_length(
        payload in vec(any::<u8>(), 0..512),
        raw_len in prop_oneof![0..4_096_u32, any::<u32>()],
    ) {
        // A zstd magic number first, so that the bytes get past it.
        let payload = [[0x28, 0xb5, 0x2f, 0xfd].as_slice(), &payload].concat();
        let frame = framed(Codec::Zstd, raw_len, &payload);
        if let Ok(bytes) = frame.unpack() {
            prop_assert_eq!(bytes.len(), raw_len as usize);
        }
    }
}
