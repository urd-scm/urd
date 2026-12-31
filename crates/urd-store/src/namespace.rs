//! Where a store keeps an object: the public namespace, the namespace of a region, or one of
//! those two inside a bubble.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use urd_types::object::ObjectType;

use crate::BubbleId;

/// The namespace an object is put in and read from: [`Public`](Self::Public), which every
/// reader of the repository reads; the namespace of a [region](RegionId), which protects
/// the file contents of a folder; or one of those two inside a [bubble](BubbleId), which
/// holds the unlanded work of one workspace.
///
/// Only the bytes of files live in a region: [contents](ObjectType::Content) and
/// [chunks](ObjectType::Chunk), and the [conflicts](ObjectType::Conflict) that name them
/// ([`admits`](Self::admits)). Every other object (trees,
/// changesets, lists of file changes) is public, and so are records. Ids never depend on
/// the namespace: the same bytes have the same id in every one, and each namespace that
/// holds them holds its own copy.
///
/// A bubble has the two kinds of namespaces too: [`Bubble`](Self::Bubble), the public part
/// of a workspace's work, which admits every type, and
/// [`BubbleRegion`](Self::BubbleRegion), the bytes of a region's files in it, which admits
/// what a region admits. So a region keeps its rights inside a bubble: its files' bytes
/// are never in the bubble's public part. The namespaces outside every bubble are the
/// **permanent** ones: what landed, and what was written before bubbles.
///
/// ```
/// use urd_store::{BubbleId, Namespace, RegionId};
/// use urd_types::object::ObjectType;
///
/// let region = Namespace::Region(RegionId::new("secrets")?);
/// assert!(region.admits(ObjectType::Content));
/// assert!(!region.admits(ObjectType::Tree));
/// assert!(Namespace::PUBLIC.admits(ObjectType::Tree));
/// assert_eq!(region.to_string(), "region secrets");
///
/// let bubble = BubbleId::from_bytes([7; 16]);
/// let inside = region.in_bubble(bubble);
/// assert_eq!(inside.bubble(), Some(&bubble));
/// assert_eq!(inside.region(), region.region());
/// assert!(!inside.admits(ObjectType::Tree));
/// assert_eq!(inside.permanent(), region);
/// assert!(Namespace::PUBLIC.in_bubble(bubble).admits(ObjectType::Tree));
/// # Ok::<(), urd_store::InvalidRegionId>(())
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Namespace {
    /// The public namespace: every object a repository held before regions, and every
    /// object but the contents of a region's files.
    #[default]
    Public,
    /// The namespace of a region.
    Region(RegionId),
    /// The public part of a bubble: every object of a workspace's work but the contents of
    /// a region's files.
    Bubble(BubbleId),
    /// The namespace of a region inside a bubble: the contents of the region's files that
    /// a workspace's work holds.
    BubbleRegion(BubbleId, RegionId),
}

impl Namespace {
    /// The public namespace, borrowed for as long as needed.
    pub const PUBLIC: &'static Self = &Self::Public;

    /// The region, if it is a region's namespace, in a bubble or not.
    pub fn region(&self) -> Option<&RegionId> {
        match self {
            Self::Public | Self::Bubble(_) => None,
            Self::Region(region) | Self::BubbleRegion(_, region) => Some(region),
        }
    }

    /// The bubble, if it is one of a bubble's namespaces.
    pub fn bubble(&self) -> Option<&BubbleId> {
        match self {
            Self::Public | Self::Region(_) => None,
            Self::Bubble(bubble) | Self::BubbleRegion(bubble, _) => Some(bubble),
        }
    }

    /// Whether it is the public namespace.
    pub const fn is_public(&self) -> bool {
        matches!(self, Self::Public)
    }

    /// Whether objects of type `ty` may live in it: every type in the public namespace and
    /// in a bubble's public part, only the bytes of files (contents and chunks) and the
    /// conflicts between them in a region's, in a bubble or not.
    pub const fn admits(&self, ty: ObjectType) -> bool {
        match self {
            Self::Public | Self::Bubble(_) => true,
            Self::Region(_) | Self::BubbleRegion(..) => matches!(
                ty,
                ObjectType::Content | ObjectType::Chunk | ObjectType::Conflict
            ),
        }
    }

    /// The namespace of a region named `region`, or the public one for `None`: as a
    /// request that may name a region gives it.
    pub fn of(region: Option<RegionId>) -> Self {
        region.map_or(Self::Public, Self::Region)
    }

    /// The namespace that holds, inside `bubble`, what this one holds outside bubbles: the
    /// bubble's public part for the public namespace, the region's namespace in the bubble
    /// for a region's. A namespace of another bubble gives that of `bubble`.
    #[must_use]
    pub fn in_bubble(&self, bubble: BubbleId) -> Self {
        match self.region() {
            None => Self::Bubble(bubble),
            Some(region) => Self::BubbleRegion(bubble, region.clone()),
        }
    }

    /// The permanent namespace of the same kind: the public one for a bubble's public part,
    /// the region's own for a region's namespace in a bubble; itself for a permanent one.
    #[must_use]
    pub fn permanent(&self) -> Self {
        Self::of(self.region().cloned())
    }
}

impl From<RegionId> for Namespace {
    fn from(region: RegionId) -> Self {
        Self::Region(region)
    }
}

impl fmt::Display for Namespace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Public => f.write_str("the public namespace"),
            Self::Region(region) => write!(f, "region {region}"),
            Self::Bubble(bubble) => write!(f, "bubble {bubble}"),
            Self::BubbleRegion(bubble, region) => write!(f, "region {region} of bubble {bubble}"),
        }
    }
}

/// The id of a region: 1 to [`MAX_LEN`](Self::MAX_LEN) bytes of lowercase ASCII letters,
/// digits, `.`, `_` and `-`, starting with a letter or a digit, with no two dots in a row,
/// not ending with a dot nor with `.lock`. It is the rule of one component of the name of a
/// ref.
///
/// So an id is safe as the name of a folder on every system (no `/`, no upper case, never
/// `.` nor `..`), in a key of a metadata store (no `/`, which separates the parts of a
/// key), and on a command line. Cheap to clone.
///
/// ```
/// use urd_store::{InvalidRegionId, RegionId};
///
/// assert_eq!(RegionId::new("hr-2026")?.as_str(), "hr-2026");
/// assert_eq!(RegionId::new("a/b"), Err(InvalidRegionId::Byte { position: 1 }));
/// assert_eq!(RegionId::new("x."), Err(InvalidRegionId::End));
/// # Ok::<(), InvalidRegionId>(())
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RegionId(Arc<str>);

/// What the keys of the records of the namespace of a region start with: the region's id
/// follows, then `/` ([`region_records_prefix`]).
pub const REGION_RECORDS_PREFIX: &[u8] = b"content/region/";

/// What the keys of the records of the namespace of `region` start with:
/// [`REGION_RECORDS_PREFIX`], the region's id, then `/`. Records are not in a namespace, but
/// those under this prefix say what the region holds, and go with it when it is dropped
/// ([`ObjectBackend::drop_region`](crate::ObjectBackend::drop_region)). An id holds no
/// `/`, so the records of one region never start with those of another.
pub fn region_records_prefix(region: &RegionId) -> Vec<u8> {
    [REGION_RECORDS_PREFIX, region.as_str().as_bytes(), b"/"].concat()
}

/// Why a string is not a [`RegionId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InvalidRegionId {
    /// The id is empty.
    Empty,
    /// The id is longer than [`RegionId::MAX_LEN`] bytes.
    TooLong {
        /// Its length, in bytes.
        len: usize,
    },
    /// The id starts with `.`, `_` or `-`.
    Start,
    /// The byte at `position` is not a lowercase ASCII letter, a digit, `.`, `_` or `-`,
    /// or is a dot that follows another.
    Byte {
        /// Where it is, in bytes from the start.
        position: usize,
    },
    /// The id ends with a dot, or with `.lock`.
    End,
}

impl RegionId {
    /// The longest id, in bytes.
    pub const MAX_LEN: usize = 64;

    /// Checks `id` against the rule.
    ///
    /// # Errors
    ///
    /// The first rule broken: emptiness, then the length, then each byte in order (the
    /// first one against the rule of the start), then the end.
    pub fn new(id: impl AsRef<str>) -> Result<Self, InvalidRegionId> {
        let id = id.as_ref();
        if id.is_empty() {
            return Err(InvalidRegionId::Empty);
        }
        if id.len() > Self::MAX_LEN {
            return Err(InvalidRegionId::TooLong { len: id.len() });
        }
        let mut previous = 0;
        for (position, byte) in id.bytes().enumerate() {
            match byte {
                b'.' | b'_' | b'-' if position == 0 => return Err(InvalidRegionId::Start),
                b'.' if previous == b'.' => return Err(InvalidRegionId::Byte { position }),
                b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-' => {}
                _ => return Err(InvalidRegionId::Byte { position }),
            }
            previous = byte;
        }
        if id.ends_with('.') || id.as_bytes().ends_with(b".lock") {
            return Err(InvalidRegionId::End);
        }
        Ok(Self(Arc::from(id)))
    }

    /// The id as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for RegionId {
    type Err = InvalidRegionId;

    fn from_str(id: &str) -> Result<Self, Self::Err> {
        Self::new(id)
    }
}

impl fmt::Display for RegionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for RegionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RegionId({:?})", &*self.0)
    }
}

impl fmt::Display for InvalidRegionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("a region's id can't be empty"),
            Self::TooLong { len } => write!(
                f,
                "a region's id of {len} bytes, more than {}",
                RegionId::MAX_LEN
            ),
            Self::Start => f.write_str("a region's id starts with a letter or a digit"),
            Self::Byte { position } => write!(
                f,
                "byte {position} of a region's id is not a lowercase ASCII letter, a digit, \
                 `.`, `_` or `-`, or is a second dot in a row"
            ),
            Self::End => f.write_str("a region's id ends neither with a dot nor with `.lock`"),
        }
    }
}

impl std::error::Error for InvalidRegionId {}
