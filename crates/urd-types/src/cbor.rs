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
//! The nodes of sharded maps, which every build and update of a tree writes, are written
//! without a [`Value`]: one head or string at a time, each in shortest form, the bytes
//! `encode` gives for the same value. The length of each head is known from its argument
//! alone, so the size of an item is computed from its parts without writing it.
//!
//! # Robustness
//!
//! [`decode`] reads untrusted input. It must never panic, never allocate based on a length
//! the input claims before checking that the input is long enough, and never recurse
//! deeper than [`MAX_DEPTH`].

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
    /// [`Value::Negative`] otherwise. Works for the whole `i64` range, including `i64::MIN`.
    pub fn int(n: i64) -> Self {
        match u64::try_from(n) {
            Ok(n) => Self::Unsigned(n),
            // `n` is `-1 - m`, so `m = |n| - 1`. `unsigned_abs` cannot overflow, even for
            // `i64::MIN`, and is at least 1 here.
            Err(_) => Self::Negative(n.unsigned_abs() - 1),
        }
    }
}

// Major types: the top 3 bits of an item's initial byte.
const UNSIGNED: u8 = 0;
const NEGATIVE: u8 = 1;
const BYTES: u8 = 2;
const TEXT: u8 = 3;
const ARRAY: u8 = 4;
const MAP: u8 = 5;

// Additional information: the low 5 bits of the initial byte. Below `FOLLOWING_1`, it is
// the argument itself; these say that the argument follows in 1, 2, 4 or 8 big-endian bytes.
const FOLLOWING_1: u8 = 24;
const FOLLOWING_2: u8 = 25;
const FOLLOWING_4: u8 = 26;
const FOLLOWING_8: u8 = 27;
const INDEFINITE: u8 = 31;

// The only two items of major type 7 in the subset, as whole initial bytes.
const FALSE: u8 = 0xf4;
const TRUE: u8 = 0xf5;

/// The depth inside one more array or map, if that is still within [`MAX_DEPTH`].
fn nest(depth: usize) -> Option<usize> {
    (depth < MAX_DEPTH).then_some(depth + 1)
}

/// Encodes `value` canonically.
///
/// # Errors
///
/// - [`EncodeError::MapKeyOrder`] if some map's keys are not strictly increasing;
/// - [`EncodeError::TooDeep`] if arrays and maps nest deeper than [`MAX_DEPTH`].
pub fn encode(value: &Value) -> Result<Vec<u8>, EncodeError> {
    let mut out = Vec::new();
    encode_into(&mut out, value, 0)?;
    Ok(out)
}

/// Appends the encoding of `value`, which sits inside `depth` arrays and maps, to `out`.
fn encode_into(out: &mut Vec<u8>, value: &Value, depth: usize) -> Result<(), EncodeError> {
    match value {
        Value::Unsigned(n) => write_head(out, UNSIGNED, *n),
        Value::Negative(n) => write_head(out, NEGATIVE, *n),
        Value::Bytes(bytes) => {
            write_head(out, BYTES, bytes.len() as u64);
            out.extend_from_slice(bytes);
        }
        Value::Text(text) => {
            write_head(out, TEXT, text.len() as u64);
            out.extend_from_slice(text.as_bytes());
        }
        Value::Array(items) => {
            let depth = nest(depth).ok_or(EncodeError::TooDeep)?;
            write_head(out, ARRAY, items.len() as u64);
            for item in items {
                encode_into(out, item, depth)?;
            }
        }
        Value::Map(entries) => {
            let depth = nest(depth).ok_or(EncodeError::TooDeep)?;
            if !entries.is_sorted_by(|(a, _), (b, _)| a < b) {
                return Err(EncodeError::MapKeyOrder);
            }
            write_head(out, MAP, entries.len() as u64);
            for (key, item) in entries {
                write_head(out, UNSIGNED, *key);
                encode_into(out, item, depth)?;
            }
        }
        Value::Bool(b) => out.push(if *b { TRUE } else { FALSE }),
    }
    Ok(())
}

/// Writes an item head, the major type and its argument `n`, in the shortest form.
pub(crate) fn write_head(out: &mut Vec<u8>, major: u8, n: u64) {
    let major = major << 5;
    if let Ok(n) = u8::try_from(n) {
        if n < FOLLOWING_1 {
            out.push(major | n);
        } else {
            out.extend_from_slice(&[major | FOLLOWING_1, n]);
        }
    } else if let Ok(n) = u16::try_from(n) {
        let [b0, b1] = n.to_be_bytes();
        out.extend_from_slice(&[major | FOLLOWING_2, b0, b1]);
    } else if let Ok(n) = u32::try_from(n) {
        let [b0, b1, b2, b3] = n.to_be_bytes();
        out.extend_from_slice(&[major | FOLLOWING_4, b0, b1, b2, b3]);
    } else {
        let [b0, b1, b2, b3, b4, b5, b6, b7] = n.to_be_bytes();
        out.extend_from_slice(&[major | FOLLOWING_8, b0, b1, b2, b3, b4, b5, b6, b7]);
    }
}

/// The length of a head whose argument is `n`, in the shortest form: what [`write_head`]
/// writes, whatever the major type.
pub(crate) const fn head_len(n: u64) -> usize {
    // Below 24 the argument is in the initial byte; then 1, 2, 4 or 8 bytes follow it.
    if n < 24 {
        1
    } else if n <= 0xff {
        2
    } else if n <= 0xffff {
        3
    } else if n <= 0xffff_ffff {
        5
    } else {
        9
    }
}

// Writing items straight to bytes, for the encoders that build no `Value`: the nodes of
// sharded maps. Each writes what `encode` writes for the same value.

/// Writes an unsigned integer.
#[inline]
pub(crate) fn write_unsigned(out: &mut Vec<u8>, n: u64) {
    write_head(out, UNSIGNED, n);
}

/// The length of an unsigned integer.
#[inline]
pub(crate) const fn unsigned_len(n: u64) -> usize {
    head_len(n)
}

/// Writes a text string.
#[inline]
pub(crate) fn write_text(out: &mut Vec<u8>, text: &str) {
    write_head(out, TEXT, text.len() as u64);
    out.extend_from_slice(text.as_bytes());
}

/// The length of a text string of `len` bytes.
#[inline]
pub(crate) const fn text_len(len: usize) -> usize {
    head_len(len as u64) + len
}

/// Writes a byte string.
#[inline]
pub(crate) fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    write_head(out, BYTES, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// Writes the head of an array of `len` items.
#[inline]
pub(crate) fn write_array(out: &mut Vec<u8>, len: u64) {
    write_head(out, ARRAY, len);
}

/// Writes the head of a map of `len` fields.
#[inline]
pub(crate) fn write_map(out: &mut Vec<u8>, len: u64) {
    write_head(out, MAP, len);
}

/// Decodes exactly one canonical item from `bytes`.
///
/// # Errors
///
/// A [`DecodeError`] describing the first problem found, reading from the start.
pub fn decode(bytes: &[u8]) -> Result<Value, DecodeError> {
    let mut decoder = Decoder { rest: bytes };
    let value = decoder.item(0)?;
    if decoder.rest.is_empty() {
        Ok(value)
    } else {
        Err(DecodeError::TrailingBytes)
    }
}

/// The input that remains to be decoded.
struct Decoder<'a> {
    rest: &'a [u8],
}

impl<'a> Decoder<'a> {
    /// Decodes one item, which sits inside `depth` arrays and maps.
    fn item(&mut self, depth: usize) -> Result<Value, DecodeError> {
        let [initial] = self.array()?;
        let info = initial & 0x1f;
        match initial >> 5 {
            UNSIGNED => self.argument(info).map(Value::Unsigned),
            NEGATIVE => self.argument(info).map(Value::Negative),
            BYTES => {
                let len = self.argument(info)?;
                Ok(Value::Bytes(self.take(len)?.to_vec()))
            }
            TEXT => {
                let len = self.argument(info)?;
                let text =
                    std::str::from_utf8(self.take(len)?).map_err(|_| DecodeError::InvalidUtf8)?;
                Ok(Value::Text(text.to_owned()))
            }
            // Containers start empty rather than with the capacity the input claims: a
            // claim is not proof, and claims nested 32 deep would multiply. Each element
            // consumes at least one input byte, so a false count fails at the end of the
            // input, after a number of iterations bounded by the input's length.
            ARRAY => {
                let len = self.argument(info)?;
                let depth = nest(depth).ok_or(DecodeError::TooDeep)?;
                let mut items = Vec::new();
                for _ in 0..len {
                    items.push(self.item(depth)?);
                }
                Ok(Value::Array(items))
            }
            MAP => {
                let len = self.argument(info)?;
                let depth = nest(depth).ok_or(DecodeError::TooDeep)?;
                let mut entries: Vec<(u64, Value)> = Vec::new();
                for _ in 0..len {
                    let key = self.key()?;
                    if entries.last().is_some_and(|&(last, _)| key <= last) {
                        return Err(DecodeError::MapKeyOrder);
                    }
                    entries.push((key, self.item(depth)?));
                }
                Ok(Value::Map(entries))
            }
            // Major type 6 (tags) and the rest of major type 7 (floats, `null`, `undefined`,
            // other simple values, and the "break" byte) are outside the subset.
            _ => match initial {
                FALSE => Ok(Value::Bool(false)),
                TRUE => Ok(Value::Bool(true)),
                _ => Err(DecodeError::Unsupported),
            },
        }
    }

    /// Decodes a map key, which must be an unsigned integer.
    fn key(&mut self) -> Result<u64, DecodeError> {
        let [initial] = self.array()?;
        if initial >> 5 != UNSIGNED {
            return Err(DecodeError::MapKeyNotUnsigned);
        }
        self.argument(initial & 0x1f)
    }

    /// Reads the argument that `info` (the low 5 bits of the initial byte) announces, and
    /// rejects it if a shorter form could hold it.
    fn argument(&mut self, info: u8) -> Result<u64, DecodeError> {
        // Each form, with the smallest argument it may carry: anything smaller has a
        // shorter form.
        let (argument, smallest) = match info {
            0..FOLLOWING_1 => return Ok(u64::from(info)),
            FOLLOWING_1 => (u64::from(u8::from_be_bytes(self.array()?)), 24),
            FOLLOWING_2 => (u64::from(u16::from_be_bytes(self.array()?)), 1 << 8),
            FOLLOWING_4 => (u64::from(u32::from_be_bytes(self.array()?)), 1 << 16),
            FOLLOWING_8 => (u64::from_be_bytes(self.array()?), 1 << 32),
            // On an integer, an indefinite length is not even well-formed CBOR; it is
            // rejected the same way.
            INDEFINITE => return Err(DecodeError::IndefiniteLength),
            _ => return Err(DecodeError::Reserved),
        };
        if argument < smallest {
            Err(DecodeError::NonShortest)
        } else {
            Ok(argument)
        }
    }

    /// Takes the next `N` bytes.
    fn array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let (bytes, rest) = self
            .rest
            .split_first_chunk()
            .ok_or(DecodeError::UnexpectedEnd)?;
        self.rest = rest;
        Ok(*bytes)
    }

    /// Takes the next `len` bytes, checking that the input has them before anything is
    /// allocated for them.
    fn take(&mut self, len: u64) -> Result<&'a [u8], DecodeError> {
        // A length that does not fit in `usize` (on a 32-bit machine) is longer than any
        // input can be.
        let len = usize::try_from(len).map_err(|_| DecodeError::UnexpectedEnd)?;
        let (bytes, rest) = self
            .rest
            .split_at_checked(len)
            .ok_or(DecodeError::UnexpectedEnd)?;
        self.rest = rest;
        Ok(bytes)
    }
}

/// The head of an item: its major type and its argument (a value, or a length).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Head {
    pub(crate) major: u8,
    pub(crate) argument: u64,
}

/// Reads canonical CBOR straight from its bytes, one head at a time, for a decoder that
/// knows the shape it expects: nothing is built but what it asks for, and nothing is
/// encoded again to be checked.
///
/// It accepts what [`decode`] accepts and nothing else, where it reads: shortest heads,
/// definite lengths, valid UTF-8, the items of the subset. The decoder checks the rest,
/// which needs the shape: map keys in increasing order, no item missing or left over, and
/// no byte after the last item ([`is_empty`](Self::is_empty)).
pub(crate) struct Reader<'a> {
    rest: &'a [u8],
    /// The length of the whole input.
    len: usize,
}

impl<'a> Reader<'a> {
    /// A reader of `bytes`, from the start.
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self {
            rest: bytes,
            len: bytes.len(),
        }
    }

    /// The number of bytes not read yet. The size of an item is how much reading it took off.
    #[inline]
    pub(crate) fn remaining(&self) -> usize {
        self.rest.len()
    }

    /// The number of bytes read: where the next item starts in the input.
    #[inline]
    pub(crate) fn offset(&self) -> usize {
        self.len - self.rest.len()
    }

    /// The bytes not read yet.
    #[inline]
    pub(crate) fn rest(&self) -> &'a [u8] {
        self.rest
    }

    /// Moves past the next `len` bytes, which a caller read from [`rest`](Self::rest): no
    /// further than the end.
    #[inline]
    pub(crate) fn skip(&mut self, len: usize) {
        debug_assert!(len <= self.rest.len());
        self.rest = self.rest.get(len..).unwrap_or_default();
    }

    /// Whether every byte was read.
    pub(crate) fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    /// Reads the head of the next item. Tags and the simple values other than `false` and
    /// `true` are outside the subset, as [`decode`] says; for those two, the argument is
    /// their additional information.
    #[inline]
    pub(crate) fn head(&mut self) -> Result<Head, DecodeError> {
        let (&initial, rest) = self.rest.split_first().ok_or(DecodeError::UnexpectedEnd)?;
        let major = initial >> 5;
        let info = initial & 0x1f;
        // Most heads hold their argument: they are read here, the others below.
        if major <= MAP && info < FOLLOWING_1 {
            self.rest = rest;
            return Ok(Head {
                major,
                argument: u64::from(info),
            });
        }
        self.long_head()
    }

    /// Reads the next head, whose initial byte does not hold its argument, or is of major
    /// type 6 or 7.
    fn long_head(&mut self) -> Result<Head, DecodeError> {
        let mut decoder = Decoder { rest: self.rest };
        let [initial] = decoder.array()?;
        let major = initial >> 5;
        let argument = match (major, initial) {
            (0..=MAP, _) => decoder.argument(initial & 0x1f)?,
            (_, FALSE | TRUE) => u64::from(initial & 0x1f),
            _ => return Err(DecodeError::Unsupported),
        };
        self.rest = decoder.rest;
        Ok(Head { major, argument })
    }

    /// Reads the head of the next item: its argument if it is of major type `major`, `None`
    /// if it is of another type.
    #[inline]
    pub(crate) fn expect(&mut self, major: u8) -> Result<Option<u64>, DecodeError> {
        let head = self.head()?;
        Ok((head.major == major).then_some(head.argument))
    }

    /// Takes the `len` bytes of a string whose head was read.
    #[inline]
    pub(crate) fn take(&mut self, len: u64) -> Result<&'a [u8], DecodeError> {
        // A length that does not fit in `usize` (on a 32-bit machine) is longer than any
        // input can be.
        let len = usize::try_from(len).map_err(|_| DecodeError::UnexpectedEnd)?;
        let (bytes, rest) = self
            .rest
            .split_at_checked(len)
            .ok_or(DecodeError::UnexpectedEnd)?;
        self.rest = rest;
        Ok(bytes)
    }

    /// Takes the `len` bytes of a text string whose head was read, as text.
    #[inline]
    pub(crate) fn take_text(&mut self, len: u64) -> Result<&'a str, DecodeError> {
        std::str::from_utf8(self.take(len)?).map_err(|_| DecodeError::InvalidUtf8)
    }

    /// Takes the `len` bytes of a text string whose head was read, checked as
    /// [`take_text`](Self::take_text) checks them, as bytes.
    #[inline]
    pub(crate) fn take_text_bytes(&mut self, len: u64) -> Result<&'a [u8], DecodeError> {
        let bytes = self.take(len)?;
        // ASCII is UTF-8, and most text is ASCII: the whole check only for the rest.
        if !bytes.is_ascii() && std::str::from_utf8(bytes).is_err() {
            return Err(DecodeError::InvalidUtf8);
        }
        Ok(bytes)
    }

    /// Reads a byte string of exactly 32 bytes: `None` for one of another length, or for
    /// another item.
    #[inline]
    pub(crate) fn bytes_32(&mut self) -> Result<Option<[u8; 32]>, DecodeError> {
        // Its head, in shortest form: a byte string whose length follows in one byte.
        const HEAD: [u8; 2] = [BYTES << 5 | FOLLOWING_1, 32];
        if let Some((head, rest)) = self.rest.split_first_chunk::<2>()
            && *head == HEAD
            && let Some((bytes, rest)) = rest.split_first_chunk::<32>()
        {
            self.rest = rest;
            return Ok(Some(*bytes));
        }
        // Another head: of another type, or the length is wrong, or the input ends there.
        let Some(len) = self.expect(BYTES)? else {
            return Ok(None);
        };
        self.take(len)?;
        Ok(None)
    }

    /// Reads a map key, which must be an unsigned integer.
    pub(crate) fn key(&mut self) -> Result<u64, DecodeError> {
        let head = self.head()?;
        if head.major == UNSIGNED {
            Ok(head.argument)
        } else {
            Err(DecodeError::MapKeyNotUnsigned)
        }
    }
}

/// The major types a decoder that reads heads expects.
pub(crate) mod major {
    /// An unsigned integer.
    pub(crate) const UNSIGNED: u8 = super::UNSIGNED;
    /// A text string.
    pub(crate) const TEXT: u8 = super::TEXT;
    /// An array.
    pub(crate) const ARRAY: u8 = super::ARRAY;
    /// A map.
    pub(crate) const MAP: u8 = super::MAP;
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
