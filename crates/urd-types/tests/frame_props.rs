//! Properties of frames, checked on generated values.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use proptest::collection::vec;
use proptest::prelude::*;
use urd_types::Hash;
use urd_types::frame::{self, Codec, Frame};

fn hash() -> impl Strategy<Value = Hash> {
    any::<[u8; 32]>().prop_map(Hash::from_bytes)
}

/// A valid encoding with one random edit: a byte changed, removed or inserted, or the end
/// cut off.
fn mutate(mut bytes: Vec<u8>, at: prop::sample::Index, byte: u8, edit: u8) -> Vec<u8> {
    let i = at.index(bytes.len());
    match edit % 4 {
        0 => bytes[i] = byte,
        1 => {
            bytes.remove(i);
        }
        2 => bytes.insert(i, byte),
        _ => bytes.truncate(i),
    }
    bytes
}

proptest! {
    #[test]
    fn decoding_random_bytes_never_panics(bytes in vec(any::<u8>(), 0..256)) {
        let _ = frame::decode(&bytes);
    }

    #[test]
    fn frames_round_trip(
        id in hash(),
        tag in any::<u8>(),
        payload in vec(any::<u8>(), 0..512),
        compressed in any::<bool>(),
        raw_len in any::<u32>(),
    ) {
        let (codec, raw_len) = if compressed {
            (Codec::Zstd, raw_len)
        } else {
            (Codec::None, u32::try_from(payload.len()).unwrap())
        };
        let frame = Frame { id, tag, codec, raw_len, payload: &payload };
        let mut bytes = Vec::new();
        frame::encode(&frame, &mut bytes).unwrap();
        prop_assert_eq!(frame::decode(&bytes).unwrap(), (frame, bytes.len()));
    }

    #[test]
    fn damaged_frames_never_decode_to_other_contents(
        payload in vec(any::<u8>(), 0..64),
        at in any::<prop::sample::Index>(),
        byte in any::<u8>(),
        edit in any::<u8>(),
    ) {
        let frame = Frame {
            id: Hash::from_bytes([7; 32]),
            tag: 0x10,
            codec: Codec::None,
            raw_len: u32::try_from(payload.len()).unwrap(),
            payload: &payload,
        };
        let mut bytes = Vec::new();
        frame::encode(&frame, &mut bytes).unwrap();
        let damaged = mutate(bytes.clone(), at, byte, edit);
        if damaged != bytes
            && let Ok((decoded, used)) = frame::decode(&damaged)
        {
            // Only an edit that leaves the frame's own bytes as they were can decode: a byte
            // inserted just before the last one, equal to the one it pushes out.
            prop_assert_eq!(decoded, frame);
            prop_assert_eq!(used, bytes.len());
        }
    }
}
