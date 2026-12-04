//! A segment scanned frame by frame, from untrusted bytes.
//!
//! This is how a store reads a segment file: decode a frame, move past it, repeat until the
//! end of the input or the first error. The scan must never panic, must move forward at
//! every frame, and must never read past the input. Every frame's payload must be the bytes
//! between its own header and trailer, and the frames read must encode back to exactly the
//! bytes they were read from.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_types::frame::{self, FrameError, HEADER_LEN, TRAILER_LEN};

fuzz_target!(|segment: &[u8]| {
    let mut offset = 0;
    let mut encoded = Vec::new();
    while offset < segment.len() {
        let rest = &segment[offset..];
        match frame::decode(rest) {
            Ok((frame, used)) => {
                assert!(
                    (HEADER_LEN + TRAILER_LEN..=rest.len()).contains(&used),
                    "a frame of {used} bytes at {offset}, with {} left",
                    rest.len()
                );
                let inside = &rest[HEADER_LEN..used - TRAILER_LEN];
                assert!(
                    std::ptr::eq(frame.payload, inside),
                    "the payload of the frame at {offset} is not its own bytes"
                );
                frame::encode(&frame, &mut encoded).expect("a decoded frame encodes");
                offset += used;
            }
            // A torn write at the end of the segment.
            Err(FrameError::Incomplete { needed }) => {
                assert!(
                    needed > rest.len(),
                    "{} bytes need only {needed}",
                    rest.len()
                );
                break;
            }
            Err(_) => break,
        }
    }
    assert!(offset <= segment.len());
    assert_eq!(encoded, segment[..offset]);
});
