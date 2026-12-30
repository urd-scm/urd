//! Typed identifiers.
//!
//! An identifier is a [`Hash`](struct@Hash) that knows which kind of object it names. Each
//! kind, hashed in its own [`Domain`], is a distinct type, so passing a tree id where a
//! changeset id is expected is a compile error. In memory, an identifier is just its hash.
//!
//! An identifier displays as the plain hex of its hash and parses back from it; its `Debug`
//! output also names the kind, as in `TreeId(<hex>)`.
//!
//! ```
//! use urd_types::id::{ChangesetId, TreeId};
//!
//! let cs = ChangesetId::of(b"same bytes");
//! let tree = TreeId::of(b"same bytes");
//! assert_ne!(cs.hash(), tree.hash());
//! ```
//!
//! Mixing kinds does not compile:
//!
//! ```compile_fail
//! use urd_types::id::{ChangesetId, TreeId};
//!
//! fn wants_tree(_: TreeId) {}
//! wants_tree(ChangesetId::of(b"a changeset"));
//! ```
//!
//! [`ChangeId`] is the exception: it names a logical change across rebases, and is random,
//! not a hash.
//!
//! A person rarely writes a whole id: an [`IdPrefix`] is the start of one, and names every id
//! whose text starts with it.

use std::{cmp::Ordering, fmt, hash::Hasher, marker::PhantomData, str::FromStr};

use crate::{Domain, Hash, hash::ParseHashError};

/// The identifier of an object of kind `K`: a [`Hash`](struct@Hash) tagged, at the type
/// level only, with the kind of object it names.
///
/// Prefer the aliases ([`ContentId`], [`ChunkId`], [`ChangesetId`], [`TreeId`],
/// [`PatchId`], [`TreeShardId`], [`FileChangeListId`], [`ConflictId`]) to naming `Id<K>`
/// directly.
pub struct Id<K: Kind>(Hash, PhantomData<K>);

impl<K: Kind> Id<K> {
    /// Hashes `bytes` in the domain of this kind.
    ///
    /// For structured objects (trees, changesets), `bytes` must be the object's canonical
    /// encoding, so that every machine computes the same identifier.
    pub fn of(bytes: &[u8]) -> Self {
        Self(Hash::of(K::DOMAIN, bytes), PhantomData)
    }

    /// Tags an existing hash as an identifier of this kind.
    ///
    /// Nothing is hashed or checked: the caller vouches that `hash` names an object of this
    /// kind.
    pub const fn from_hash(hash: Hash) -> Self {
        Self(hash, PhantomData)
    }

    /// The hash this identifier wraps.
    pub const fn hash(&self) -> Hash {
        self.0
    }
}

// The traits below are written by hand because `#[derive]` would also require them of `K`,
// which an id never holds a value of: generic code over `Id<K>` would then need bounds
// such as `K: Copy + Ord` instead of just `K: Kind`.

impl<K: Kind> Clone for Id<K> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K: Kind> Copy for Id<K> {}

impl<K: Kind> PartialEq for Id<K> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<K: Kind> Eq for Id<K> {}

impl<K: Kind> PartialOrd for Id<K> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Orders identifiers like their hashes.
impl<K: Kind> Ord for Id<K> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

impl<K: Kind> std::hash::Hash for Id<K> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

/// Formats the identifier as `<Kind>Id(<hex>)`, for example `TreeId(…)`.
impl<K: Kind> fmt::Debug for Id<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}Id({})", K::DOMAIN.name(), self)
    }
}

/// Formats the identifier as the text form of its hash, with nothing added.
impl<K: Kind> fmt::Display for Id<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Parses the text form of a hash, with the same rules and errors as [`Hash`](struct@Hash).
///
/// The text carries no kind: it comes from the type being parsed into, as with
/// [`Id::from_hash`].
impl<K: Kind> FromStr for Id<K> {
    type Err = ParseHashError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse().map(Self::from_hash)
    }
}

/// A kind of object that has identifiers.
///
/// Each kind is a marker type, used only as the `K` of [`Id<K>`]; its implementation says
/// which [`Domain`] identifiers of that kind are hashed in.
pub trait Kind {
    /// The domain this kind's objects are hashed in.
    const DOMAIN: Domain;
}

/// Declares the kinds of identifiers: for each one, a marker type implementing [`Kind`] and
/// a public alias of [`Id`].
///
/// An alias must be named after its domain followed by `Id`, because that is the name its
/// `Debug` output uses.
macro_rules! kinds {
    ($(
        $(#[$attr:meta])*
        $domain:ident => $kind:ident, $id:ident;
    )*) => {$(
        #[doc = concat!("The kind of [`", stringify!($id), "`].")]
        pub enum $kind {}

        impl Kind for $kind {
            const DOMAIN: Domain = Domain::$domain;
        }

        $(#[$attr])*
        pub type $id = Id<$kind>;
    )*};
}

kinds! {
    /// Identifies the raw contents of a file.
    Content => ContentKind, ContentId;
    /// Identifies a chunk of a large file.
    Chunk => ChunkKind, ChunkId;
    /// Identifies a changeset.
    Changeset => ChangesetKind, ChangesetId;
    /// Identifies a directory tree.
    Tree => TreeKind, TreeId;
    /// Identifies what a changeset does: its file changes, apart from its parents and
    /// metadata. A clean rebase keeps it.
    Patch => PatchKind, PatchId;
    /// Identifies a shard of a large directory: a node of its layout below the root, which
    /// only the directory's [`TreeId`] names as a whole.
    TreeShard => TreeShardKind, TreeShardId;
    /// Identifies a node of a long list of file changes: the list of the changes below it.
    FileChangeList => FileChangeListKind, FileChangeListId;
    /// Identifies a conflict: what the two sides of a merge hold at a path where they
    /// disagree, which a workspace keeps until it is resolved.
    Conflict => ConflictKind, ConflictId;
}

/// The identity of a logical change, kept across rebases and amends: 16 random bytes,
/// chosen when the change is first created.
///
/// Its text form is 32 letters from `z` to `k`: each hex digit `d` of the bytes is written
/// as the letter `'z' - d`, so a change id can never be mistaken for a hash.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChangeId([u8; ChangeId::LEN]);

impl ChangeId {
    /// Length of a change id in bytes.
    pub const LEN: usize = 16;

    /// Wraps 16 bytes, which should be random.
    pub const fn from_bytes(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    /// The raw bytes.
    pub const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }
}

/// The letter for each hex digit, from `0` to `f`.
const CHANGE_ID_LETTERS: &[u8; 16] = b"zyxwvutsrqponmlk";

/// Formats the id as 32 letters from `z` to `k`.
impl fmt::Display for ChangeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let letter = |digit: u8| char::from(CHANGE_ID_LETTERS[usize::from(digit)]);
        self.0
            .iter()
            .try_for_each(|b| write!(f, "{}{}", letter(b >> 4), letter(b & 0x0f)))
    }
}

/// Formats the id as `ChangeId(<letters>)`.
impl fmt::Debug for ChangeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ChangeId({self})")
    }
}

/// Parses exactly 32 letters from `z` to `k`.
///
/// The length (in bytes) is checked first, then the characters from left to right.
impl FromStr for ChangeId {
    type Err = ParseChangeIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.len() != 2 * Self::LEN {
            return Err(ParseChangeIdError::WrongLength(s.len()));
        }
        let digit = |position: usize| {
            let letter = s.as_bytes()[position];
            match letter {
                b'k'..=b'z' => Ok(b'z' - letter),
                _ => Err(ParseChangeIdError::InvalidChar { position }),
            }
        };
        let mut bytes = [0u8; Self::LEN];
        for (i, out) in bytes.iter_mut().enumerate() {
            *out = digit(2 * i)? << 4 | digit(2 * i + 1)?;
        }
        Ok(Self(bytes))
    }
}

/// Why a string is not a valid [`ChangeId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseChangeIdError {
    /// The input is not 32 **bytes** long (the length found is given).
    WrongLength(usize),
    /// The byte at this position is not a letter from `k` to `z`.
    InvalidChar {
        /// Byte offset of the first invalid byte.
        position: usize,
    },
}

impl fmt::Display for ParseChangeIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongLength(len) => write!(
                f,
                "a change id is {} letters, got {len} bytes",
                2 * ChangeId::LEN
            ),
            Self::InvalidChar { position } => {
                write!(f, "invalid change id letter at byte {position}")
            }
        }
    }
}

impl std::error::Error for ParseChangeIdError {}

/// The start of the text form of an id: 1 to 64 hex digits, so that it may end in the middle
/// of a byte. It names every id whose text starts with it.
///
/// It is made from text, of either case, and printed in lowercase. The ids it names are those
/// from [`IdPrefix::first`] to [`IdPrefix::last`], in the order of hashes, with nothing else
/// between: a store finds them all by a scan of its keys in order.
///
/// ```
/// use urd_types::Hash;
/// use urd_types::id::IdPrefix;
///
/// let prefix: IdPrefix = "5A3".parse()?;
/// assert_eq!(prefix.to_string(), "5a3");
/// assert!(prefix.matches(&prefix.first()) && prefix.matches(&prefix.last()));
/// assert!(!prefix.matches(&Hash::from_bytes([0x5a; 32])));
/// # Ok::<(), urd_types::id::ParseIdPrefixError>(())
/// ```
///
/// How short a prefix may be is the caller's rule: a single digit is a prefix, which names a
/// sixteenth of all ids.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct IdPrefix {
    /// The digits, two per byte, the first in the high half. Every digit past `digits` is
    /// zero, so that two equal prefixes have equal fields.
    bytes: [u8; Hash::LEN],
    /// How many hex digits: 1 to [`IdPrefix::MAX_DIGITS`].
    digits: u8,
}

impl IdPrefix {
    /// The most digits a prefix has: those of a whole hash.
    pub const MAX_DIGITS: usize = 2 * Hash::LEN;

    /// How many hex digits it has: 1 to [`IdPrefix::MAX_DIGITS`].
    pub const fn digits(&self) -> usize {
        self.digits as usize
    }

    /// Whether the text of `hash` starts with this prefix.
    pub fn matches(&self, hash: &Hash) -> bool {
        let (whole, half) = self.split();
        let bytes = hash.as_bytes();
        bytes[..whole] == self.bytes[..whole]
            && (!half || bytes[whole] >> 4 == self.bytes[whole] >> 4)
    }

    /// The smallest hash it names: its digits, then zeros.
    pub const fn first(&self) -> Hash {
        Hash::from_bytes(self.bytes)
    }

    /// The largest hash it names: its digits, then `f`s.
    pub fn last(&self) -> Hash {
        let (whole, half) = self.split();
        let mut bytes = self.bytes;
        let mut rest = whole;
        if half {
            bytes[whole] |= 0x0f;
            rest += 1;
        }
        bytes[rest..].fill(0xff);
        Hash::from_bytes(bytes)
    }

    /// How many whole bytes the digits fill, and whether a half byte follows them.
    fn split(&self) -> (usize, bool) {
        (self.digits() / 2, !self.digits().is_multiple_of(2))
    }
}

/// Formats the prefix as its digits, in lowercase.
impl fmt::Display for IdPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (0..self.digits()).try_for_each(|i| {
            let byte = self.bytes[i / 2];
            let digit = if i.is_multiple_of(2) {
                byte >> 4
            } else {
                byte & 0x0f
            };
            write!(f, "{digit:x}")
        })
    }
}

/// Formats the prefix as `IdPrefix(<digits>)`.
impl fmt::Debug for IdPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "IdPrefix({self})")
    }
}

/// Parses 1 to 64 hexadecimal digits, of either case.
///
/// The length (in bytes) is checked first, then the characters from left to right.
impl FromStr for IdPrefix {
    type Err = ParseIdPrefixError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.is_empty() {
            return Err(ParseIdPrefixError::Empty);
        }
        let digits = u8::try_from(s.len())
            .ok()
            .filter(|&len| usize::from(len) <= Self::MAX_DIGITS)
            .ok_or(ParseIdPrefixError::TooLong(s.len()))?;
        let mut bytes = [0u8; Hash::LEN];
        for (position, byte) in s.bytes().enumerate() {
            let digit = hex_digit(byte).ok_or(ParseIdPrefixError::InvalidChar { position })?;
            let shift = if position.is_multiple_of(2) { 4 } else { 0 };
            bytes[position / 2] |= digit << shift;
        }
        Ok(Self { bytes, digits })
    }
}

/// The value of a hexadecimal digit of either case.
fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Why a string is not a valid [`IdPrefix`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseIdPrefixError {
    /// The input is empty.
    Empty,
    /// The input is longer than 64 **bytes** (the length found is given).
    TooLong(usize),
    /// The byte at this position is not a hexadecimal digit (`0-9`, `a-f`, `A-F`).
    InvalidChar {
        /// Byte offset of the first invalid byte.
        position: usize,
    },
}

impl fmt::Display for ParseIdPrefixError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("an id prefix has at least one hex digit"),
            Self::TooLong(len) => write!(
                f,
                "an id prefix has at most {} hex digits, got {len} bytes",
                IdPrefix::MAX_DIGITS
            ),
            Self::InvalidChar { position } => write!(f, "invalid hex digit at byte {position}"),
        }
    }
}

impl std::error::Error for ParseIdPrefixError {}
