//! The answers and the hello of a syntax worker, from untrusted bytes.
//!
//! A worker that a crafted file took over writes whatever it likes: what the pool reads of
//! it, `decode_hello` and `decode_reply` of `urd_syntax::sandbox::protocol`, must never
//! panic. A body either takes is one frame exactly, and encodes back to the same bytes; a
//! clean merge is at most `MAX_CLEAN` bytes. Decoding is deterministic.
//!
//! The input is a body, read both as an answer and as a hello.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_syntax::sandbox::protocol::{
    MAX_ANSWER, MAX_CLEAN, MAX_HELLO, Reply, decode_hello, decode_reply, encode_hello,
    encode_reply,
};

fuzz_target!(|input: &[u8]| {
    let reply = decode_reply(input);
    assert_eq!(decode_reply(input), reply, "decoding is deterministic");
    if let Ok(reply) = &reply {
        assert_eq!(&encode_reply(reply)[4..], input, "an answer encodes back to its bytes");
        assert!(input.len() <= MAX_ANSWER);
        if let Reply::Clean(merged) = reply {
            assert!(merged.len() <= MAX_CLEAN);
        }
    }
    let hello = decode_hello(input);
    assert_eq!(decode_hello(input), hello, "decoding is deterministic");
    if let Ok(hello) = hello {
        assert_eq!(&encode_hello(hello)[4..], input, "a hello encodes back to its bytes");
        assert!(input.len() <= MAX_HELLO);
    }
});
