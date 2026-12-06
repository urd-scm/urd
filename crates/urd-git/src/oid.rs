//! The id of a git object, and the kinds of objects.
//!
//! The id of an object is the SHA-1 of a header and the object's bytes:
//!
//! ```text
//! <kind> <length in decimal>\0<bytes>
//! ```
//!
//! where the kind is `blob`, `tree`, `commit` or `tag` ([`Kind`]). [`oid`] hashes an object
//! held whole; a [`Hasher`] is fed it in pieces, for a length said first, so that a large
//! file is hashed as it is read, never copied.
//!
//! # Collision attacks
//!
//! SHA-1 is broken: two inputs with the same SHA-1 can be made at a cost within reach. Git
//! computes it with the detection of the known collision attacks, which sees, block by
//! block, whether the input is half of such a pair, and refuses such an input. So does this
//! module, with the same detection from the crate `sha1-checked`: an object in which an
//! attack is detected has no id here, only a [`CollisionAttack`]. The odds that an honest
//! input looks like one are negligible.
//!
//! # The text of an id
//!
//! Forty hexadecimal digits. Git reads digits of either case and writes lower case; so do
//! [`Oid::from_hex`] and the [`Display`](fmt::Display) of an id.
//!
//! Repositories whose ids are SHA-256 are not supported. An [`Oid`] is an opaque value, not
//! twenty loose bytes, so that it can hold another length one day.

use std::fmt;
use std::io;
use std::str::FromStr;

use sha1_checked::{CollisionResult, Digest as _, Sha1};

/// The id of a git object: the SHA-1 of its header and its bytes. Ordered by its bytes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Oid([u8; SHA1_LEN]);

/// The length of a SHA-1, in bytes.
pub(crate) const SHA1_LEN: usize = 20;

impl Oid {
    /// The id whose SHA-1 is `bytes`.
    pub const fn from_sha1(bytes: [u8; SHA1_LEN]) -> Self {
        Self(bytes)
    }

    /// The bytes of the id, as a tree holds them.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Whether this is the null id, all zeros, which git uses for "no object" and which
    /// no object has.
    pub fn is_null(&self) -> bool {
        self.0 == [0; SHA1_LEN]
    }

    /// Reads forty hexadecimal digits, of either case.
    ///
    /// # Errors
    ///
    /// [`ParseOidError::WrongLength`] if `hex` is not forty bytes long, checked first, then
    /// [`ParseOidError::InvalidChar`] at the first byte that is not a hexadecimal digit.
    pub fn from_hex(hex: &[u8]) -> Result<Self, ParseOidError> {
        if hex.len() != 2 * SHA1_LEN {
            return Err(ParseOidError::WrongLength(hex.len()));
        }
        let mut bytes = [0; SHA1_LEN];
        for (i, out) in bytes.iter_mut().enumerate() {
            let digit = |position: usize| {
                hex.get(position)
                    .and_then(|&byte| hex_value(byte))
                    .ok_or(ParseOidError::InvalidChar { position })
            };
            *out = digit(2 * i)? << 4 | digit(2 * i + 1)?;
        }
        Ok(Self(bytes))
    }
}

/// The value of a hexadecimal digit of either case.
fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Formats the id as forty lowercase hexadecimal digits.
impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

/// Formats the id as `Oid(<forty lowercase hexadecimal digits>)`.
impl fmt::Debug for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Oid({self})")
    }
}

/// Reads forty hexadecimal digits of either case: see [`Oid::from_hex`].
impl FromStr for Oid {
    type Err = ParseOidError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_hex(s.as_bytes())
    }
}

/// Why text is not the id of an object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseOidError {
    /// The text is not forty bytes long (the length found is given).
    WrongLength(usize),
    /// The byte at this position is not a hexadecimal digit.
    InvalidChar {
        /// The offset of the first byte that is not a digit.
        position: usize,
    },
}

impl fmt::Display for ParseOidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongLength(len) => {
                write!(f, "an id is {} hex digits, got {len} bytes", 2 * SHA1_LEN)
            }
            Self::InvalidChar { position } => {
                write!(f, "not a hex digit at byte {position} of an id")
            }
        }
    }
}

impl std::error::Error for ParseOidError {}

/// The kind of a git object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// The contents of a file, or the target of a symbolic link.
    Blob,
    /// A directory: names, modes and ids.
    Tree,
    /// A commit: a tree, its parents, who made it and why.
    Commit,
    /// An annotated tag: a name given to an object, with a message.
    Tag,
}

impl Kind {
    /// The name git writes for this kind, in the header of an object and in a tag.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Blob => "blob",
            Self::Tree => "tree",
            Self::Commit => "commit",
            Self::Tag => "tag",
        }
    }

    /// The kind whose name is exactly `name`, if there is one.
    pub fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            b"blob" => Some(Self::Blob),
            b"tree" => Some(Self::Tree),
            b"commit" => Some(Self::Commit),
            b"tag" => Some(Self::Tag),
            _ => None,
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The id of the object of kind `kind` whose bytes are `bytes`.
///
/// # Errors
///
/// [`CollisionAttack`] if the object is half of a known collision attack on SHA-1.
pub fn oid(kind: Kind, bytes: &[u8]) -> Result<Oid, CollisionAttack> {
    let mut hasher = Hasher::new(kind, bytes.len() as u64);
    hasher.update(bytes);
    hasher.sha1()
}

/// The id of an object fed in pieces, for a length said first.
///
/// The header of the object is hashed when the hasher is made, so the length must be known
/// before the bytes are: [`finish`](Self::finish) refuses if the bytes fed are not that
/// many. It is also an [`io::Write`], to copy a file into.
#[derive(Clone)]
pub struct Hasher {
    sha: Sha1,
    said: u64,
    fed: u64,
}

impl Hasher {
    /// A hasher for an object of kind `kind` and `len` bytes.
    pub fn new(kind: Kind, len: u64) -> Self {
        let mut sha = Sha1::new();
        sha.update(kind.name().as_bytes());
        sha.update(b" ");
        sha.update(len.to_string().as_bytes());
        sha.update(b"\0");
        Self {
            sha,
            said: len,
            fed: 0,
        }
    }

    /// Feeds the next bytes of the object.
    pub fn update(&mut self, bytes: &[u8]) {
        self.sha.update(bytes);
        self.fed = self.fed.saturating_add(bytes.len() as u64);
    }

    /// The id of the object.
    ///
    /// # Errors
    ///
    /// [`HashError::Length`] if the bytes fed are not as many as said, and
    /// [`HashError::CollisionAttack`] if the object is half of a known collision attack.
    pub fn finish(self) -> Result<Oid, HashError> {
        if self.fed != self.said {
            return Err(HashError::Length {
                said: self.said,
                fed: self.fed,
            });
        }
        Ok(self.sha1()?)
    }

    /// The SHA-1 of what was fed, header included, whatever its length.
    fn sha1(self) -> Result<Oid, CollisionAttack> {
        finish(self.sha)
    }
}

/// The id from a finished SHA-1, or the error if an attack was detected in its input.
fn finish(sha: Sha1) -> Result<Oid, CollisionAttack> {
    match sha.try_finalize() {
        CollisionResult::Ok(digest) => Ok(Oid(digest.into())),
        // A mitigated result is a hash of another input, which git never gives either.
        CollisionResult::Mitigated(_) | CollisionResult::Collision(_) => Err(CollisionAttack),
    }
}

impl fmt::Debug for Hasher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hasher")
            .field("said", &self.said)
            .field("fed", &self.fed)
            .finish_non_exhaustive()
    }
}

/// Feeds the hasher; never fails.
impl io::Write for Hasher {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// An object in which a known collision attack on SHA-1 is detected: it has no id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CollisionAttack;

impl fmt::Display for CollisionAttack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the object is part of a collision attack on SHA-1")
    }
}

impl std::error::Error for CollisionAttack {}

/// Why a [`Hasher`] gives no id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashError {
    /// The bytes fed are not as many as said when the hasher was made.
    Length {
        /// The length said.
        said: u64,
        /// The number of bytes fed.
        fed: u64,
    },
    /// The object is part of a known collision attack on SHA-1.
    CollisionAttack,
}

impl From<CollisionAttack> for HashError {
    fn from(_: CollisionAttack) -> Self {
        Self::CollisionAttack
    }
}

impl fmt::Display for HashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Length { said, fed } => {
                write!(f, "an object of {said} bytes was said, {fed} were given")
            }
            Self::CollisionAttack => CollisionAttack.fmt(f),
        }
    }
}

impl std::error::Error for HashError {}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first 320 bytes of `shattered-1.pdf`, from the first collision of SHA-1 found in
    /// practice (Stevens, Bursztein, Karpman, Albertini, Markov: *The first collision for
    /// full SHA-1*, CRYPTO 2017): a prefix of three blocks, then the two blocks of the
    /// attack. The whole file's SHA-1 is `38762cf7f55934b34d179ae6a4c80cadccbb7f0a`, as is
    /// that of `shattered-2.pdf`, which differs from it in those two blocks.
    ///
    /// Git hashes an object after its header, which moves these bytes off the blocks of
    /// SHA-1: no object of git can hold this attack, only the raw hash can be shown it.
    const SHATTERED_PREFIX: &str = "\
        255044462d312e330a25e2e3cfd30a0a0a312030206f626a0a3c3c2f57696474\
        682032203020522f4865696768742033203020522f547970652034203020522f\
        537562747970652035203020522f46696c7465722036203020522f436f6c6f72\
        53706163652037203020522f4c656e6774682038203020522f42697473506572\
        436f6d706f6e656e7420383e3e0a73747265616d0affd8fffe00245348412d31\
        20697320646561642121212121852fec092339759c39b1a1c63c4c97e1fffe01\
        7346dc9166b67e118f029ab621b2560ff9ca67cca8c7f85ba84c79030c2b3de2\
        18f86db3a90901d5df45c14f26fedfb3dc38e96ac22fe7bd728f0e45bce046d2\
        3c570feb141398bb552ef5a0a82be331fea48037b8b5d71f0e332edf93ac3500\
        eb4ddc0decc1a864790c782c76215660dd309791d06bd0af3f98cda4bc4629b1";

    fn shattered_prefix() -> Vec<u8> {
        let hex = SHATTERED_PREFIX.as_bytes();
        hex.chunks(2)
            .map(|pair| hex_value(pair[0]).unwrap() << 4 | hex_value(pair[1]).unwrap())
            .collect()
    }

    #[test]
    fn an_attack_has_no_id() {
        let bytes = shattered_prefix();
        assert_eq!(bytes.len(), 320);
        let mut sha = Sha1::new();
        sha.update(&bytes);
        assert_eq!(finish(sha), Err(CollisionAttack));

        // Without the blocks of the attack, the same prefix has an id.
        let mut sha = Sha1::new();
        sha.update(&bytes[..192]);
        assert!(finish(sha).is_ok());
    }

    #[test]
    fn the_detection_sees_the_attack_whatever_the_pieces() {
        let bytes = shattered_prefix();
        for size in [1, 7, 64, 100] {
            let mut sha = Sha1::new();
            for piece in bytes.chunks(size) {
                sha.update(piece);
            }
            assert_eq!(finish(sha), Err(CollisionAttack), "pieces of {size}");
        }
    }
}
