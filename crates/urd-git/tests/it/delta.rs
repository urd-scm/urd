//! Deltas, as git's packs hold them: what [`delta`] writes, [`apply`] makes the target of
//! again, from the base, whatever the two hold; a small change of a large object makes a
//! small delta; the instructions are git's, to the byte; and what is not a delta of a base
//! is refused.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use proptest::prelude::*;
use urd_git::delta::{DeltaError, apply, delta};

/// Lines of text, each different, as a file of source holds them.
fn text(lines: usize) -> Vec<u8> {
    (0..lines)
        .flat_map(|n| format!("line {n}: the quick brown fox jumps over {}\n", n * 7).into_bytes())
        .collect()
}

/// `target` made again of `base` through the delta [`delta`] writes, which must be under
/// `limit` bytes.
fn round_trip(base: &[u8], target: &[u8]) -> Vec<u8> {
    let made = delta(base, target, usize::MAX).unwrap();
    assert_eq!(apply(base, &made).unwrap(), target);
    made
}

#[test]
fn the_same_bytes_are_one_copy() {
    let base = b"abcdefghijklmnopqrstuvwxyz0123456789".to_vec();
    // The sizes, then a copy from offset 0 (no byte of offset) of 36 bytes (one byte of
    // size): `1001 0000`, then 36.
    assert_eq!(round_trip(&base, &base), [36, 36, 0x90, 36]);
}

#[test]
fn bytes_that_are_not_in_the_base_are_inserted_127_at_most_at_a_time() {
    let target: Vec<u8> = (0..300_u32)
        .map(|n| u8::try_from(n % 251).unwrap())
        .collect();
    let made = round_trip(b"", &target);
    // The sizes: 0, then 300 in two bytes; then 127, 127 and 46 bytes inserted.
    assert_eq!(&made[..3], &[0, 0xac, 0x02]);
    assert_eq!(made[3], 127);
    assert_eq!(made[3 + 128], 127);
    assert_eq!(made[3 + 256], 46);
    assert_eq!(made.len(), 3 + 300 + 3);
    assert_eq!(round_trip(&target, b""), [0xac, 0x02, 0]);
}

/// Bytes that never repeat a block of 16: a generator of numbers, one byte of each.
fn noise(len: usize) -> Vec<u8> {
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    (0..len)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            state.to_be_bytes()[0]
        })
        .collect()
}

/// The length of the sizes at the start of `made`: two numbers, 7 bits a byte.
fn sizes_len(made: &[u8]) -> usize {
    let first = made.iter().position(|b| b & 0x80 == 0).unwrap() + 1;
    first + made[first..].iter().position(|b| b & 0x80 == 0).unwrap() + 1
}

#[test]
fn a_copy_names_only_the_bytes_of_its_offset_and_size_that_are_not_zero() {
    let base = noise(512);
    let made = round_trip(&base, &base[256..]);
    // The sizes 512 and 256, then one copy from 0x0100 of 0x0100 bytes: of each, only the
    // second byte is not zero, so `1010 0010` (the second byte of the offset, the second of
    // the size), 0x01, 0x01.
    assert_eq!(made, [0x80, 0x04, 0x80, 0x02, 0xa2, 0x01, 0x01]);
}

#[test]
fn a_copy_longer_than_64_kib_is_cut_in_copies_of_64_kib() {
    let base = text(5000);
    assert!(base.len() > 3 * 0x10000);
    let made = round_trip(&base, &base);
    let at = sizes_len(&made);
    // A copy of 0x10000 bytes writes no byte of its size: from offset 0, `1000 0000`; then
    // from 0x10000, `1000 0100` and the third byte of the offset, 1; and so on.
    assert_eq!(&made[at..at + 3], &[0x80, 0x84, 0x01]);
    let copies = base.len().div_ceil(0x10000);
    assert!(made.len() <= at + 4 * copies, "{} bytes", made.len());
}

#[test]
fn a_line_changed_in_a_large_text_makes_a_small_delta() {
    let base = text(10_000);
    let mut target = base.clone();
    let at = target.len() / 2;
    target.splice(at..at + 10, b"something else entirely".iter().copied());
    let made = round_trip(&base, &target);
    assert!(made.len() < 64, "{} bytes", made.len());
    // Lines moved about are copied too.
    let mut moved = base[base.len() / 3..].to_vec();
    moved.extend_from_slice(&base[..base.len() / 3]);
    let made = round_trip(&base, &moved);
    assert!(made.len() < 64, "{} bytes", made.len());
}

#[test]
fn a_delta_that_would_not_be_under_the_limit_is_not_made() {
    let base = text(100);
    let other: Vec<u8> = text(100).iter().map(|b| b ^ 0x55).collect();
    assert_eq!(delta(&base, &other, other.len()), None);
    let made = delta(&base, &base, usize::MAX).unwrap();
    assert_eq!(delta(&base, &base, made.len()), None);
    assert_eq!(delta(&base, &base, made.len() + 1), Some(made));
}

#[test]
fn what_is_not_a_delta_of_the_base_is_refused() {
    let base = b"abcdefghijklmnopqrstuvwxyz0123456789".to_vec();
    let made = delta(&base, &base, usize::MAX).unwrap();
    // Another size of the base.
    assert_eq!(apply(&base[1..], &made), Err(DeltaError::BaseSize));
    // A copy past the end of the base.
    assert_eq!(apply(&base, &[36, 37, 0x90, 37]), Err(DeltaError::Copy));
    // Bytes made that are not the size it says: more, or fewer.
    assert_eq!(
        apply(&base, &[36, 35, 0x90, 36]),
        Err(DeltaError::TargetSize)
    );
    assert_eq!(
        apply(&base, &[36, 37, 0x90, 36]),
        Err(DeltaError::TargetSize)
    );
    // The instruction 0, which git reserves.
    assert_eq!(apply(&base, &[36, 0, 0]), Err(DeltaError::Reserved));
    // Cut short: in the sizes, in an instruction, in the bytes inserted.
    assert_eq!(apply(&base, &[0x80]), Err(DeltaError::Truncated));
    assert_eq!(apply(&base, &[36, 36, 0x90]), Err(DeltaError::Truncated));
    assert_eq!(apply(&base, &[36, 3, 3, b'a']), Err(DeltaError::Truncated));
}

/// A target made of `base` by edits: bytes removed, inserted and changed at places drawn.
fn edited() -> impl Strategy<Value = (Vec<u8>, Vec<u8>)> {
    (
        prop::collection::vec(any::<u8>(), 0..4096),
        prop::collection::vec(
            (
                any::<prop::sample::Index>(),
                0..64_usize,
                prop::collection::vec(any::<u8>(), 0..64),
            ),
            0..8,
        ),
        any::<bool>(),
    )
        .prop_map(|(seed, edits, repeat)| {
            // Repeated, the base has blocks found many times over.
            let base = if repeat { seed.repeat(3) } else { seed };
            let mut target = base.clone();
            for (at, removed, inserted) in edits {
                let at = if target.is_empty() {
                    0
                } else {
                    at.index(target.len())
                };
                let end = (at + removed).min(target.len());
                target.splice(at..end, inserted);
            }
            (base, target)
        })
}

proptest! {
    #[test]
    fn any_target_is_made_again_of_its_base((base, target) in edited()) {
        let made = delta(&base, &target, usize::MAX).unwrap();
        prop_assert_eq!(apply(&base, &made).unwrap(), target.clone());
        // Never much more than the target itself: a byte for each 127 inserted, and the
        // sizes.
        prop_assert!(made.len() <= target.len() + target.len() / 127 + 21);
    }

    #[test]
    fn any_two_byte_strings((base, target) in (prop::collection::vec(any::<u8>(), 0..512), prop::collection::vec(any::<u8>(), 0..512))) {
        let made = delta(&base, &target, usize::MAX).unwrap();
        prop_assert_eq!(apply(&base, &made).unwrap(), target);
    }
}
