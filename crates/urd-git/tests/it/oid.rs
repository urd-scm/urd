//! Specification of `urd_git::oid`: the id of an object, its text, and the kinds of objects.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::io::Write as _;

use proptest::collection::vec;
use proptest::prelude::*;
use urd_git::oid::{HashError, Hasher, Kind, Oid, ParseOidError, oid};

fn hex(text: &str) -> Oid {
    text.parse().unwrap()
}

/// The bytes 0 to 255, four times over: 1,024 bytes, sixteen blocks of SHA-1.
fn every_byte_four_times() -> Vec<u8> {
    (0..4).flat_map(|_| 0..=255u8).collect()
}

#[test]
fn the_ids_git_gives() {
    // Each id was computed once with `git hash-object -t <kind> --stdin` (with
    // `--literally` for the commit and the tag, which are not valid objects), git 2.56.
    let cases: [(Kind, &[u8], &str); 7] = [
        (Kind::Blob, b"", "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"),
        (
            Kind::Blob,
            b"hello",
            "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0",
        ),
        (
            Kind::Blob,
            b"hello\n",
            "ce013625030ba8dba906f756967f9e9ca394464a",
        ),
        (
            Kind::Blob,
            b"ab",
            "9ae9e86b7bd6cb1472d9373702d8249973da0832",
        ),
        (Kind::Tree, b"", "4b825dc642cb6eb9a060e54bf8d69288fbee4904"),
        (
            Kind::Commit,
            b"not a commit",
            "ab55e253ace57b9617f1cef0c73dd396c65e6aa1",
        ),
        (
            Kind::Tag,
            b"not a tag",
            "68ff78c5651c4e4e71108d3b97c6930f47d61d1d",
        ),
    ];
    for (kind, bytes, expected) in cases {
        assert_eq!(
            oid(kind, bytes),
            Ok(hex(expected)),
            "{kind} {}",
            bytes.escape_ascii()
        );
    }
    // Sixteen blocks, so the header and the bytes straddle the blocks of SHA-1.
    assert_eq!(
        oid(Kind::Blob, &every_byte_four_times()),
        Ok(hex("c8b49c8cd518e58491924bfc364ff26e01a85009"))
    );
}

#[test]
fn the_same_bytes_of_another_kind_have_another_id() {
    let ids: Vec<Oid> = [Kind::Blob, Kind::Tree, Kind::Commit, Kind::Tag]
        .into_iter()
        .map(|kind| oid(kind, b"x").unwrap())
        .collect();
    for (i, a) in ids.iter().enumerate() {
        for b in &ids[i + 1..] {
            assert_ne!(a, b);
        }
    }
}

#[test]
fn a_hasher_fed_in_pieces_gives_the_id() {
    let bytes = every_byte_four_times();
    let mut hasher = Hasher::new(Kind::Blob, 1024);
    for piece in bytes.chunks(7) {
        hasher.update(piece);
    }
    assert_eq!(
        hasher.finish(),
        Ok(hex("c8b49c8cd518e58491924bfc364ff26e01a85009"))
    );

    // As a writer, so that a file can be copied into it.
    let mut hasher = Hasher::new(Kind::Blob, 5);
    hasher.write_all(b"hel").unwrap();
    hasher.write_all(b"lo").unwrap();
    hasher.flush().unwrap();
    assert_eq!(
        hasher.finish(),
        Ok(hex("b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0"))
    );

    // Nothing at all, for an empty object.
    assert_eq!(
        Hasher::new(Kind::Tree, 0).finish(),
        Ok(hex("4b825dc642cb6eb9a060e54bf8d69288fbee4904"))
    );
}

#[test]
fn a_hasher_refuses_a_length_that_was_not_said() {
    let mut short = Hasher::new(Kind::Blob, 6);
    short.update(b"hello");
    assert_eq!(short.finish(), Err(HashError::Length { said: 6, fed: 5 }));

    let mut long = Hasher::new(Kind::Blob, 4);
    long.update(b"hel");
    long.update(b"lo");
    assert_eq!(long.finish(), Err(HashError::Length { said: 4, fed: 5 }));
}

proptest! {
    #[test]
    fn pieces_give_the_id_of_the_whole(
        bytes in vec(any::<u8>(), 0..300),
        cuts in vec(any::<prop::sample::Index>(), 0..6),
        kind in prop_oneof![Just(Kind::Blob), Just(Kind::Tree), Just(Kind::Commit), Just(Kind::Tag)],
    ) {
        let mut cuts: Vec<usize> = cuts.iter().map(|i| i.index(bytes.len() + 1)).collect();
        cuts.sort_unstable();
        let mut hasher = Hasher::new(kind, bytes.len() as u64);
        let mut from = 0;
        for cut in cuts.into_iter().chain([bytes.len()]) {
            hasher.update(&bytes[from..cut]);
            from = cut;
        }
        prop_assert_eq!(hasher.finish(), Ok(oid(kind, &bytes).unwrap()));
    }

    #[test]
    fn text_of_an_id_reads_back(bytes in any::<[u8; 20]>()) {
        let id = Oid::from_sha1(bytes);
        let text = id.to_string();
        prop_assert_eq!(text.len(), 40);
        prop_assert!(text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        prop_assert_eq!(text.parse::<Oid>(), Ok(id));
        prop_assert_eq!(Oid::from_hex(text.to_ascii_uppercase().as_bytes()), Ok(id));
        prop_assert_eq!(id.as_bytes(), &bytes[..]);
    }

    #[test]
    fn ids_are_ordered_by_their_bytes(a in any::<[u8; 20]>(), b in any::<[u8; 20]>()) {
        prop_assert_eq!(Oid::from_sha1(a).cmp(&Oid::from_sha1(b)), a.cmp(&b));
    }
}

#[test]
fn an_id_is_forty_hex_digits_of_either_case() {
    let lower = "0123456789abcdef0123456789abcdef01234567";
    let mixed = "0123456789ABCDEF0123456789abcdef01234567";
    assert_eq!(hex(lower), hex(mixed));
    assert_eq!(hex(mixed).to_string(), lower);
    assert_eq!(
        format!("{:?}", hex(lower)),
        "Oid(0123456789abcdef0123456789abcdef01234567)"
    );
}

#[test]
fn an_id_refuses_anything_else() {
    // The length first, in bytes, then the first byte that is not a hex digit.
    let cases: [(&[u8], ParseOidError); 8] = [
        (b"", ParseOidError::WrongLength(0)),
        (
            b"0123456789abcdef0123456789abcdef0123456",
            ParseOidError::WrongLength(39),
        ),
        (
            b"0123456789abcdef0123456789abcdef012345678",
            ParseOidError::WrongLength(41),
        ),
        (
            b"0123456789abcdef0123456789abcdef0123456\n",
            ParseOidError::InvalidChar { position: 39 },
        ),
        (
            b"g123456789abcdef0123456789abcdef01234567",
            ParseOidError::InvalidChar { position: 0 },
        ),
        (
            b"0123456789abcdef 123456789abcdef01234567",
            ParseOidError::InvalidChar { position: 16 },
        ),
        (
            b"+123456789abcdef0123456789abcdef01234567",
            ParseOidError::InvalidChar { position: 0 },
        ),
        (
            // Sixty-four digits: the id of a repository of SHA-256 is not one here.
            b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            ParseOidError::WrongLength(64),
        ),
    ];
    for (text, error) in cases {
        assert_eq!(Oid::from_hex(text), Err(error), "{}", text.escape_ascii());
    }
    // Text that is not one byte per character is counted in bytes.
    assert_eq!(
        "é123456789abcdef0123456789abcdef0123456".parse::<Oid>(),
        Err(ParseOidError::InvalidChar { position: 0 })
    );
}

#[test]
fn the_null_id_is_all_zeros() {
    assert!(hex("0000000000000000000000000000000000000000").is_null());
    assert!(!hex("0000000000000000000000000000000000000001").is_null());
}

#[test]
fn kinds_have_the_names_git_writes() {
    let kinds = [
        (Kind::Blob, "blob"),
        (Kind::Tree, "tree"),
        (Kind::Commit, "commit"),
        (Kind::Tag, "tag"),
    ];
    for (kind, name) in kinds {
        assert_eq!(kind.name(), name);
        assert_eq!(kind.to_string(), name);
        assert_eq!(Kind::from_name(name.as_bytes()), Some(kind));
    }
    for other in [
        &b""[..],
        b"Blob",
        b"blob ",
        b" tree",
        b"commits",
        b"ta",
        b"tag\n",
    ] {
        assert_eq!(Kind::from_name(other), None, "{}", other.escape_ascii());
    }
}
