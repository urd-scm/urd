//! Properties of `urd_types::cbor` checked on generated values and inputs.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use proptest::collection::{btree_map, vec};
use proptest::prelude::*;
use urd_types::cbor::{MAX_DEPTH, Value, decode, encode};

/// Integers biased toward the boundaries where the encoding size changes.
fn integer() -> impl Strategy<Value = u64> {
    prop_oneof![
        0..30u64,
        250..260u64,
        65_530..65_540u64,
        4_294_967_290..4_294_967_300u64,
        any::<u64>(),
    ]
}

fn leaf() -> impl Strategy<Value = Value> {
    prop_oneof![
        integer().prop_map(Value::Unsigned),
        integer().prop_map(Value::Negative),
        vec(any::<u8>(), 0..40).prop_map(Value::Bytes),
        any::<String>().prop_map(Value::Text),
        any::<bool>().prop_map(Value::Bool),
    ]
}

// The generator below nests containers at most `GENERATED_DEPTH` deep; the encoder must accept it.
const GENERATED_DEPTH: u32 = 6;
const _: () = assert!((GENERATED_DEPTH as usize) < MAX_DEPTH);

/// Valid values: map keys strictly increasing, nesting well within `MAX_DEPTH`.
fn value() -> impl Strategy<Value = Value> {
    leaf().prop_recursive(GENERATED_DEPTH, 64, 8, |inner| {
        prop_oneof![
            vec(inner.clone(), 0..8).prop_map(Value::Array),
            btree_map(integer(), inner, 0..8).prop_map(|m| Value::Map(m.into_iter().collect())),
        ]
    })
}

/// A canonical encoding with one random edit: a byte changed, removed or inserted, or the
/// end cut off. Such inputs reach much deeper into the decoder than uniform random bytes.
fn mutated_encoding() -> impl Strategy<Value = Vec<u8>> {
    (value(), any::<prop::sample::Index>(), any::<u8>(), 0..4u8).prop_map(|(v, at, byte, edit)| {
        let mut bytes = encode(&v).unwrap();
        let i = at.index(bytes.len());
        match edit {
            0 => bytes[i] = byte,
            1 => {
                bytes.remove(i);
            }
            2 => bytes.insert(i, byte),
            _ => bytes.truncate(i),
        }
        bytes
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2048))]

    /// Every valid value survives an encode/decode round trip.
    #[test]
    fn round_trip(v in value()) {
        let bytes = encode(&v).unwrap();
        prop_assert_eq!(decode(&bytes).unwrap(), v);
    }

    /// Canonicity: anything the decoder accepts re-encodes to exactly the same bytes.
    /// So no value has two accepted encodings.
    #[test]
    fn accepted_inputs_are_canonical(bytes in mutated_encoding()) {
        if let Ok(v) = decode(&bytes) {
            prop_assert_eq!(encode(&v).unwrap(), bytes);
        }
    }

    /// The decoder never panics, whatever the input (a panic fails the test).
    #[test]
    fn decode_never_panics(bytes in vec(any::<u8>(), 0..256)) {
        let _ = decode(&bytes);
    }

    /// Equal values have equal encodings and different values different ones: the encoding
    /// can serve as an identity.
    #[test]
    fn encoding_is_injective(a in value(), b in value()) {
        prop_assert_eq!(a == b, encode(&a).unwrap() == encode(&b).unwrap());
    }
}
