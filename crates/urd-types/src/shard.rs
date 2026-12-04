//! Sharded maps: how a large directory, or a long list of file changes, is cut into objects
//! of a few KiB.
//!
//! A directory is a map from names to entries, and the file changes of a changeset are a map
//! from paths to changes. Stored as one object, a map of a million entries takes tens of MiB,
//! and changing one entry writes all of it again. So a large map is cut into **nodes**, each
//! one object, that form a B-tree whose shape the entries themselves decide (a *prolly
//! tree*). One edit then rewrites a few nodes, and no object passes 64 KiB.
//!
//! The shape has one hard requirement: **it is a function of the entries alone**. The same
//! entries give the same nodes and the same identifiers, whatever edits led to them. Equal
//! subtrees then have equal ids, which is what makes diffs and caches cheap, and what makes a
//! tree id mean "these contents". So the rule below is part of the format, as fixed as the
//! encodings: changing any number in it changes the identifier of every large map.
//!
//! A map small enough for one object stays one object, encoded as it always was.
//!
//! # Terms
//!
//! - An **item** is one element of a node's list: an **entry** at level 0, a **pointer** to
//!   a node of the level below at level 1 and up.
//! - The **size** of an item is the length of its canonical CBOR encoding.
//! - The **key** of an item is a byte string: a tree entry's name or a file change's path, as
//!   their UTF-8 text. The key of a pointer is the key of the first entry below it.
//! - Items are sorted as maps are: names bytewise, paths in the order of
//!   [`RepoPath`](crate::path::RepoPath), component by component (not always the order of
//!   their text).
//!
//! # Constants
//!
//! | Name | Value | Meaning |
//! |---|---|---|
//! | [`LIMIT`] | 65,472 | the most bytes of items in one object |
//! | [`MINIMUM`] | 2,048 | no natural cut before a node holds this much |
//! | [`TARGET`] | 8,192 | natural cuts come about this far apart |
//! | [largest item](MapKind::largest_item) | 340 for trees, 8,320 for file changes | an upper bound on the size of one item |
//! | [`THRESHOLD_UNIT`] | ⌊(2⁶⁴ − 1) / 8,192⌋ = 2,251,799,813,685,247 | |
//! | [`ENTRY_ESTIMATE`] | 40 | |
//!
//! # Flat or sharded
//!
//! If the sizes of all the entries of a map sum to at most [`LIMIT`], the map is **flat**:
//! one list, in one object, exactly as small maps have always been encoded. Otherwise it is
//! **sharded**, by the rule below.
//!
//! # The cut rule
//!
//! The items of a level are scanned in order, from the first. Let `s` be the sum of the sizes
//! of the items of the current node and `n` their number, both counted **after** adding the
//! item `x`. The node ends at `x` if either holds:
//!
//! - **forced:** `s > LIMIT − largest item`;
//! - **natural:** all of
//!   - `s ≥ MINIMUM`,
//!   - `level = 0` or `n ≥ 2`,
//!   - `H(level, key(x)) < THRESHOLD_UNIT × (len(key(x)) + ENTRY_ESTIMATE)`.
//!
//! The next node starts at the next item, and the last node of a level ends where the level
//! ends. Keys are at most [`MAX_KEY_LEN`] bytes, so the product fits in a `u64`
//! ([`threshold`]). [`Cutter`] applies the rule.
//!
//! **The boundary hash** `H(level, key)` is the first 8 bytes, read as a little-endian `u64`,
//! of `blake3::derive_key("urd v1 shard boundary", level ‖ key)`, where `level` is one byte:
//! the construction of every identifier (see [`hash`](crate::hash)), with its own context
//! string ([`boundary_hash`]).
//!
//! Why this rule:
//!
//! - A cut is decided by the key of one item and the size of its node, never by what is
//!   further on: a node can be checked alone, and an edit moves the cuts only from its node
//!   on, until a cut falls on an old one again.
//! - The hash covers the key, not the value: changing a file's contents never moves a cut.
//!   Only a change of an entry's encoded length can, and only through `s`.
//! - `len(key) + 40` estimates the size of an entry from its key, so natural cuts come about
//!   every [`TARGET`] bytes past the minimum, whatever the lengths of the names.
//! - The forced cut bounds every node; the minimum keeps nodes from being tiny; and the
//!   level in the hash makes each level cut differently, though a pointer's key is also a key
//!   of the level below.
//!
//! # Levels
//!
//! Level 0 is the entries. The nodes of level `l` become, in order, the pointers of level
//! `l + 1`, which are cut by the same rule with `level = l + 1`. This stops at the first level
//! above 0 that the rule leaves as a single node: that node is the **root** of a directory,
//! or the **top node** of a list of file changes. Every other node is a **shard**. A level is
//! at most 255.
//!
//! What follows from the rule:
//!
//! - no object holds more than [`LIMIT`] bytes of items: before its last item a node held at
//!   most `LIMIT − largest item` bytes. With its envelope and the heads of its map and list,
//!   no object passes 65,536 bytes;
//! - a sharded map has at least two nodes at level 0, since its entries pass the limit that
//!   bounds one node, and so its root has at least two pointers;
//! - every node but the last of its level ends at a cut (it is **closed**), and no node
//!   contains a cut before its last item;
//! - above level 0, a closed node holds at least two pointers (a forced cut needs more bytes
//!   than one pointer has), so each level has fewer nodes than the one below, and the depth
//!   grows with the logarithm of the number of entries;
//! - the layout depends only on the entries.

use std::fmt;

use crate::path::MAX_PATH_LEN;

/// The most bytes of items in one object: the sum of the sizes of a node's items, and of the
/// entries of a flat map.
///
/// With the envelope and the heads of the map and of the list, an object of this many bytes
/// of items stays under 64 KiB.
pub const LIMIT: usize = 65_472;

/// No natural cut falls before a node holds this many bytes of items.
pub const MINIMUM: usize = 2_048;

/// Natural cuts come about this many bytes of items apart, past the [`MINIMUM`].
pub const TARGET: usize = 8_192;

/// `⌊(2⁶⁴ − 1) / TARGET⌋`: the threshold of the hash test is this times the estimated size of
/// an entry (see [`threshold`]).
pub const THRESHOLD_UNIT: u64 = u64::MAX / TARGET as u64;

/// What the hash test adds to the length of a key to estimate the size of its entry.
pub const ENTRY_ESTIMATE: usize = 40;

/// The context string of the [boundary hash](boundary_hash).
pub const BOUNDARY_CONTEXT: &str = "urd v1 shard boundary";

/// The longest key: a path's longest text. Names are shorter.
pub const MAX_KEY_LEN: usize = MAX_PATH_LEN;

// The product in the hash test fits in a `u64` for every key.
const _: () = assert!(
    THRESHOLD_UNIT
        .checked_mul((MAX_KEY_LEN + ENTRY_ESTIMATE) as u64)
        .is_some()
);

/// The two kinds of sharded map. They follow the same rule, with their own bound on the size
/// of an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MapKind {
    /// The entries of a directory, keyed by name.
    Tree,
    /// The file changes of a changeset, keyed by path.
    FileChanges,
}

impl MapKind {
    /// An upper bound on the size of one item of this map, entry or pointer.
    ///
    /// The largest tree entry is a directory with a 255-byte name and three rollup totals of
    /// 9 bytes each: 320 bytes; the largest pointer, 329. The largest file change is a copy
    /// between two paths of 4,096 bytes: 8,283 bytes; the largest pointer, 4,143. The bounds
    /// leave a margin over these.
    pub const fn largest_item(self) -> usize {
        match self {
            Self::Tree => 340,
            Self::FileChanges => 8_320,
        }
    }
}

/// The boundary hash `H(level, key)`: the first 8 bytes, read as a little-endian `u64`, of
/// `blake3::derive_key("urd v1 shard boundary", level ‖ key)`.
pub fn boundary_hash(level: u8, key: &[u8]) -> u64 {
    let mut hasher = blake3::Hasher::new_derive_key(BOUNDARY_CONTEXT);
    hasher.update(&[level]);
    hasher.update(key);
    let [b0, b1, b2, b3, b4, b5, b6, b7, ..] = *hasher.finalize().as_bytes();
    u64::from_le_bytes([b0, b1, b2, b3, b4, b5, b6, b7])
}

/// The threshold of the hash test for a key of `key_len` bytes:
/// `THRESHOLD_UNIT × (key_len + ENTRY_ESTIMATE)`, or `None` if the key is longer than
/// [`MAX_KEY_LEN`].
///
/// An item whose key `k` has `boundary_hash(level, k) < threshold(k.len())` passes the hash
/// test of a natural cut at `level`: the chance is about `(len + 40) / 8,192`.
pub const fn threshold(key_len: usize) -> Option<u64> {
    if key_len > MAX_KEY_LEN {
        return None;
    }
    THRESHOLD_UNIT.checked_mul((key_len + ENTRY_ESTIMATE) as u64)
}

/// The cut rule, applied to one level of one map, item by item. See the
/// [module documentation](self).
///
/// It needs only the key and the size of each item, never the item itself, and keeps only
/// the size and count of the current node: so it can start at any node start, as an update
/// of a stored map does.
///
/// ```
/// use urd_types::shard::{Cutter, MapKind};
///
/// let mut cutter = Cutter::new(MapKind::Tree, 0);
/// // A node never ends before it holds the minimum.
/// assert_eq!(cutter.push(b"a", 100), Ok(false));
/// assert_eq!((cutter.size(), cutter.count()), (100, 1));
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cutter {
    params: Params,
    level: u8,
    size: usize,
    count: usize,
}

impl Cutter {
    /// A cutter for the items of `level` of a map of `kind`, at the start of a node.
    pub const fn new(kind: MapKind, level: u8) -> Self {
        Self::with_params(Params::of(kind), level)
    }

    /// A cutter that applies the rule with other constants (in tests).
    pub(crate) const fn with_params(params: Params, level: u8) -> Self {
        Self {
            params,
            level,
            size: 0,
            count: 0,
        }
    }

    /// Adds the next item of the level, with key `key` and size `size`, to the current node,
    /// and says whether the node ends at it. When it does, the cutter is at the start of the
    /// next node.
    ///
    /// # Errors
    ///
    /// An item the rule does not bound, which no map has: [`ShardError::ItemTooLarge`] if
    /// `size` is over the [largest item](MapKind::largest_item), [`ShardError::KeyTooLong`]
    /// if the key is longer than [`MAX_KEY_LEN`]. The item is then not counted.
    pub fn push(&mut self, key: &[u8], size: usize) -> Result<bool, ShardError> {
        let Params {
            limit,
            minimum,
            unit,
            largest_item,
        } = self.params;
        if size > largest_item {
            return Err(ShardError::ItemTooLarge { size });
        }
        if key.len() > MAX_KEY_LEN {
            return Err(ShardError::KeyTooLong { len: key.len() });
        }
        // Real constants can't overflow (see `threshold`); the small ones of tests could, with
        // keys longer than any they use.
        let threshold = unit
            .checked_mul((key.len() + ENTRY_ESTIMATE) as u64)
            .ok_or(ShardError::KeyTooLong { len: key.len() })?;
        self.size += size;
        self.count += 1;
        let forced = self.size > limit - largest_item;
        let ends = forced
            || (self.size >= minimum
                && (self.level == 0 || self.count >= 2)
                && boundary_hash(self.level, key) < threshold);
        if ends {
            self.restart();
        }
        Ok(ends)
    }

    /// Starts again at the start of a node.
    pub fn restart(&mut self) {
        self.size = 0;
        self.count = 0;
    }

    /// The level whose items this cutter cuts.
    pub const fn level(&self) -> u8 {
        self.level
    }

    /// The sum of the sizes of the items of the current node.
    pub const fn size(&self) -> usize {
        self.size
    }

    /// The number of items of the current node.
    pub const fn count(&self) -> usize {
        self.count
    }
}

/// The constants of the rule. Always the real ones, except in this crate's tests, which use
/// small ones to make maps of a few dozen entries several levels deep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Params {
    /// [`LIMIT`].
    pub(crate) limit: usize,
    /// [`MINIMUM`].
    pub(crate) minimum: usize,
    /// [`THRESHOLD_UNIT`].
    pub(crate) unit: u64,
    /// [`MapKind::largest_item`].
    pub(crate) largest_item: usize,
}

impl Params {
    /// The real constants for maps of `kind`.
    pub(crate) const fn of(kind: MapKind) -> Self {
        Self {
            limit: LIMIT,
            minimum: MINIMUM,
            unit: THRESHOLD_UNIT,
            largest_item: kind.largest_item(),
        }
    }
}

/// A rule of sharded maps that an item or an object breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShardError {
    /// An item larger than the [largest item](MapKind::largest_item) of its map.
    ItemTooLarge {
        /// Its size in bytes.
        size: usize,
    },
    /// A key longer than [`MAX_KEY_LEN`].
    KeyTooLong {
        /// Its length in bytes.
        len: usize,
    },
}

impl fmt::Display for ShardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ItemTooLarge { size } => {
                write!(
                    f,
                    "an item of {size} bytes, larger than any item of its map"
                )
            }
            Self::KeyTooLong { len } => {
                write!(f, "a key of {len} bytes, more than {MAX_KEY_LEN}")
            }
        }
    }
}

impl std::error::Error for ShardError {}
