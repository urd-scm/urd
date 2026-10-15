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

#![expect(
    unused_variables,
    reason = "skeleton: the compiler reports this once the todo!() bodies are implemented; then delete this line"
)]

use std::fmt;
use std::str::FromStr;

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
        todo!("hash `bytes` in `domain`")
    }
}

/// Formats the hash as 64 lowercase hexadecimal characters.
impl fmt::Display for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        todo!("lowercase hex")
    }
}

/// Formats the hash as `Hash(<64 lowercase hex characters>)`.
impl fmt::Debug for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        todo!("Hash(<hex>)")
    }
}

/// Parses exactly 64 **lowercase** hexadecimal characters.
///
/// The length (in bytes) is checked first, then the characters from left to right.
impl FromStr for Hash {
    type Err = ParseHashError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        todo!("parse lowercase hex")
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
        }
    }
}
