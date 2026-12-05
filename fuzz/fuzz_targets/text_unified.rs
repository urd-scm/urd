//! Unified diffs of untrusted files.
//!
//! `unified` must never panic, and every diff it gives must obey its laws, checked with the
//! same small reader as the property tests of `urd-text` (in its `tests/unified_reader/`):
//! applied to the old file, the diff gives the new one byte for byte; every number of every
//! header is what the hunk's lines say; hunks are in order and apart, with exactly
//! `context` unchanged lines at their ends unless a file starts or ends there; changes at
//! most `2 × context` lines apart share a hunk and others don't; the changes are those of
//! `diff`; `added` and `removed` count the lines; the result is a function of its input.
//!
//! The first byte of the input gives the context: `0xff` gives `u32::MAX`, any other byte
//! its value modulo 8. The rest is the two files, old and new, split at the first pair of
//! NUL bytes. A file may still hold a single NUL.

#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "../../crates/urd-text/tests/unified_reader/mod.rs"]
mod unified_reader;

fuzz_target!(|bytes: &[u8]| {
    let (context, files) = match bytes.split_first() {
        Some((&0xff, rest)) => (u32::MAX, rest),
        Some((&first, rest)) => (u32::from(first % 8), rest),
        None => (urd_text::CONTEXT, bytes),
    };
    let (before, after) = split(files);
    unified_reader::check(before, after, context);
});

/// The bytes before the first pair of NUL bytes, and those after it; all of them and none
/// if there is no such pair.
fn split(bytes: &[u8]) -> (&[u8], &[u8]) {
    match bytes.windows(2).position(|pair| pair == b"\0\0") {
        Some(at) => (&bytes[..at], &bytes[at + 2..]),
        None => (bytes, &[]),
    }
}
