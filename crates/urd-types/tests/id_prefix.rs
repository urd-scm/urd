//! Specification of `urd_types::id::IdPrefix`: the start of an id's text.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use proptest::prelude::*;
use urd_types::Hash;
use urd_types::id::{IdPrefix, ParseIdPrefixError};

/// A hash from its bytes.
fn hash(bytes: [u8; 32]) -> Hash {
    Hash::from_bytes(bytes)
}

/// The hash one above `hash`, read as a number of 256 bits; `None` past the largest.
fn next(hash: Hash) -> Option<Hash> {
    let mut bytes = *hash.as_bytes();
    for byte in bytes.iter_mut().rev() {
        let (sum, carry) = byte.overflowing_add(1);
        *byte = sum;
        if !carry {
            return Some(Hash::from_bytes(bytes));
        }
    }
    None
}

/// The hash one below `hash`; `None` below zero.
fn previous(hash: Hash) -> Option<Hash> {
    let mut bytes = *hash.as_bytes();
    for byte in bytes.iter_mut().rev() {
        let (difference, borrow) = byte.overflowing_sub(1);
        *byte = difference;
        if !borrow {
            return Some(Hash::from_bytes(bytes));
        }
    }
    None
}

#[test]
fn a_prefix_is_one_to_sixty_four_hex_digits_of_either_case() {
    for text in ["0", "a", "F", "abc", "ABCdef01", &"f".repeat(64)] {
        let prefix: IdPrefix = text.parse().unwrap();
        assert_eq!(prefix.to_string(), text.to_lowercase());
        assert_eq!(prefix.digits(), text.len());
    }
}

#[test]
fn what_is_not_a_prefix_says_why() {
    assert_eq!("".parse::<IdPrefix>(), Err(ParseIdPrefixError::Empty));
    assert_eq!(
        "0".repeat(65).parse::<IdPrefix>(),
        Err(ParseIdPrefixError::TooLong(65))
    );
    assert_eq!(
        "abg".parse::<IdPrefix>(),
        Err(ParseIdPrefixError::InvalidChar { position: 2 })
    );
    assert_eq!(
        "-1".parse::<IdPrefix>(),
        Err(ParseIdPrefixError::InvalidChar { position: 0 })
    );
    // Positions are bytes, as for a whole hash.
    assert_eq!(
        "é0".parse::<IdPrefix>(),
        Err(ParseIdPrefixError::InvalidChar { position: 0 })
    );
    // The length is checked before the characters.
    assert_eq!(
        "x".repeat(65).parse::<IdPrefix>(),
        Err(ParseIdPrefixError::TooLong(65))
    );
}

#[test]
fn errors_read_as_sentences() {
    assert_eq!(
        ParseIdPrefixError::Empty.to_string(),
        "an id prefix has at least one hex digit"
    );
    assert_eq!(
        ParseIdPrefixError::TooLong(65).to_string(),
        "an id prefix has at most 64 hex digits, got 65 bytes"
    );
    assert_eq!(
        ParseIdPrefixError::InvalidChar { position: 3 }.to_string(),
        "invalid hex digit at byte 3"
    );
}

#[test]
fn debug_names_the_type() {
    let prefix: IdPrefix = "0aB".parse().unwrap();
    assert_eq!(format!("{prefix:?}"), "IdPrefix(0ab)");
}

#[test]
fn an_odd_prefix_ends_in_the_middle_of_a_byte() {
    let prefix: IdPrefix = "abc".parse().unwrap();
    let mut bytes = [0; 32];
    bytes[0] = 0xab;
    bytes[1] = 0xc0;
    assert_eq!(prefix.first(), hash(bytes));
    assert!(prefix.matches(&hash(bytes)));
    bytes[1] = 0xcf;
    bytes[2..].fill(0xff);
    assert_eq!(prefix.last(), hash(bytes));
    assert!(prefix.matches(&hash(bytes)));
    // The half byte after the prefix is free, the one before is not.
    bytes[1] = 0xd0;
    assert!(!prefix.matches(&hash(bytes)));
    bytes[1] = 0xbf;
    assert!(!prefix.matches(&hash(bytes)));
}

#[test]
fn a_whole_hash_is_a_prefix_of_itself_only() {
    let whole = Hash::from_bytes([0x5a; 32]);
    let prefix: IdPrefix = whole.to_string().parse().unwrap();
    assert_eq!(prefix.first(), whole);
    assert_eq!(prefix.last(), whole);
    assert!(prefix.matches(&whole));
    assert!(!prefix.matches(&next(whole).unwrap()));
    assert!(!prefix.matches(&previous(whole).unwrap()));
}

#[test]
fn the_shortest_prefixes_cover_a_sixteenth_of_all_ids() {
    let zero: IdPrefix = "0".parse().unwrap();
    assert_eq!(zero.first(), hash([0; 32]));
    let mut last = [0xff; 32];
    last[0] = 0x0f;
    assert_eq!(zero.last(), hash(last));
    let f: IdPrefix = "f".parse().unwrap();
    assert_eq!(f.last(), hash([0xff; 32]));
}

/// A hash, and a prefix of its text of 1 to 64 digits, in random case, whose last digit
/// is sometimes changed so that it no longer matches.
fn hash_and_prefix() -> impl Strategy<Value = (Hash, String)> {
    (
        any::<[u8; 32]>(),
        1..=64_usize,
        any::<bool>(),
        any::<u64>(),
        0..16_u8,
    )
        .prop_map(|(bytes, len, change, case, digit)| {
            let text = Hash::from_bytes(bytes).to_string();
            let mut prefix: Vec<char> = text[..len].chars().collect();
            if change {
                prefix[len - 1] = char::from_digit(digit.into(), 16).unwrap();
            }
            let prefix = prefix
                .into_iter()
                .enumerate()
                .map(|(i, c)| {
                    if case >> (i % 64) & 1 == 1 {
                        c.to_ascii_uppercase()
                    } else {
                        c
                    }
                })
                .collect();
            (Hash::from_bytes(bytes), prefix)
        })
}

proptest! {
    #[test]
    fn matching_is_the_comparison_of_texts((hash, text) in hash_and_prefix()) {
        let prefix: IdPrefix = text.parse().unwrap();
        let naive = hash.to_string().starts_with(&text.to_lowercase());
        prop_assert_eq!(prefix.matches(&hash), naive);
    }

    #[test]
    fn the_range_is_exactly_the_ids_that_match((hash, text) in hash_and_prefix()) {
        let prefix: IdPrefix = text.parse().unwrap();
        let (first, last) = (prefix.first(), prefix.last());
        prop_assert!(prefix.matches(&first));
        prop_assert!(prefix.matches(&last));
        prop_assert!(first <= last);
        prop_assert_eq!(prefix.matches(&hash), first <= hash && hash <= last);
        if let Some(below) = previous(first) {
            prop_assert!(!prefix.matches(&below));
        }
        if let Some(above) = next(last) {
            prop_assert!(!prefix.matches(&above));
        }
    }

    #[test]
    fn a_prefix_prints_and_parses_back((_hash, text) in hash_and_prefix()) {
        let prefix: IdPrefix = text.parse().unwrap();
        let printed = prefix.to_string();
        prop_assert_eq!(&printed, &text.to_lowercase());
        prop_assert_eq!(printed.parse::<IdPrefix>().unwrap(), prefix);
    }

    #[test]
    fn prefixes_are_equal_when_their_texts_are((_a, x) in hash_and_prefix(), (_b, y) in hash_and_prefix()) {
        let (p, q): (IdPrefix, IdPrefix) = (x.parse().unwrap(), y.parse().unwrap());
        prop_assert_eq!(p == q, x.to_lowercase() == y.to_lowercase());
    }
}
