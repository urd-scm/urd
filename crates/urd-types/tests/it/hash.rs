//! Specification of `urd_types::hash`.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::str::FromStr;

use urd_types::hash::ParseHashError;
use urd_types::{Domain, Hash};

const ALL_DOMAINS: [Domain; 5] = [
    Domain::Content,
    Domain::Chunk,
    Domain::Changeset,
    Domain::Tree,
    Domain::Patch,
];

/// Frozen values. If one of these changes, every identifier of that kind changes: that is a
/// format break, never a refactoring.
const GOLDEN: [(Domain, &[u8], &str); 10] = [
    // Plain BLAKE3: these two are the official BLAKE3 test vectors.
    (
        Domain::Content,
        b"",
        "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
    ),
    (
        Domain::Content,
        b"abc",
        "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85",
    ),
    (
        Domain::Chunk,
        b"",
        "ae1e8ab942413a0e4d55631a366861f77f7edef2834516027bfa9cb6ec025da0",
    ),
    (
        Domain::Chunk,
        b"abc",
        "2197ca48da7cd2e88413c60f31e936e8539122121a02ae6c083543d1410a835b",
    ),
    (
        Domain::Changeset,
        b"",
        "d0fe20afe8a9dbe8bf1f89bbd61be1dda288f452c4fcc96adc3598482f59e99b",
    ),
    (
        Domain::Changeset,
        b"abc",
        "0e46f6379528653522bb6f800bdfb8f9e9a5cfcbd44fb6c7c4ff0a3301b4ba9b",
    ),
    (
        Domain::Tree,
        b"",
        "6f3074c0cf1649863be075d4c7e6a7a179cf5d7546ff4e5e7a4b2d0aa9b7891d",
    ),
    (
        Domain::Tree,
        b"abc",
        "011c0324dc17912650b81991a44faac5f6dce03fd66bca2a56968d94aa1b4a9f",
    ),
    (
        Domain::Patch,
        b"",
        "7990ffb7936fa2c60762e0e9586f46d2d51c5d820aaa299a290c2b7c2f3f9bb3",
    ),
    (
        Domain::Patch,
        b"abc",
        "ed1a45705add1855bcf06bafac28957b039bcf5161604e90296165d44b8bd914",
    ),
];

const ABC: &str = "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85";

#[test]
fn golden_values() {
    for (domain, input, hex) in GOLDEN {
        assert_eq!(
            Hash::of(domain, input).to_string(),
            hex,
            "{domain:?} of {input:?}"
        );
    }
}

#[test]
fn hashing_is_deterministic() {
    for domain in ALL_DOMAINS {
        assert_eq!(
            Hash::of(domain, b"same bytes"),
            Hash::of(domain, b"same bytes")
        );
    }
}

#[test]
fn domains_never_collide() {
    for input in [&b""[..], b"abc", b"urd"] {
        for (i, a) in ALL_DOMAINS.iter().enumerate() {
            for b in &ALL_DOMAINS[i + 1..] {
                assert_ne!(
                    Hash::of(*a, input),
                    Hash::of(*b, input),
                    "{a:?} vs {b:?} on {input:?}"
                );
            }
        }
    }
}

#[test]
fn display_is_64_lowercase_hex_chars() {
    let text = Hash::of(Domain::Tree, b"anything").to_string();
    assert_eq!(text.len(), 64);
    assert!(
        text.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "{text}"
    );
}

#[test]
fn display_puts_the_first_byte_first() {
    let mut bytes = [0u8; 32];
    bytes[0] = 0xab;
    bytes[31] = 0x01;
    let text = Hash::from_bytes(bytes).to_string();
    assert!(text.starts_with("ab00"), "{text}");
    assert!(text.ends_with("0001"), "{text}");
}

#[test]
fn debug_wraps_the_hex() {
    let hash = Hash::of(Domain::Content, b"abc");
    assert_eq!(format!("{hash:?}"), format!("Hash({ABC})"));
}

#[test]
fn parse_round_trips() {
    for domain in ALL_DOMAINS {
        let hash = Hash::of(domain, b"round trip");
        assert_eq!(Hash::from_str(&hash.to_string()), Ok(hash));
    }
}

#[test]
fn parse_accepts_all_hex_digits() {
    let text = "0123456789abcdef".repeat(4);
    let hash = Hash::from_str(&text).unwrap();
    assert_eq!(
        hash.as_bytes()[..8],
        [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]
    );
}

#[test]
fn parse_rejects_wrong_lengths() {
    assert_eq!(Hash::from_str(""), Err(ParseHashError::WrongLength(0)));
    assert_eq!(
        Hash::from_str(&ABC[..63]),
        Err(ParseHashError::WrongLength(63))
    );
    assert_eq!(
        Hash::from_str(&format!("{ABC}0")),
        Err(ParseHashError::WrongLength(65))
    );
}

#[test]
fn parse_rejects_uppercase() {
    let upper = ABC.to_uppercase();
    // ABC starts with "6437b": the first letter, now 'B', is at index 4.
    assert_eq!(
        Hash::from_str(&upper),
        Err(ParseHashError::InvalidChar { position: 4 })
    );
}

#[test]
fn parse_rejects_non_hex() {
    let mut text = ABC.to_owned();
    text.replace_range(10..11, "g");
    assert_eq!(
        Hash::from_str(&text),
        Err(ParseHashError::InvalidChar { position: 10 })
    );
}

#[test]
fn length_is_counted_in_bytes_not_chars() {
    // 63 chars but 64 bytes: 'é' is two bytes in UTF-8. Must be rejected, never panic.
    let text = format!("{}é", &ABC[..62]);
    assert_eq!(text.len(), 64);
    assert_eq!(
        Hash::from_str(&text),
        Err(ParseHashError::InvalidChar { position: 62 })
    );

    // 64 chars but 65 bytes.
    let text = format!("{}é", &ABC[..63]);
    assert_eq!(Hash::from_str(&text), Err(ParseHashError::WrongLength(65)));
}

#[test]
fn a_hash_is_blake3_in_its_domain_at_every_length() {
    // Lengths around a block (64 bytes) and a chunk (1,024 bytes), and past a node's limit.
    let lengths = [
        0, 1, 63, 64, 65, 127, 128, 1_023, 1_024, 1_025, 2_048, 2_049, 4_097, 65_537,
    ];
    let domains = [
        Domain::Content,
        Domain::Chunk,
        Domain::Changeset,
        Domain::Tree,
        Domain::Patch,
        Domain::TreeShard,
        Domain::FileChangeList,
        Domain::Conflict,
    ];
    for len in lengths {
        let input: Vec<u8> = (0..len)
            .map(|i| u8::try_from(i * 7 % 251).unwrap())
            .collect();
        for domain in domains {
            let expected = match domain.context() {
                Some(context) => blake3::derive_key(context, &input),
                None => *blake3::hash(&input).as_bytes(),
            };
            assert_eq!(
                Hash::of(domain, &input),
                Hash::from_bytes(expected),
                "{domain:?}, {len} bytes"
            );
        }
    }
}
