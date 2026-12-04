//! Identifiers from untrusted text.
//!
//! Parsing text as a `Hash`, a typed identifier or a `ChangeId` must never panic, must
//! accept exactly the documented length and alphabet, and accepted text must format back to
//! itself: an identifier has one text form. An error must point at the first byte that is
//! wrong.

#![no_main]

use libfuzzer_sys::fuzz_target;
use urd_types::Hash;
use urd_types::hash::ParseHashError;
use urd_types::id::{ChangeId, ChangesetId, ParseChangeIdError, TreeId};

fuzz_target!(|bytes: &[u8]| {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return;
    };
    check_hash(text);
    check_change_id(text);
});

fn check_hash(text: &str) {
    let is_digit = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    let valid = text.len() == 2 * Hash::LEN && text.bytes().all(is_digit);
    let parsed = text.parse::<Hash>();
    assert_eq!(parsed.is_ok(), valid, "{text:?}: {parsed:?}");
    match parsed {
        Ok(hash) => {
            assert_eq!(hash.to_string(), text);
            assert_eq!(format!("{hash:?}"), format!("Hash({text})"));
        }
        Err(ParseHashError::WrongLength(len)) => {
            assert!(len == text.len() && len != 2 * Hash::LEN, "{text:?}: {len}");
        }
        Err(ParseHashError::InvalidChar { position }) => {
            assert_eq!(
                text.bytes().position(|b| !is_digit(b)),
                Some(position),
                "{text:?}"
            );
        }
    }

    // A typed identifier has the text form of its hash.
    assert_eq!(text.parse::<ChangesetId>().map(|id| id.hash()), parsed);
    assert_eq!(text.parse::<TreeId>().map(|id| id.hash()), parsed);
}

fn check_change_id(text: &str) {
    let is_letter = |b: u8| (b'k'..=b'z').contains(&b);
    let valid = text.len() == 2 * ChangeId::LEN && text.bytes().all(is_letter);
    let parsed = text.parse::<ChangeId>();
    assert_eq!(parsed.is_ok(), valid, "{text:?}: {parsed:?}");
    match parsed {
        Ok(id) => {
            assert_eq!(id.to_string(), text);
            assert_eq!(format!("{id:?}"), format!("ChangeId({text})"));
        }
        Err(ParseChangeIdError::WrongLength(len)) => {
            assert!(
                len == text.len() && len != 2 * ChangeId::LEN,
                "{text:?}: {len}"
            );
        }
        Err(ParseChangeIdError::InvalidChar { position }) => {
            assert_eq!(
                text.bytes().position(|b| !is_letter(b)),
                Some(position),
                "{text:?}"
            );
        }
    }
}
