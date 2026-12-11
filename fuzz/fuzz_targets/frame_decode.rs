//! One frame from untrusted bytes.
//!
//! `frame::decode` must never panic. A frame it accepts uses at most the input, ignores what
//! follows it, and is exactly what `frame::encode` writes for it. A frame that is cut short,
//! as a write that didn't finish leaves it, must always read as incomplete: never as damaged
//! and never as a valid frame. That is how a store tells a torn tail from corruption. And a
//! damaged frame stays damaged, whatever follows it.
//!
//! The object's bytes of a frame it accepts, `Frame::unpack`, never panic either, and are
//! never longer or shorter than the frame's raw length: a compressed payload is data anyone
//! may have written. So that the fuzzer reaches the decompressor, and not only the checksum,
//! the input is also read with its checksum made good: whatever bytes follow a header as its
//! payload, a frame of any codec and raw length.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_types::frame::{self, Codec, Frame, FrameError, HEADER_LEN, PayloadError, TRAILER_LEN};

/// Checks what `frame` holds: its bytes are its raw length long, and an uncompressed
/// payload is the bytes themselves.
fn check_unpack(frame: &Frame<'_>) {
    match frame.unpack() {
        Ok(bytes) => {
            assert_eq!(bytes.len(), frame.raw_len as usize, "{frame:?}");
            if frame.codec == Codec::None {
                assert_eq!(&*bytes, frame.payload);
            }
        }
        Err(PayloadError::Unsupported(codec)) => {
            assert_eq!(codec, frame.codec);
            assert_eq!(codec, Codec::ZstdDict);
        }
        Err(PayloadError::TooLarge { len }) => {
            assert_eq!(len, u64::from(frame.raw_len));
            assert!(len > u64::from(frame::MAX_PAYLOAD_LEN));
        }
        Err(PayloadError::Malformed | PayloadError::LengthMismatch) => {
            assert_ne!(frame.codec, Codec::None, "{frame:?}");
        }
    }
}

/// The input with the stored length it claims cut to what follows the header, and its
/// checksum made good: a frame whose payload is whatever the fuzzer wrote.
fn resealed(bytes: &[u8]) -> Option<Vec<u8>> {
    let header = bytes.get(..HEADER_LEN)?;
    let payload = &bytes[HEADER_LEN..];
    let payload = &payload[..payload.len().min(1 << 16)];
    let mut out = header.to_vec();
    let len = u32::try_from(payload.len()).ok()?;
    out[44..48].copy_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    let crc = crc32c::crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    Some(out)
}

fuzz_target!(|bytes: &[u8]| {
    match frame::decode(bytes) {
        Ok((frame, used)) => {
            assert!(used <= bytes.len(), "used {used} of {} bytes", bytes.len());
            assert_eq!(used, frame.encoded_len());
            assert_eq!(frame::decode(&bytes[..used]), Ok((frame, used)));

            let mut encoded = Vec::new();
            frame::encode(&frame, &mut encoded).expect("a decoded frame encodes");
            assert_eq!(encoded, bytes[..used]);

            for len in 0..used {
                match frame::decode(&bytes[..len]) {
                    Err(FrameError::Incomplete { needed }) => assert!(
                        len < needed && needed <= used,
                        "the first {len} bytes of a frame of {used} need {needed}"
                    ),
                    other => panic!("the first {len} bytes of a frame of {used} give {other:?}"),
                }
            }
            check_unpack(&frame);
        }
        Err(FrameError::Incomplete { needed }) => assert!(
            needed > bytes.len(),
            "{} bytes are incomplete but need only {needed}",
            bytes.len()
        ),
        Err(error) => {
            let longer = [bytes, bytes].concat();
            assert_eq!(
                frame::decode(&longer),
                Err(error),
                "a damaged frame decodes otherwise once followed by more bytes"
            );
        }
    }

    if let Some(sealed) = resealed(bytes)
        && let Ok((frame, used)) = frame::decode(&sealed)
    {
        assert_eq!(used, sealed.len());
        assert_eq!(used, HEADER_LEN + frame.payload.len() + TRAILER_LEN);
        check_unpack(&frame);
    }
});
