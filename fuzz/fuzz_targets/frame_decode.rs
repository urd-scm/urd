//! One frame from untrusted bytes.
//!
//! `frame::decode` must never panic. A frame it accepts uses at most the input, ignores what
//! follows it, and is exactly what `frame::encode` writes for it. A frame that is cut short,
//! as a write that didn't finish leaves it, must always read as incomplete: never as damaged
//! and never as a valid frame. That is how a store tells a torn tail from corruption. And a
//! damaged frame stays damaged, whatever follows it.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_types::frame::{self, FrameError};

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
});
