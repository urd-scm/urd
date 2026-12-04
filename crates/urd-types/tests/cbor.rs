//! Specification of `urd_types::cbor`: known encodings and the inputs that must be rejected.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use urd_types::cbor::{DecodeError, EncodeError, MAX_DEPTH, Value, decode, encode};

/// Parses a hex string, ignoring spaces.
fn hex(s: &str) -> Vec<u8> {
    let s: String = s.split_whitespace().collect();
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// Checks both directions: `value` encodes to `bytes`, and `bytes` decodes to `value`.
fn check(value: &Value, bytes: &str) {
    let bytes = hex(bytes);
    assert_eq!(encode(value).unwrap(), bytes, "encode({value:?})");
    assert_eq!(decode(&bytes).unwrap(), *value, "decode({bytes:02x?})");
}

fn rejects(bytes: &str, error: DecodeError) {
    assert_eq!(decode(&hex(bytes)), Err(error), "decode({bytes})");
}

fn text(s: &str) -> Value {
    Value::Text(s.to_owned())
}

fn array(n: u64) -> Value {
    Value::Array((1..=n).map(Value::Unsigned).collect())
}

/// `[[[...]]]`: `depth` nested empty arrays.
fn nested(depth: usize) -> Value {
    (1..depth).fold(Value::Array(vec![]), |inner, _| Value::Array(vec![inner]))
}

// Encodings from RFC 8949, Appendix A (the subset Urd supports).

#[test]
fn rfc_unsigned_integers() {
    check(&Value::Unsigned(0), "00");
    check(&Value::Unsigned(1), "01");
    check(&Value::Unsigned(10), "0a");
    check(&Value::Unsigned(23), "17");
    check(&Value::Unsigned(24), "18 18");
    check(&Value::Unsigned(25), "18 19");
    check(&Value::Unsigned(100), "18 64");
    check(&Value::Unsigned(1000), "19 03e8");
    check(&Value::Unsigned(1_000_000), "1a 000f4240");
    check(&Value::Unsigned(1_000_000_000_000), "1b 000000e8d4a51000");
    check(&Value::Unsigned(u64::MAX), "1b ffffffffffffffff");
}

#[test]
fn rfc_negative_integers() {
    check(&Value::Negative(0), "20"); // -1
    check(&Value::Negative(9), "29"); // -10
    check(&Value::Negative(99), "38 63"); // -100
    check(&Value::Negative(999), "39 03e7"); // -1000
    check(&Value::Negative(u64::MAX), "3b ffffffffffffffff"); // -2^64
}

#[test]
fn rfc_simple_values() {
    check(&Value::Bool(false), "f4");
    check(&Value::Bool(true), "f5");
}

#[test]
fn rfc_strings() {
    check(&Value::Bytes(vec![]), "40");
    check(&Value::Bytes(vec![1, 2, 3, 4]), "44 01020304");
    check(&text(""), "60");
    check(&text("a"), "61 61");
    check(&text("IETF"), "64 49455446");
    check(&text("\"\\"), "62 225c");
    check(&text("\u{fc}"), "62 c3bc");
    check(&text("\u{6c34}"), "63 e6b0b4");
    check(&text("\u{10151}"), "64 f0908591");
}

#[test]
fn rfc_arrays() {
    check(&Value::Array(vec![]), "80");
    check(&array(3), "83 010203");
    let nested = Value::Array(vec![
        Value::Unsigned(1),
        Value::Array(vec![Value::Unsigned(2), Value::Unsigned(3)]),
        Value::Array(vec![Value::Unsigned(4), Value::Unsigned(5)]),
    ]);
    check(&nested, "83 01 820203 820405");
    check(
        &array(25),
        "98 19 0102030405060708090a0b0c0d0e0f101112131415161718181819",
    );
}

#[test]
fn rfc_maps() {
    check(&Value::Map(vec![]), "a0");
    check(
        &Value::Map(vec![(1, Value::Unsigned(2)), (3, Value::Unsigned(4))]),
        "a2 01020304",
    );
}

// Shortest form at every size boundary.

#[test]
fn integer_size_boundaries() {
    check(&Value::Unsigned(255), "18 ff");
    check(&Value::Unsigned(256), "19 0100");
    check(&Value::Unsigned(65_535), "19 ffff");
    check(&Value::Unsigned(65_536), "1a 00010000");
    check(&Value::Unsigned(4_294_967_295), "1a ffffffff");
    check(&Value::Unsigned(4_294_967_296), "1b 0000000100000000");
    check(&Value::Negative(23), "37"); // -24
    check(&Value::Negative(24), "38 18"); // -25
}

#[test]
fn length_size_boundaries() {
    check(
        &Value::Bytes(vec![7; 23]),
        &format!("57 {}", "07".repeat(23)),
    );
    check(
        &Value::Bytes(vec![7; 24]),
        &format!("58 18 {}", "07".repeat(24)),
    );
    check(
        &Value::Bytes(vec![7; 256]),
        &format!("59 0100 {}", "07".repeat(256)),
    );
    check(
        &text(&"z".repeat(24)),
        &format!("78 18 {}", "7a".repeat(24)),
    );
}

#[test]
fn map_keys_can_be_large() {
    check(
        &Value::Map(vec![(23, Value::Bool(true)), (24, Value::Bool(false))]),
        "a2 17f5 1818f4",
    );
}

#[test]
fn signed_integers() {
    assert_eq!(Value::int(0), Value::Unsigned(0));
    assert_eq!(Value::int(1), Value::Unsigned(1));
    assert_eq!(Value::int(-1), Value::Negative(0));
    assert_eq!(Value::int(-1000), Value::Negative(999));
    assert_eq!(
        Value::int(i64::MAX),
        Value::Unsigned(9_223_372_036_854_775_807)
    );
    assert_eq!(
        Value::int(i64::MIN),
        Value::Negative(9_223_372_036_854_775_807)
    );
}

// The encoder refuses to produce anything non-canonical.

#[test]
fn encode_rejects_unsorted_or_duplicate_map_keys() {
    let unsorted = Value::Map(vec![(3, Value::Unsigned(4)), (1, Value::Unsigned(2))]);
    assert_eq!(encode(&unsorted), Err(EncodeError::MapKeyOrder));
    let duplicate = Value::Map(vec![(1, Value::Unsigned(2)), (1, Value::Unsigned(3))]);
    assert_eq!(encode(&duplicate), Err(EncodeError::MapKeyOrder));
    let nested = Value::Array(vec![unsorted]);
    assert_eq!(encode(&nested), Err(EncodeError::MapKeyOrder));
}

#[test]
fn encode_enforces_max_depth() {
    assert!(encode(&nested(MAX_DEPTH)).is_ok());
    assert_eq!(encode(&nested(MAX_DEPTH + 1)), Err(EncodeError::TooDeep));
}

// The decoder refuses every non-canonical or unsupported input.

#[test]
fn rejects_non_shortest_integers() {
    rejects("18 17", DecodeError::NonShortest); // 23 with a 1-byte argument
    rejects("19 0017", DecodeError::NonShortest);
    rejects("19 00ff", DecodeError::NonShortest); // 255 fits in 1 byte
    rejects("1a 0000ffff", DecodeError::NonShortest);
    rejects("1b 00000000ffffffff", DecodeError::NonShortest);
    rejects("38 17", DecodeError::NonShortest); // -24
}

#[test]
fn rejects_non_shortest_lengths() {
    rejects("58 01 61", DecodeError::NonShortest); // bytes
    rejects("78 01 61", DecodeError::NonShortest); // text
    rejects("98 01 00", DecodeError::NonShortest); // array
    rejects("b8 01 0102", DecodeError::NonShortest); // map
    rejects("a1 1801 02", DecodeError::NonShortest); // map key
}

#[test]
fn rejects_indefinite_lengths() {
    rejects("5f 4161 ff", DecodeError::IndefiniteLength);
    rejects("7f 6161 ff", DecodeError::IndefiniteLength);
    rejects("9f ff", DecodeError::IndefiniteLength);
    rejects("bf ff", DecodeError::IndefiniteLength);
}

#[test]
fn rejects_reserved_additional_information() {
    for initial in ["1c", "1d", "1e", "3c", "5d", "7e", "9c", "bd"] {
        rejects(initial, DecodeError::Reserved);
    }
}

#[test]
fn rejects_items_outside_the_subset() {
    rejects("c0 00", DecodeError::Unsupported); // tag
    rejects("f6", DecodeError::Unsupported); // null
    rejects("f7", DecodeError::Unsupported); // undefined
    rejects("e0", DecodeError::Unsupported); // simple(0)
    rejects("f8 20", DecodeError::Unsupported); // simple(32)
    rejects("f9 3c00", DecodeError::Unsupported); // half float 1.0
    rejects("fa 3f800000", DecodeError::Unsupported); // float 1.0
    rejects("fb 3ff0000000000000", DecodeError::Unsupported); // double 1.0
}

#[test]
fn rejects_other_initial_bytes() {
    rejects("ff", DecodeError::Unsupported); // "break", outside any indefinite item
    rejects("fc", DecodeError::Unsupported); // reserved, in major type 7
    rejects("dc", DecodeError::Unsupported); // reserved, in major type 6
    rejects("1f", DecodeError::IndefiniteLength); // an integer with an indefinite length
}

#[test]
fn rejects_bad_map_keys() {
    rejects("a1 6161 01", DecodeError::MapKeyNotUnsigned); // text key
    rejects("a1 20 01", DecodeError::MapKeyNotUnsigned); // negative key
    rejects("a2 0304 0102", DecodeError::MapKeyOrder); // unsorted
    rejects("a2 0102 0103", DecodeError::MapKeyOrder); // duplicate
}

#[test]
fn rejects_invalid_utf8() {
    rejects("62 c328", DecodeError::InvalidUtf8);
    rejects("61 ff", DecodeError::InvalidUtf8);
}

#[test]
fn rejects_truncated_input() {
    rejects("", DecodeError::UnexpectedEnd);
    rejects("19 03", DecodeError::UnexpectedEnd);
    rejects("62 61", DecodeError::UnexpectedEnd);
    rejects("82 01", DecodeError::UnexpectedEnd);
    rejects("a1 01", DecodeError::UnexpectedEnd);
}

#[test]
fn rejects_trailing_bytes() {
    rejects("00 00", DecodeError::TrailingBytes);
    rejects("80 80", DecodeError::TrailingBytes);
}

#[test]
fn huge_declared_lengths_fail_fast() {
    // These claim up to 2^64 bytes or elements. A decoder that trusts the length and
    // pre-allocates would abort the process instead of returning an error.
    rejects("5b ffffffffffffffff", DecodeError::UnexpectedEnd);
    rejects("7b 7fffffffffffffff", DecodeError::UnexpectedEnd);
    rejects("9b ffffffffffffffff", DecodeError::UnexpectedEnd);
    rejects("bb ffffffffffffffff", DecodeError::UnexpectedEnd);
}

#[test]
fn decode_enforces_max_depth() {
    let ok = encode(&nested(MAX_DEPTH)).unwrap();
    assert_eq!(decode(&ok), Ok(nested(MAX_DEPTH)));

    // One level too deep, and absurdly deep: an error, never a stack overflow.
    for depth in [MAX_DEPTH + 1, 100_000] {
        let mut bytes = vec![0x81; depth - 1];
        bytes.push(0x80);
        assert_eq!(decode(&bytes), Err(DecodeError::TooDeep), "depth {depth}");
    }
}
