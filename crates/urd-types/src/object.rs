//! Stored objects: their types, their byte form, and how they are identified.
//!
//! Every object has an [`ObjectType`], and its identifier is the hash of its bytes in the
//! type's [`Domain`]. There are two forms of bytes:
//!
//! - **Raw objects**, file contents and chunks, are stored as they are. A file's
//!   [`ContentId`](crate::id::ContentId) is the plain BLAKE3 hash of its bytes, whatever
//!   stores them.
//! - **Structured objects**, such as changesets and trees, are an envelope followed by
//!   canonical CBOR (see [`cbor`]):
//!
//!   ```text
//!   object := type tag (1 byte) ‖ format version (1 byte) ‖ CBOR payload
//!   ```
//!
//!   The [format version](FORMAT_VERSION) lets the encoding of a type change in the future
//!   without ever giving two meanings to the same bytes.
//!
//! # Canonical form
//!
//! A logical object must have exactly one byte form, or it would have several identifiers.
//! So [`Object::from_bytes`] accepts only the bytes [`Object::to_bytes`] would write: on top
//! of the CBOR rules, a decoded object must re-encode to exactly its input. That rejects
//! fields written with an empty value (they must be omitted), unsorted or repeated entries,
//! and anything else a strict reading would let through.
//!
//! A changeset is checked so, by encoding it again. The nodes of trees and of lists of file
//! changes, which every reader of a stored tree decodes, are read straight from their bytes
//! instead, by decoders that accept nothing but that form as they read (see "Decoding" in
//! [`shard`](crate::shard)): the same bytes are accepted, without a value built first and an
//! encoding made after.
//!
//! Fields a reader doesn't know are rejected too, rather than skipped: a node can't vouch
//! for an object it can't fully check.

use std::fmt;

use crate::cbor::{self, DecodeError, Value};
use crate::changeset::ChangesetError;
use crate::id::{Id, Kind};
use crate::path::PathError;
use crate::shard::ShardError;
use crate::{Domain, Hash};

/// The current format version of every structured object type.
pub const FORMAT_VERSION: u8 = 1;

/// The type of a stored object. Its [tag](Self::tag) is the first byte of a structured
/// object, and the `tag` of a [frame](crate::frame).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ObjectType {
    /// The raw bytes of a file, stored whole.
    Content,
    /// A chunk of a large file, raw.
    Chunk,
    /// A [`Changeset`](crate::changeset::Changeset).
    Changeset,
    /// A [`TreeRoot`](crate::tree::TreeRoot): a whole small directory, or the root of a
    /// large one.
    Tree,
    /// A [`TreeShard`](crate::tree::TreeShard): a node of a large directory below its root.
    TreeShard,
    /// A [`FileChangeList`](crate::changeset::FileChangeList): a node of a long list of file
    /// changes.
    FileChangeList,
    /// A [`Conflict`](crate::conflict::Conflict): what the sides of a merge hold at a path
    /// where they disagree.
    Conflict,
}

impl ObjectType {
    /// The tag of this type. Tags are part of Urd's format: never reuse or change one.
    ///
    /// Reserved: `0x02` (the chunk list of a large file), and `0x30` and up (derived data).
    pub const fn tag(self) -> u8 {
        match self {
            Self::Content => 0x01,
            Self::Chunk => 0x03,
            Self::Changeset => 0x10,
            Self::FileChangeList => 0x11,
            Self::Conflict => 0x12,
            Self::Tree => 0x20,
            Self::TreeShard => 0x21,
        }
    }

    /// The type with this tag, if this version of Urd knows it.
    pub const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0x01 => Some(Self::Content),
            0x03 => Some(Self::Chunk),
            0x10 => Some(Self::Changeset),
            0x11 => Some(Self::FileChangeList),
            0x12 => Some(Self::Conflict),
            0x20 => Some(Self::Tree),
            0x21 => Some(Self::TreeShard),
            _ => None,
        }
    }

    /// The domain identifiers of this type are hashed in.
    pub const fn domain(self) -> Domain {
        match self {
            Self::Content => Domain::Content,
            Self::Chunk => Domain::Chunk,
            Self::Changeset => Domain::Changeset,
            Self::Tree => Domain::Tree,
            Self::TreeShard => Domain::TreeShard,
            Self::FileChangeList => Domain::FileChangeList,
            Self::Conflict => Domain::Conflict,
        }
    }

    /// Whether objects of this type are structured (envelope and CBOR) rather than raw.
    pub const fn has_envelope(self) -> bool {
        match self {
            Self::Content | Self::Chunk => false,
            Self::Changeset
            | Self::FileChangeList
            | Self::Conflict
            | Self::Tree
            | Self::TreeShard => true,
        }
    }

    /// The identifier, as a plain hash, of the object whose bytes are `bytes`. This is how
    /// a store checks an object it receives.
    pub fn hash(self, bytes: &[u8]) -> Hash {
        Hash::of(self.domain(), bytes)
    }
}

/// A structured object: a Rust value with exactly one byte form.
pub trait Object: Sized {
    /// The type of these objects.
    const TYPE: ObjectType;

    /// The kind of their identifiers.
    type Kind: Kind;

    /// The canonical bytes: envelope, then canonical CBOR.
    fn to_bytes(&self) -> Vec<u8>;

    /// Decodes canonical bytes, and checks the rules of the type.
    ///
    /// # Errors
    ///
    /// An [`ObjectError`] if `bytes` are not exactly what [`to_bytes`](Self::to_bytes)
    /// writes for some valid object.
    fn from_bytes(bytes: &[u8]) -> Result<Self, ObjectError>;

    /// The identifier: the hash of [`to_bytes`](Self::to_bytes) in the type's domain.
    fn id(&self) -> Id<Self::Kind> {
        Id::of(&self.to_bytes())
    }
}

/// Encodes a structured object of type `ty` whose fields are `value`.
pub(crate) fn encode(ty: ObjectType, value: &Value) -> Vec<u8> {
    let mut bytes = vec![ty.tag(), FORMAT_VERSION];
    bytes.extend(encode_value(value));
    bytes
}

/// Encodes a value built by an object type.
pub(crate) fn encode_value(value: &Value) -> Vec<u8> {
    match cbor::encode(value) {
        Ok(bytes) => bytes,
        // Object types build maps in increasing key order and nest a handful of levels deep:
        // they can't produce a value the encoder refuses.
        Err(error) => unreachable!("an object type built an invalid value: {error}"),
    }
}

/// Decodes a structured object of type `T`: checks the envelope, decodes the CBOR, reads the
/// fields with `from_value`, then checks that the result re-encodes to `bytes`.
pub(crate) fn decode<T: Object>(
    bytes: &[u8],
    from_value: impl FnOnce(Value) -> Result<T, ObjectError>,
) -> Result<T, ObjectError> {
    let payload = payload(bytes, T::TYPE)?;
    let object = from_value(cbor::decode(payload)?)?;
    if object.to_bytes() != bytes {
        return Err(ObjectError::NotCanonical);
    }
    Ok(object)
}

/// The CBOR payload of a structured object of type `ty`, once its envelope is checked.
pub(crate) fn payload(bytes: &[u8], ty: ObjectType) -> Result<&[u8], ObjectError> {
    let [tag, version, payload @ ..] = bytes else {
        return Err(ObjectError::Truncated);
    };
    if *tag != ty.tag() {
        return Err(ObjectError::WrongType {
            expected: ty,
            found: *tag,
        });
    }
    if *version != FORMAT_VERSION {
        return Err(ObjectError::UnknownVersion(*version));
    }
    Ok(payload)
}

/// Why bytes are not a valid object of the expected type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObjectError {
    /// Shorter than the two-byte envelope.
    Truncated,
    /// The tag is not the expected type's.
    WrongType {
        /// The type being decoded.
        expected: ObjectType,
        /// The tag found.
        found: u8,
    },
    /// A format version this version of Urd doesn't know.
    UnknownVersion(u8),
    /// The payload is not canonical CBOR.
    Cbor(DecodeError),
    /// A field that must be present is missing.
    MissingField {
        /// The record, such as `"changeset"`.
        what: &'static str,
        /// The field's key.
        key: u64,
    },
    /// A field this version of Urd doesn't know.
    UnknownField {
        /// The record, such as `"changeset"`.
        what: &'static str,
        /// The field's key.
        key: u64,
    },
    /// A value of the wrong type, length or range; the string names it.
    Malformed(&'static str),
    /// A path or name breaks the path rules.
    Path(PathError),
    /// The object decodes, but doesn't re-encode to the same bytes: a field that should
    /// have been omitted, entries out of order or repeated.
    NotCanonical,
    /// A changeset that breaks a rule of changesets.
    Changeset(ChangesetError),
    /// A node of a sharded map, or a flat map, that breaks a rule of sharded maps (see
    /// [`shard`](crate::shard)).
    Shard(ShardError),
}

impl From<DecodeError> for ObjectError {
    fn from(error: DecodeError) -> Self {
        Self::Cbor(error)
    }
}

impl From<PathError> for ObjectError {
    fn from(error: PathError) -> Self {
        Self::Path(error)
    }
}

impl From<ChangesetError> for ObjectError {
    fn from(error: ChangesetError) -> Self {
        Self::Changeset(error)
    }
}

impl From<ShardError> for ObjectError {
    fn from(error: ShardError) -> Self {
        Self::Shard(error)
    }
}

impl fmt::Display for ObjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("object shorter than its envelope"),
            Self::WrongType { expected, found } => write!(
                f,
                "expected a {expected:?} (tag {:#04x}), found tag {found:#04x}",
                expected.tag()
            ),
            Self::UnknownVersion(version) => write!(f, "unknown format version {version}"),
            Self::Cbor(error) => write!(f, "invalid CBOR: {error}"),
            Self::MissingField { what, key } => write!(f, "{what}: missing field {key}"),
            Self::UnknownField { what, key } => write!(f, "{what}: unknown field {key}"),
            Self::Malformed(what) => write!(f, "malformed {what}"),
            Self::Path(error) => write!(f, "invalid path: {error}"),
            Self::NotCanonical => f.write_str("not in canonical form"),
            Self::Changeset(error) => write!(f, "invalid changeset: {error}"),
            Self::Shard(error) => write!(f, "invalid sharded map: {error}"),
        }
    }
}

impl std::error::Error for ObjectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Cbor(error) => Some(error),
            Self::Path(error) => Some(error),
            Self::Changeset(error) => Some(error),
            Self::Shard(error) => Some(error),
            _ => None,
        }
    }
}
