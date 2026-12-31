//! 256-bit BLAKE3 hashes and hashing domains.
//!
//! Every object Urd stores is identified by the hash of its bytes. Two objects of
//! different kinds must never share an identifier, even if their bytes are equal, so
//! each kind hashes in its own [`Domain`]:
//!
//! - file contents ([`Domain::Content`]) use the **plain** BLAKE3 hash of their bytes;
//! - every other kind uses BLAKE3's **key derivation** mode
//!   (`blake3::derive_key(context, bytes)`) with the domain's [context string](Domain::context).
//!
//! The text form of a hash is exactly 64 lowercase hexadecimal characters.

use std::fmt;
use std::str::FromStr;
use std::sync::OnceLock;

use blake3::hazmat::{self, ContextKey, HasherExt};

/// A 256-bit BLAKE3 digest.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hash([u8; Hash::LEN]);

impl Hash {
    /// Length of a hash in bytes.
    pub const LEN: usize = 32;

    /// Wraps raw digest bytes.
    pub const fn from_bytes(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    /// The raw digest bytes.
    pub const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }

    /// Hashes `bytes` in `domain` (see the [module documentation](self)).
    pub fn of(domain: Domain, bytes: &[u8]) -> Self {
        let Some(context) = domain.context() else {
            return Self(*blake3::hash(bytes).as_bytes());
        };
        let mut hasher = blake3::Hasher::new_from_context_key(&context_key(domain, context));
        hasher.update(bytes);
        Self(*hasher.finalize().as_bytes())
    }
}

/// The key of `context`, the context of `domain`, for `blake3::derive_key(context, bytes)`:
/// derived once per domain rather than at each hash.
fn context_key(domain: Domain, context: &'static str) -> ContextKey {
    static KEYS: [OnceLock<ContextKey>; 8] = [const { OnceLock::new() }; 8];
    match KEYS.get(domain as usize) {
        Some(key) => *key.get_or_init(|| hazmat::hash_derive_key_context(context)),
        None => hazmat::hash_derive_key_context(context),
    }
}

/// A hash of bytes given a piece at a time: [`Hash::of`] the pieces one after the other,
/// for bytes that are never held whole, such as the changes of a long list as they are read.
pub(crate) struct Hasher(blake3::Hasher);

impl Hasher {
    /// A hash in `domain` of nothing yet.
    pub(crate) fn new(domain: Domain) -> Self {
        Self(match domain.context() {
            None => blake3::Hasher::new(),
            Some(context) => blake3::Hasher::new_from_context_key(&context_key(domain, context)),
        })
    }

    /// Adds `bytes` after those given before.
    pub(crate) fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    /// The hash of every piece given, in order.
    pub(crate) fn finish(&self) -> Hash {
        Hash(*self.0.finalize().as_bytes())
    }
}

/// Formats the hash as 64 lowercase hexadecimal characters, written at once: a listing of
/// many ids writes one each.
impl fmt::Display for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let digit = |nibble: u8| match nibble {
            0..=9 => b'0' + nibble,
            _ => b'a' + nibble - 10,
        };
        let mut text = [0u8; 2 * Self::LEN];
        let (pairs, _) = text.as_chunks_mut::<2>();
        for (pair, byte) in pairs.iter_mut().zip(self.0) {
            *pair = [digit(byte >> 4), digit(byte & 0x0f)];
        }
        f.write_str(std::str::from_utf8(&text).map_err(|_| fmt::Error)?)
    }
}

/// Formats the hash as `Hash(<64 lowercase hex characters>)`.
impl fmt::Debug for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Hash({self})")
    }
}

/// Parses exactly 64 **lowercase** hexadecimal characters.
///
/// The length (in bytes) is checked first, then the characters from left to right.
impl FromStr for Hash {
    type Err = ParseHashError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.len() != 2 * Self::LEN {
            return Err(Self::Err::WrongLength(s.len()));
        }

        let mut bytes = [0u8; Self::LEN];
        let (pairs, _) = s.as_bytes().as_chunks::<2>();

        for (i, (out, &[h, l])) in bytes.iter_mut().zip(pairs).enumerate() {
            let hi = hex_digit(h).ok_or(ParseHashError::InvalidChar { position: 2 * i })?;
            let lo = hex_digit(l).ok_or(ParseHashError::InvalidChar {
                position: 2 * i + 1,
            })?;

            *out = hi << 4 | lo;
        }

        Ok(Self(bytes))
    }
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// Why a string is not a valid [`Hash`](struct@Hash).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseHashError {
    /// The input is not 64 **bytes** long (the length found is given).
    WrongLength(usize),
    /// The byte at this position is not a lowercase hexadecimal digit (`0-9`, `a-f`).
    InvalidChar {
        /// Byte offset of the first invalid byte.
        position: usize,
    },
}

impl fmt::Display for ParseHashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongLength(len) => {
                write!(
                    f,
                    "a hash is {} hex characters, got {len} bytes",
                    2 * Hash::LEN
                )
            }
            Self::InvalidChar { position } => {
                write!(f, "invalid hex character at byte {position}")
            }
        }
    }
}

impl std::error::Error for ParseHashError {}

/// The kind of object being hashed. Each kind hashes in its own domain, so identifiers of
/// different kinds can never collide.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Domain {
    /// Raw file contents.
    Content,
    /// A chunk of a large file.
    Chunk,
    /// A changeset.
    Changeset,
    /// A directory tree.
    Tree,
    /// The file changes of a changeset, apart from its parents and metadata: what the
    /// changeset does, wherever it sits in history.
    Patch,
    /// A shard of a large directory (see [`shard`](crate::shard)).
    TreeShard,
    /// A node of a long list of file changes (see [`shard`](crate::shard)).
    FileChangeList,
    /// A conflict: what two sides hold at a path where they disagree (see
    /// [`conflict`](crate::conflict)).
    Conflict,
}

impl Domain {
    /// The BLAKE3 key-derivation context of this domain, or `None` for
    /// [`Domain::Content`], which uses the plain BLAKE3 hash.
    ///
    /// These strings are part of Urd's format: changing one changes every identifier of
    /// that kind. Never edit them; add a new domain instead.
    pub const fn context(self) -> Option<&'static str> {
        match self {
            Self::Content => None,
            Self::Chunk => Some("urd v1 chunk"),
            Self::Changeset => Some("urd v1 changeset"),
            Self::Tree => Some("urd v1 tree"),
            Self::Patch => Some("urd v1 patch"),
            Self::TreeShard => Some("urd v1 tree shard"),
            Self::FileChangeList => Some("urd v1 file changes"),
            Self::Conflict => Some("urd v1 conflict"),
        }
    }

    /// The display name of this domain, such as `Tree` (which a `TreeId`'s `Debug` output
    /// is built from).
    ///
    /// Unlike the [context](Self::context), it is not part of the format: changing it
    /// changes no identifier.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Content => "Content",
            Self::Chunk => "Chunk",
            Self::Changeset => "Changeset",
            Self::Tree => "Tree",
            Self::Patch => "Patch",
            Self::TreeShard => "TreeShard",
            Self::FileChangeList => "FileChangeList",
            Self::Conflict => "Conflict",
        }
    }
}
