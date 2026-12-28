//! The requests a syntax worker reads, from untrusted bytes.
//!
//! `urd_syntax::sandbox::protocol::decode_request` is what a worker reads before it merges:
//! it must never panic, whatever the bytes. A body it takes is one request exactly: it
//! encodes back to the same bytes, and holds no version longer than
//! `MAX_INPUT` nor limits past it. Reading a frame of the bytes takes a length up to
//! `MAX_REQUEST`, never more, and never allocates past what the length says. Decoding is
//! deterministic.
//!
//! The input is a body; it is also read as a frame, its first 4 bytes the length.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_syntax::sandbox::protocol::{
    MAX_INPUT, MAX_REQUEST, Request, decode_request, encode_request, read_frame,
};

fuzz_target!(|input: &[u8]| {
    let parsed = decode_request(input);
    assert_eq!(decode_request(input), parsed, "decoding is deterministic");
    if let Ok(request) = &parsed {
        let frame = encode_request(request);
        assert_eq!(&frame[4..], input, "a request encodes back to its bytes");
        assert_eq!(frame[..4], u32::try_from(input.len()).unwrap().to_le_bytes());
        assert!(input.len() <= MAX_REQUEST);
        match request {
            Request::Merge(merge) => {
                assert!(merge.limits.max_bytes <= MAX_INPUT);
                for version in [merge.base, merge.ours, merge.theirs] {
                    assert!(version.len() <= MAX_INPUT);
                }
            }
            _ => unreachable!("the fuzz build has no request that tests the sandbox"),
        }
    }
    match read_frame(&mut &input[..], MAX_REQUEST) {
        Ok(Some(body)) => {
            assert!(body.len() <= MAX_REQUEST);
            assert_eq!(&input[..4], u32::try_from(body.len()).unwrap().to_le_bytes());
            assert_eq!(&input[4..4 + body.len()], &body[..]);
        }
        Ok(None) => assert!(input.is_empty()),
        Err(_) => {}
    }
});
