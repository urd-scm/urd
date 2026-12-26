//! Building and reading the CBOR values of objects, shared by every object type.
//!
//! Objects are CBOR maps with small unsigned keys. A field is **omitted exactly when it holds
//! its type's empty value**: `None`, `false`, an empty string, an empty byte string, an empty
//! list. Numbers and nested records are always written. Reading follows the same rule, so an
//! omitted string reads as `""`, and an explicitly empty one is caught as non-canonical when
//! the object is re-encoded.
//!
//! The nodes of sharded maps are read without a `Value`, straight from their bytes: the
//! `read_*` functions read one value each from a [`Reader`]. They are written the same way,
//! with the `write_*` functions here and of [`cbor`].

use std::collections::BTreeMap;
use std::iter::Peekable;
use std::vec;

use crate::Hash;
use crate::cbor::{self, DecodeError, Reader, Value, major};
use crate::object::ObjectError;

/// Builds a map, field by field, in increasing key order.
pub(crate) struct MapBuilder(Vec<(u64, Value)>);

impl MapBuilder {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }

    /// A field that is always written.
    pub(crate) fn field(mut self, key: u64, value: Value) -> Self {
        debug_assert!(
            self.0.last().is_none_or(|&(last, _)| last < key),
            "fields must be added in increasing key order"
        );
        self.0.push((key, value));
        self
    }

    /// A field written unless it is `None`.
    pub(crate) fn optional(self, key: u64, value: Option<Value>) -> Self {
        match value {
            Some(value) => self.field(key, value),
            None => self,
        }
    }

    /// A string, omitted when empty.
    pub(crate) fn text(self, key: u64, text: &str) -> Self {
        let value = (!text.is_empty()).then(|| Value::Text(text.to_owned()));
        self.optional(key, value)
    }

    /// A byte string, omitted when empty.
    pub(crate) fn bytes(self, key: u64, bytes: &[u8]) -> Self {
        let value = (!bytes.is_empty()).then(|| Value::Bytes(bytes.to_vec()));
        self.optional(key, value)
    }

    /// A list, omitted when empty.
    pub(crate) fn list(self, key: u64, items: Vec<Value>) -> Self {
        let value = (!items.is_empty()).then_some(Value::Array(items));
        self.optional(key, value)
    }

    /// A flag, omitted when `false`.
    pub(crate) fn flag(self, key: u64, flag: bool) -> Self {
        self.optional(key, flag.then_some(Value::Bool(true)))
    }

    pub(crate) fn build(self) -> Value {
        Value::Map(self.0)
    }
}

/// Reads a map's fields in increasing key order, and reports the fields nobody asked for.
pub(crate) struct MapReader {
    what: &'static str,
    fields: Peekable<vec::IntoIter<(u64, Value)>>,
}

impl MapReader {
    /// `what` names the record in errors, such as `"changeset"`.
    pub(crate) fn new(value: Value, what: &'static str) -> Result<Self, ObjectError> {
        match value {
            Value::Map(fields) => Ok(Self {
                what,
                fields: fields.into_iter().peekable(),
            }),
            _ => Err(ObjectError::Malformed(what)),
        }
    }

    /// The field `key`, if present. Keys must be asked for in increasing order; a key
    /// skipped over is a field this reader doesn't know.
    pub(crate) fn optional(&mut self, key: u64) -> Result<Option<Value>, ObjectError> {
        match self.fields.peek() {
            Some(&(found, _)) if found < key => Err(ObjectError::UnknownField {
                what: self.what,
                key: found,
            }),
            Some(&(found, _)) if found == key => Ok(self.fields.next().map(|(_, value)| value)),
            _ => Ok(None),
        }
    }

    /// The field `key`, which must be present.
    pub(crate) fn required(&mut self, key: u64) -> Result<Value, ObjectError> {
        self.optional(key)?.ok_or(ObjectError::MissingField {
            what: self.what,
            key,
        })
    }

    /// A string field, `""` when omitted.
    pub(crate) fn text(&mut self, key: u64, what: &'static str) -> Result<String, ObjectError> {
        self.optional(key)?
            .map_or(Ok(String::new()), |value| text(value, what))
    }

    /// A byte-string field, empty when omitted.
    pub(crate) fn bytes(&mut self, key: u64, what: &'static str) -> Result<Vec<u8>, ObjectError> {
        self.optional(key)?
            .map_or(Ok(Vec::new()), |value| bytes(value, what))
    }

    /// A list field, empty when omitted, each item read by `item`.
    pub(crate) fn list<T>(
        &mut self,
        key: u64,
        what: &'static str,
        item: impl FnMut(Value) -> Result<T, ObjectError>,
    ) -> Result<Vec<T>, ObjectError> {
        self.optional(key)?.map_or(Ok(Vec::new()), |value| {
            array(value, what)?.into_iter().map(item).collect()
        })
    }

    /// A flag field, `false` when omitted. Only `true` is ever written.
    pub(crate) fn flag(&mut self, key: u64, what: &'static str) -> Result<bool, ObjectError> {
        match self.optional(key)? {
            None => Ok(false),
            Some(Value::Bool(flag)) => Ok(flag),
            Some(_) => Err(ObjectError::Malformed(what)),
        }
    }

    /// Fails if a field was not read.
    pub(crate) fn finish(mut self) -> Result<(), ObjectError> {
        match self.fields.next() {
            Some((key, _)) => Err(ObjectError::UnknownField {
                what: self.what,
                key,
            }),
            None => Ok(()),
        }
    }
}

// Reading single values. `what` names the value in errors.

pub(crate) fn text(value: Value, what: &'static str) -> Result<String, ObjectError> {
    match value {
        Value::Text(text) => Ok(text),
        _ => Err(ObjectError::Malformed(what)),
    }
}

pub(crate) fn bytes(value: Value, what: &'static str) -> Result<Vec<u8>, ObjectError> {
    match value {
        Value::Bytes(bytes) => Ok(bytes),
        _ => Err(ObjectError::Malformed(what)),
    }
}

/// A byte string of exactly `N` bytes.
pub(crate) fn fixed_bytes<const N: usize>(
    value: Value,
    what: &'static str,
) -> Result<[u8; N], ObjectError> {
    bytes(value, what)?
        .try_into()
        .map_err(|_| ObjectError::Malformed(what))
}

pub(crate) fn hash(value: Value, what: &'static str) -> Result<Hash, ObjectError> {
    fixed_bytes(value, what).map(Hash::from_bytes)
}

pub(crate) fn unsigned(value: &Value, what: &'static str) -> Result<u64, ObjectError> {
    match *value {
        Value::Unsigned(n) => Ok(n),
        _ => Err(ObjectError::Malformed(what)),
    }
}

/// An integer in the range of `i64`.
pub(crate) fn signed(value: &Value, what: &'static str) -> Result<i64, ObjectError> {
    match *value {
        Value::Unsigned(n) => i64::try_from(n).map_err(|_| ObjectError::Malformed(what)),
        // `-1 - n` fits in an `i64` exactly when `n` does.
        Value::Negative(n) => i64::try_from(n)
            .map(|n| -1 - n)
            .map_err(|_| ObjectError::Malformed(what)),
        _ => Err(ObjectError::Malformed(what)),
    }
}

pub(crate) fn array(value: Value, what: &'static str) -> Result<Vec<Value>, ObjectError> {
    match value {
        Value::Array(items) => Ok(items),
        _ => Err(ObjectError::Malformed(what)),
    }
}

/// An array of exactly `N` items.
pub(crate) fn tuple<const N: usize>(
    value: Value,
    what: &'static str,
) -> Result<[Value; N], ObjectError> {
    array(value, what)?
        .try_into()
        .map_err(|_| ObjectError::Malformed(what))
}

// Reading single values straight from bytes, for the decoders that read no `Value` (see
// `cbor::Reader`). `what` names the value in errors, as above: a value of the wrong type or
// length is malformed, bytes that are not canonical CBOR are a CBOR error.

/// The length of an array.
#[inline]
pub(crate) fn read_array(reader: &mut Reader<'_>, what: &'static str) -> Result<u64, ObjectError> {
    reader
        .expect(major::ARRAY)?
        .ok_or(ObjectError::Malformed(what))
}

/// The number of fields of a map.
#[inline]
pub(crate) fn read_map(reader: &mut Reader<'_>, what: &'static str) -> Result<u64, ObjectError> {
    reader
        .expect(major::MAP)?
        .ok_or(ObjectError::Malformed(what))
}

#[inline]
pub(crate) fn read_unsigned(
    reader: &mut Reader<'_>,
    what: &'static str,
) -> Result<u64, ObjectError> {
    reader
        .expect(major::UNSIGNED)?
        .ok_or(ObjectError::Malformed(what))
}

#[inline]
pub(crate) fn read_text<'a>(
    reader: &mut Reader<'a>,
    what: &'static str,
) -> Result<&'a str, ObjectError> {
    let len = reader
        .expect(major::TEXT)?
        .ok_or(ObjectError::Malformed(what))?;
    Ok(reader.take_text(len)?)
}

/// A text string, checked as [`read_text`] checks it, as bytes.
#[inline]
pub(crate) fn read_text_bytes<'a>(
    reader: &mut Reader<'a>,
    what: &'static str,
) -> Result<&'a [u8], ObjectError> {
    let len = reader
        .expect(major::TEXT)?
        .ok_or(ObjectError::Malformed(what))?;
    Ok(reader.take_text_bytes(len)?)
}

#[inline]
pub(crate) fn read_hash(reader: &mut Reader<'_>, what: &'static str) -> Result<Hash, ObjectError> {
    let bytes = reader.bytes_32()?.ok_or(ObjectError::Malformed(what))?;
    Ok(Hash::from_bytes(bytes))
}

/// The key of the next field of a map whose last key read was `previous`: keys are
/// unsigned, and strictly increasing.
pub(crate) fn read_key(reader: &mut Reader<'_>, previous: Option<u64>) -> Result<u64, ObjectError> {
    let key = reader.key()?;
    if previous.is_some_and(|previous| key <= previous) {
        return Err(DecodeError::MapKeyOrder.into());
    }
    Ok(key)
}

// Writing single values.

pub(crate) fn hash_value(hash: Hash) -> Value {
    Value::Bytes(hash.as_bytes().to_vec())
}

// Writing single values straight to bytes, for the encoders that build no `Value`: each
// writes what encoding the value above writes.

/// The length of a hash written: a head of two bytes, then the 32 bytes.
pub(crate) const HASH_LEN: usize = 2 + Hash::LEN;

/// Writes a hash, as a byte string.
#[inline]
pub(crate) fn write_hash(out: &mut Vec<u8>, hash: &Hash) {
    cbor::write_bytes(out, hash.as_bytes());
}

// String-keyed maps, such as `extra`. CBOR map keys are unsigned integers in Urd's subset,
// so these are written as lists of `[key, value]` pairs, sorted by key, keys unique.

pub(crate) fn extra_value(extra: &BTreeMap<String, Vec<u8>>) -> Vec<Value> {
    extra
        .iter()
        .map(|(key, value)| {
            Value::Array(vec![Value::Text(key.clone()), Value::Bytes(value.clone())])
        })
        .collect()
}

/// Reads the pairs of an `extra` map. Unsorted or repeated keys read fine here, and are
/// caught when the object fails to re-encode to the same bytes.
pub(crate) fn extra_entry(
    value: Value,
    what: &'static str,
) -> Result<(String, Vec<u8>), ObjectError> {
    let [key, value] = tuple(value, what)?;
    Ok((text(key, what)?, bytes(value, what)?))
}
