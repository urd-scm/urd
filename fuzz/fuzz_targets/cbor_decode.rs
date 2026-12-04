//! Canonical CBOR from untrusted bytes.
//!
//! `cbor::decode` must never panic, and must accept only canonical bytes: whatever it
//! returns encodes back to exactly its input. Two encodings of one value would give one
//! object two identifiers.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_types::cbor;

fuzz_target!(|bytes: &[u8]| {
    let Ok(value) = cbor::decode(bytes) else {
        return;
    };
    let encoded = cbor::encode(&value).expect("a decoded value encodes");
    assert_eq!(
        encoded, bytes,
        "{value:?} decodes from bytes it doesn't encode to"
    );
});
