//! Canonical CBOR: the byte encoding of every hashed object.
//!
//! An object's identifier is the hash of its bytes, so a logical object must have
//! **exactly one** encoding. This module implements a strict subset of CBOR
//! ([RFC 8949](https://www.rfc-editor.org/rfc/rfc8949)) with the "core deterministic
//! encoding" rules of §4.2.1, and nothing else.
//!
//! # The subset
//!
//! | Major type | Meaning              | [`Value`] variant      |
//! |-----------:|----------------------|------------------------|
//! | 0          | unsigned integer `n` | [`Value::Unsigned`]    |
//! | 1          | negative integer `-1 - n` | [`Value::Negative`] |
//! | 2          | byte string          | [`Value::Bytes`]       |
//! | 3          | UTF-8 text string    | [`Value::Text`]        |
//! | 4          | array                | [`Value::Array`]       |
//! | 5          | map with **unsigned integer keys** | [`Value::Map`] |
//! | 7          | `false` / `true` only | [`Value::Bool`]       |
//!
//! Not supported: tags (major type 6), floats, `null`, `undefined`, other simple values,
//! and text or negative map keys.
//!
//! # Canonical rules
//!
//! 1. **Shortest form.** An integer argument (a value, or a length) uses the shortest
//!    encoding: inline in the initial byte if `< 24`, else 1, 2, 4 or 8 following bytes.
//! 2. **Definite lengths only.** No indefinite-length strings, arrays or maps.
//! 3. **Sorted, unique map keys.** Keys are strictly increasing. (For unsigned keys in
//!    shortest form, numeric order equals the bytewise order that §4.2.1 requires.)
//! 4. **Exactly one item.** The input is one complete item, with no trailing bytes.
//!
//! [`encode`] only ever *produces* canonical bytes, and [`decode`] only ever *accepts*
//! canonical bytes. Together: `decode(encode(v)) == v`, and whenever `decode(b)` succeeds,
//! `encode(decode(b)) == b`.
//!
//! # Robustness
//!
//! [`decode`] reads untrusted input. It must never panic, never allocate based on a length
//! the input claims before checking that the input is long enough, and never recurse
//! deeper than [`MAX_DEPTH`].

#![expect(
    unused_variables,
    reason = "skeleton: the compiler reports this once the todo!() bodies are implemented; then delete this line"
)]

use std::fmt;

/// Maximum nesting of arrays and maps. `[]` has depth 1, `[[]]` depth 2.
pub const MAX_DEPTH: usize = 32;

/// A decoded CBOR item from Urd's subset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    /// Major type 0: the unsigned integer `n`.
    Unsigned(u64),
    /// Major type 1: the negative integer `-1 - n`.
    Negative(u64),
    /// Major type 2: a byte string.
    Bytes(Vec<u8>),
    /// Major type 3: a UTF-8 text string.
    Text(String),
    /// Major type 4: an array.
    Array(Vec<Value>),
    /// Major type 5: a map. Keys must be strictly increasing.
    Map(Vec<(u64, Value)>),
    /// Major type 7: `false` or `true`.
    Bool(bool),
}

impl Value {
    /// The CBOR representation of a signed integer: [`Value::Unsigned`] for `n >= 0`,
    /// [`Value::Negative`] otherwise. Must work for the whole `i64` range, including `i64::MIN`.
    pub fn int(n: i64) -> Self {
        todo!("i64 -> Unsigned / Negative")
    }
}

/// Encodes `value` canonically.
///
/// # Errors
///
/// - [`EncodeError::MapKeyOrder`] if some map's keys are not strictly increasing;
/// - [`EncodeError::TooDeep`] if arrays and maps nest deeper than [`MAX_DEPTH`].
pub fn encode(value: &Value) -> Result<Vec<u8>, EncodeError> {
    todo!("canonical encoder")
}

/// Decodes exactly one canonical item from `bytes`.
///
/// # Errors
///
/// A [`DecodeError`] describing the first problem found.
pub fn decode(bytes: &[u8]) -> Result<Value, DecodeError> {
    todo!("strict canonical decoder")
}

/// Why a [`Value`] cannot be encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// Map keys are not strictly increasing (unsorted or duplicated).
    MapKeyOrder,
    /// Arrays and maps nest deeper than [`MAX_DEPTH`].
    TooDeep,
}

/// Why bytes are not a canonical CBOR item of Urd's subset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The input ends in the middle of an item (or is empty). Also returned when a declared
    /// length is larger than the remaining input.
    UnexpectedEnd,
    /// Bytes remain after the item.
    TrailingBytes,
    /// An integer or length is not in its shortest form.
    NonShortest,
    /// An indefinite-length string, array or map.
    IndefiniteLength,
    /// Additional information 28, 29 or 30, which CBOR reserves.
    Reserved,
    /// A tag, a float, `null`, `undefined` or another simple value.
    Unsupported,
    /// A text string that is not valid UTF-8.
    InvalidUtf8,
    /// A map key that is not an unsigned integer.
    MapKeyNotUnsigned,
    /// Map keys that are not strictly increasing (unsorted or duplicated).
    MapKeyOrder,
    /// Arrays and maps nested deeper than [`MAX_DEPTH`].
    TooDeep,
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MapKeyOrder => "map keys are not strictly increasing",
            Self::TooDeep => "arrays and maps are nested too deeply",
        })
    }
}

impl std::error::Error for EncodeError {}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnexpectedEnd => "unexpected end of input",
            Self::TrailingBytes => "trailing bytes after the item",
            Self::NonShortest => "integer or length not in shortest form",
            Self::IndefiniteLength => "indefinite length is not allowed",
            Self::Reserved => "reserved additional information",
            Self::Unsupported => "unsupported CBOR item",
            Self::InvalidUtf8 => "text string is not valid UTF-8",
            Self::MapKeyNotUnsigned => "map key is not an unsigned integer",
            Self::MapKeyOrder => "map keys are not strictly increasing",
            Self::TooDeep => "arrays and maps are nested too deeply",
        })
    }
}

impl std::error::Error for DecodeError {}
