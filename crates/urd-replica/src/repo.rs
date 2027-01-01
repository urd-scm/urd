//! The key of a repository on the store nodes.

use std::fmt;
use std::str::FromStr;

/// The key of a repository on the store nodes: the repository's permanent id, 16 bytes, as
/// the server draws it when it makes the repository. Names change; this does not. A store
/// node keeps each repository in a folder named by it, 32 hexadecimal digits.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepoKey([u8; 16]);

impl RepoKey {
    /// The length of a key, in bytes.
    pub const LEN: usize = 16;

    /// The key whose bytes are `bytes`.
    pub const fn from_bytes(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    /// Its bytes.
    pub const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }
}

impl fmt::Display for RepoKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for RepoKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RepoKey({self})")
    }
}

/// Why a text is not a [`RepoKey`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidRepoKey;

impl fmt::Display for InvalidRepoKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a repository's key is 32 hexadecimal digits in lower case")
    }
}

impl std::error::Error for InvalidRepoKey {}

impl FromStr for RepoKey {
    type Err = InvalidRepoKey;

    /// Reads 32 hexadecimal digits in lower case, as [`Display`](fmt::Display) writes them.
    fn from_str(text: &str) -> Result<Self, InvalidRepoKey> {
        let digits = text.as_bytes();
        if digits.len() != 2 * Self::LEN {
            return Err(InvalidRepoKey);
        }
        let mut bytes = [0; Self::LEN];
        let (pairs, _) = digits.as_chunks::<2>();
        for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
            *byte = (digit(*high)? << 4) | digit(*low)?;
        }
        Ok(Self(bytes))
    }
}

/// The value of a hexadecimal digit in lower case.
fn digit(byte: u8) -> Result<u8, InvalidRepoKey> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(InvalidRepoKey),
    }
}
