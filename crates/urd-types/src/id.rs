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

use std::{cmp::Ordering, fmt, hash::Hasher, marker::PhantomData, str::FromStr};

use crate::{Domain, Hash, hash::ParseHashError};

/// The identifier of an object of kind `K`: a [`Hash`](struct@Hash) tagged, at the type
/// level only, with the kind of object it names.
///
/// Prefer the aliases ([`ContentId`], [`ChunkId`], [`ChangesetId`], [`TreeId`]) to naming
/// `Id<K>` directly.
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
}
