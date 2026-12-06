//! The record of a changeset as it is stored: its parents and its records, as bytes.

use std::collections::BTreeSet;
use std::fmt;

use urd_types::Hash;
use urd_types::cbor::{self, Value};
use urd_types::id::ChangesetId;

use crate::graph::Tree;

/// What is recorded for one changeset: its parents, and the records the
/// [crate documentation](crate#what-each-node-records) describes, with 64-bit counts.
///
/// A record is a function of the graph alone, so it can be stored once and never changed.
/// [`Record::encode`] gives its bytes, and [`Record::decode`] takes them back and checks
/// everything a record alone can show (see [`Record::check`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Record {
    /// The parents, first parent first, distinct; empty for a root.
    pub parents: Vec<ChangesetId>,
    /// 1 for a root, else 1 + the largest generation among the parents.
    pub generation: u64,
    /// The length of the first-parent chain from the changeset down to its root: 0 for a
    /// root.
    pub p1_depth: u64,
    /// The jump pointer along the first-parent chain; `None` for a root.
    pub p1_skew: Option<ChangesetId>,
    /// The parent in the skip tree: the changeset's first dominator below itself. `None`
    /// for the root of a skip tree.
    pub skip_parent: Option<ChangesetId>,
    /// The depth in the skip tree: 0 for the root of a skip tree.
    pub skip_depth: u64,
    /// The jump pointer along the skip tree; `None` for the root of a skip tree.
    pub skip_skew: Option<ChangesetId>,
}

// The keys of the map a record is written as.
const PARENTS: u64 = 0;
const GENERATION: u64 = 1;
const P1_DEPTH: u64 = 2;
const P1_SKEW: u64 = 3;
const SKIP_PARENT: u64 = 4;
const SKIP_DEPTH: u64 = 5;
const SKIP_SKEW: u64 = 6;

impl Record {
    /// The record of a root: generation 1, no parents, no pointers.
    pub const ROOT: Self = Self {
        parents: Vec::new(),
        generation: 1,
        p1_depth: 0,
        p1_skew: None,
        skip_parent: None,
        skip_depth: 0,
        skip_skew: None,
    };

    /// The bytes of the record: canonical CBOR, a map with integer keys, a field left out
    /// when it is empty, zero or `None` (see the [crate documentation](crate#records-as-bytes)).
    ///
    /// Any record encodes, even one that [`Record::check`] refuses; [`Record::decode`]
    /// refuses its bytes then.
    pub fn encode(&self) -> Vec<u8> {
        let id = |id: ChangesetId| Value::Bytes(id.hash().as_bytes().to_vec());
        let mut entries = Vec::new();
        if !self.parents.is_empty() {
            let parents = self.parents.iter().map(|&parent| id(parent)).collect();
            entries.push((PARENTS, Value::Array(parents)));
        }
        let counts = [
            (GENERATION, self.generation),
            (P1_DEPTH, self.p1_depth),
            (SKIP_DEPTH, self.skip_depth),
        ];
        let pointers = [
            (P1_SKEW, self.p1_skew),
            (SKIP_PARENT, self.skip_parent),
            (SKIP_SKEW, self.skip_skew),
        ];
        for (key, count) in counts {
            if count != 0 {
                entries.push((key, Value::Unsigned(count)));
            }
        }
        for (key, pointer) in pointers {
            if let Some(pointer) = pointer {
                entries.push((key, id(pointer)));
            }
        }
        entries.sort_unstable_by_key(|&(key, _)| key);
        match cbor::encode(&Value::Map(entries)) {
            Ok(bytes) => bytes,
            // The keys are distinct and sorted, and the value nests two deep.
            Err(error) => unreachable!("a record built an invalid value: {error}"),
        }
    }

    /// The record whose bytes are `bytes`.
    ///
    /// A record that decodes encodes back to `bytes`.
    ///
    /// # Errors
    ///
    /// [`DecodeError`]: the bytes are not canonical CBOR, not a map, have a key the record
    /// does not know, a value of the wrong type, or a field written although it is empty;
    /// or the record contradicts itself ([`Record::check`]).
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let Value::Map(entries) = cbor::decode(bytes).map_err(DecodeError::Cbor)? else {
            return Err(DecodeError::NotAMap);
        };
        let mut record = Self {
            generation: 0,
            ..Self::ROOT
        };
        // `cbor::decode` gives the keys strictly increasing, so each field comes once.
        for (key, value) in entries {
            match key {
                PARENTS => record.parents = parents(key, value)?,
                GENERATION => record.generation = count(key, &value)?,
                P1_DEPTH => record.p1_depth = count(key, &value)?,
                P1_SKEW => record.p1_skew = Some(changeset_id(key, value)?),
                SKIP_PARENT => record.skip_parent = Some(changeset_id(key, value)?),
                SKIP_DEPTH => record.skip_depth = count(key, &value)?,
                SKIP_SKEW => record.skip_skew = Some(changeset_id(key, value)?),
                _ => return Err(DecodeError::UnknownKey(key)),
            }
        }
        record.check().map_err(DecodeError::Contradiction)?;
        Ok(record)
    }

    /// Checks everything the record alone can show:
    ///
    /// - the parents are distinct;
    /// - a changeset has no parents exactly when its generation is 1, and then it has no
    ///   depth and no pointer;
    /// - with parents, a first-parent depth of at least 1 and a first-parent jump;
    /// - a skip parent, a skip depth above zero and a skip jump, all together or none;
    /// - a changeset with one parent has that parent as its skip parent;
    /// - each depth is below the generation, and the skip depth is at most the first-parent
    ///   depth (the skip-tree ancestors of a changeset are its dominators, and all of them
    ///   are on its first-parent chain);
    /// - in each tree, the jump goes to the parent exactly when the depth of a jump target,
    ///   which depends only on the depth, is one less.
    ///
    /// # Errors
    ///
    /// The first [`Contradiction`] found, in the order above.
    pub fn check(&self) -> Result<(), Contradiction> {
        let mut seen = BTreeSet::new();
        if let Some(&twice) = self.parents.iter().find(|&&parent| !seen.insert(parent)) {
            return Err(Contradiction::DuplicateParent(twice));
        }
        let Some(&first) = self.parents.first() else {
            if self.generation != 1 {
                return Err(Contradiction::Generation);
            }
            return if *self == Self::ROOT {
                Ok(())
            } else {
                Err(Contradiction::RootWithPointer)
            };
        };
        if self.generation < 2 {
            return Err(Contradiction::Generation);
        }
        if self.p1_depth == 0 || self.p1_skew.is_none() {
            return Err(Contradiction::FirstParentTree);
        }
        let skip = [
            self.skip_parent.is_some(),
            self.skip_depth > 0,
            self.skip_skew.is_some(),
        ];
        if skip.contains(&true) && skip.contains(&false) {
            return Err(Contradiction::SkipTree);
        }
        if self.parents.len() == 1 && self.skip_parent != Some(first) {
            return Err(Contradiction::SkipParentOfOneParent);
        }
        if self.p1_depth >= self.generation || self.skip_depth > self.p1_depth {
            return Err(Contradiction::Depth);
        }
        for tree in [Tree::FirstParent, Tree::Skip] {
            if let (Some(up), Some(skew)) = (self.up(tree), self.skew(tree)) {
                let depth = self.depth(tree);
                if (skew == up) != (jump_depth(depth) == depth - 1) {
                    return Err(Contradiction::Jump);
                }
            }
        }
        Ok(())
    }

    /// The parent in `tree`, if any.
    pub(crate) fn up(&self, tree: Tree) -> Option<ChangesetId> {
        match tree {
            Tree::FirstParent => self.parents.first().copied(),
            Tree::Skip => self.skip_parent,
        }
    }

    /// The depth in `tree`.
    pub(crate) fn depth(&self, tree: Tree) -> u64 {
        match tree {
            Tree::FirstParent => self.p1_depth,
            Tree::Skip => self.skip_depth,
        }
    }

    /// The jump pointer in `tree`, if any.
    pub(crate) fn skew(&self, tree: Tree) -> Option<ChangesetId> {
        match tree {
            Tree::FirstParent => self.p1_skew,
            Tree::Skip => self.skip_skew,
        }
    }
}

/// The parents that `value`, the value of `key`, lists: at least one.
fn parents(key: u64, value: Value) -> Result<Vec<ChangesetId>, DecodeError> {
    let Value::Array(items) = value else {
        return Err(DecodeError::WrongType(key));
    };
    if items.is_empty() {
        return Err(DecodeError::EmptyField(key));
    }
    items
        .into_iter()
        .map(|item| changeset_id(key, item))
        .collect()
}

/// The count that `value`, the value of `key`, holds: not zero.
fn count(key: u64, value: &Value) -> Result<u64, DecodeError> {
    match value {
        Value::Unsigned(0) => Err(DecodeError::EmptyField(key)),
        Value::Unsigned(count) => Ok(*count),
        _ => Err(DecodeError::WrongType(key)),
    }
}

/// The changeset id that `value`, the value of `key` or an item of it, holds.
fn changeset_id(key: u64, value: Value) -> Result<ChangesetId, DecodeError> {
    match value {
        Value::Bytes(bytes) => <[u8; Hash::LEN]>::try_from(bytes)
            .map(|bytes| ChangesetId::from_hash(Hash::from_bytes(bytes)))
            .map_err(|_| DecodeError::WrongType(key)),
        _ => Err(DecodeError::WrongType(key)),
    }
}

/// The depth of the jump target of a node at `depth`, in either tree.
///
/// Written as a sum of numbers of the form 2^k − 1, in which only the smallest term may
/// repeat (the greedy sum: the largest such number that fits, again and again), a depth
/// loses its smallest term along its jump (see the [crate documentation](crate#jump-pointers)).
/// A root, at depth 0, points to itself.
pub(crate) fn jump_depth(depth: u64) -> u64 {
    let mut rest = depth;
    let mut term = 0;
    while rest > 0 {
        term = match rest.checked_add(1) {
            // `next` is at least 2 and at most 2^64 − 1, so its log is between 1 and 63.
            Some(next) => (1 << next.ilog2()) - 1,
            // 2^64 − 1 is a term itself.
            None => u64::MAX,
        };
        rest -= term;
    }
    depth - term
}

/// Why bytes are not a stored [`Record`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The bytes are not one canonical CBOR item.
    Cbor(cbor::DecodeError),
    /// The item is not a map.
    NotAMap,
    /// A key that a record does not have.
    UnknownKey(u64),
    /// The value of this key has the wrong type: not a list of 32-byte ids for the parents,
    /// not an unsigned integer for a count, not 32 bytes for a pointer.
    WrongType(u64),
    /// This field is written although it is empty or zero: it must be left out.
    EmptyField(u64),
    /// The record contradicts itself.
    Contradiction(Contradiction),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cbor(error) => write!(f, "a stored record is not canonical CBOR: {error}"),
            Self::NotAMap => f.write_str("a stored record is not a map"),
            Self::UnknownKey(key) => write!(f, "a stored record has the unknown key {key}"),
            Self::WrongType(key) => {
                write!(f, "the field {key} of a stored record has the wrong type")
            }
            Self::EmptyField(key) => {
                write!(
                    f,
                    "the field {key} of a stored record is written although empty"
                )
            }
            Self::Contradiction(contradiction) => {
                write!(f, "a stored record contradicts itself: {contradiction}")
            }
        }
    }
}

impl std::error::Error for DecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Cbor(error) => Some(error),
            Self::Contradiction(contradiction) => Some(contradiction),
            _ => None,
        }
    }
}

/// How a [`Record`] contradicts itself: see [`Record::check`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Contradiction {
    /// The record names this parent twice.
    DuplicateParent(ChangesetId),
    /// The generation is 1 although there are parents, or not 1 although there are none.
    Generation,
    /// A root with a depth or a pointer.
    RootWithPointer,
    /// Parents, but no first-parent depth or no first-parent jump.
    FirstParentTree,
    /// Some of the skip parent, the skip depth and the skip jump, but not all three.
    SkipTree,
    /// One parent, which is not the skip parent.
    SkipParentOfOneParent,
    /// A depth at or above the generation, or a skip depth above the first-parent depth.
    Depth,
    /// A jump to the parent although the depth of the jump target is not one less, or the
    /// other way round.
    Jump,
}

impl fmt::Display for Contradiction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateParent(parent) => write!(f, "it names parent {parent} twice"),
            Self::Generation => {
                f.write_str("its generation is 1 although it has parents, or the other way round")
            }
            Self::RootWithPointer => f.write_str("it has no parents, but a depth or a pointer"),
            Self::FirstParentTree => {
                f.write_str("it has parents, but no first-parent depth or jump")
            }
            Self::SkipTree => {
                f.write_str("it has some of a skip parent, a skip depth and a skip jump, not all")
            }
            Self::SkipParentOfOneParent => {
                f.write_str("its one parent is not its skip parent")
            }
            Self::Depth => f.write_str(
                "a depth is not below its generation, or its skip depth is above its first-parent depth",
            ),
            Self::Jump => f.write_str(
                "a jump goes to the parent exactly when the jump target is not one level down",
            ),
        }
    }
}

impl std::error::Error for Contradiction {}

#[cfg(test)]
mod tests {
    use super::jump_depth;

    /// The depth of the jump target of a child of a node at depth `parent`, whose jump target
    /// is at `skew` and whose jump target's at `skew_skew`: the rule of the crate
    /// documentation, on depths alone.
    fn rule(parent: u64, skew: u64, skew_skew: u64) -> u64 {
        if parent - skew == skew - skew_skew {
            skew_skew
        } else {
            parent
        }
    }

    #[test]
    fn the_depth_of_a_jump_target_follows_the_rule() {
        // Depth by depth, as a line is built.
        let mut jumps = vec![0u64];
        for depth in 1..1_000_000u64 {
            let parent = depth - 1;
            let skew = jumps[usize::try_from(parent).unwrap()];
            let skew_skew = jumps[usize::try_from(skew).unwrap()];
            let jump = rule(parent, skew, skew_skew);
            jumps.push(jump);
            assert_eq!(jump_depth(depth), jump, "depth {depth}");
        }
        assert_eq!(&jumps[1..9], &[0, 1, 0, 3, 4, 3, 0, 7]);
    }

    #[test]
    fn large_depths_lose_their_smallest_term() {
        assert_eq!(jump_depth(0), 0);
        assert_eq!(jump_depth(u64::MAX), 0);
        // 2^64 − 2 is 2^63 − 1 twice.
        assert_eq!(jump_depth(u64::MAX - 1), (1 << 63) - 1);
        assert_eq!(jump_depth((1 << 63) - 1), 0);
        assert_eq!(jump_depth(1 << 63), (1 << 63) - 1);
        for k in 1..64 {
            let term = (1u64 << k) - 1;
            assert_eq!(jump_depth(term), 0);
            assert_eq!(jump_depth(term + 1), term);
            assert_eq!(jump_depth(2 * term), term);
        }
    }
}
