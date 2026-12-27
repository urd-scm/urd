//! Requests to the privileged helper, and its responses, from untrusted bytes.
//!
//! `urd_privhelper::protocol::Request::decode` is the helper's whole surface to the bytes
//! a caller sends, as root: it must never panic, whatever the bytes. A body it takes is
//! one request exactly: it encodes back to the same bytes, fits in a frame, and its paths
//! are paths the helper takes (absolute, without NUL, without empty, `.` or `..`
//! components, not too long). The same holds for responses, which the client reads, and
//! the length of a frame is taken from 2 to `MAX_FRAME` bytes, never else. Decoding is
//! deterministic.
//!
//! The input is a body; its first 4 bytes are also read as a frame's length.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_privhelper::protocol::{
    CheckedPath, MAX_FRAME, MAX_PATH, Request, Response, body_len, frame,
};

fuzz_target!(|input: &[u8]| {
    let parsed = Request::decode(input);
    assert_eq!(Request::decode(input), parsed, "decoding is deterministic");
    if let Ok(request) = &parsed {
        assert_eq!(
            request.encode(),
            input,
            "a request encodes back to its bytes"
        );
        assert!(input.len() <= MAX_FRAME);
        let path = match request {
            Request::MountFuse { mountpoint, .. } | Request::MountNfs { mountpoint, .. } => {
                Some(mountpoint)
            }
            Request::Bind { source } => Some(source),
            Request::BackingOpen { .. } | Request::BackingClose { .. } | Request::Unmount => None,
        };
        if let Some(path) = path {
            let bytes = path.as_bytes();
            assert!(bytes.len() <= MAX_PATH && bytes.first() == Some(&b'/'));
            assert!(!bytes.contains(&0));
            assert!(
                path.components()
                    .all(|c| !c.is_empty() && c != b"." && c != b"..")
            );
            assert_eq!(CheckedPath::new(bytes).as_ref(), Ok(path));
        }
        let framed = frame(input);
        assert_eq!(body_len(framed[..4].try_into().unwrap()), Ok(input.len()));
    }
    if let Ok(response) = Response::decode(input) {
        assert_eq!(
            response.encode(),
            input,
            "a response encodes back to its bytes"
        );
    }
    if let Some(header) = input.get(..4) {
        let n = u32::from_le_bytes(header.try_into().unwrap());
        match body_len(header.try_into().unwrap()) {
            Ok(len) => assert!((2..=MAX_FRAME).contains(&len) && u32::try_from(len) == Ok(n)),
            Err(_) => assert!(n < 2 || usize::try_from(n).map_or(true, |n| n > MAX_FRAME)),
        }
    }
});
