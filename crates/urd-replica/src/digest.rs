//! Set digests: what two store nodes compare to tell, in a few bytes, whether they hold the
//! same objects, and where they differ.
//!
//! # The digest of a set
//!
//! The digest of a set of objects is the sum, modulo 2^256, of a **keyed** hash of each
//! object's id: BLAKE3 keyed by a secret every node of the cluster shares ([`Secret`]), read
//! as a number ([`Sum`]). A sum does not depend on the order the ids come in, so two nodes
//! that hold the same set agree on its digest however they came to hold it; and adding or
//! taking one id changes it by that id's term alone, so a part of a set has a digest of its
//! own, and the digest of a whole is the sum of those of its parts.
//!
//! **Why not an XOR of plain hashes**, which is order-independent too: an XOR is linear over
//! the bits, and ids are chosen by whoever writes objects (a content's id is the hash of
//! bytes the writer picks). From some 257 objects of its own, a writer finds, by solving a
//! system of linear equations, a subset whose hashes XOR to zero: a node that lacks exactly
//! those objects would have the same digest as one that holds them, and never be repaired.
//! Two things close that here. The hash is keyed, so a writer who does not hold the secret
//! can't compute any term; and the terms are added, not combined by XOR, so even terms seen are not a
//! linear system: finding a subset that sums to zero modulo 2^256 is a subset-sum problem.
//! A test builds a set that cancels under an XOR of the same terms and checks that it does
//! not cancel here.
//!
//! Records are in sets of their own, whose terms hash the record's key and value, in a
//! domain apart from the ids': two values for one key are two terms, and two nodes that hold
//! them differ.
//!
//! # The tree
//!
//! A set is cut into [`LEAVES`] **leaves** by the first bits of each id (of the hash of the
//! key, for records), and the leaves are the bottom of a tree of fixed shape: [`FANOUT`]
//! children under each node, [`DEPTH`] levels under the root. Every node of the cluster cuts
//! sets the same way, so a node of the tree covers the same ids everywhere, and its digest is
//! the sum of the digests of the leaves under it. Two nodes whose roots agree hold the same
//! set, as far as a 2^-128 chance goes; where they differ, they compare the children of the
//! nodes that differ, level after level, down to the leaves that differ, and only then
//! exchange the ids of those leaves.
//!
//! A tree is kept sparse: only the leaves that hold something take memory, and the sums of
//! the nodes above are computed when asked for, from the leaves.
//!
//! On the wire a digest travels as its first [`SHORT`] bytes ([`Short`]): the sum modulo
//! 2^128 of the same keyed terms, which differs between two sets but with a chance of 2^-128.

use std::fmt;

use urd_types::Hash;

/// The children of each node of the tree.
pub const FANOUT: usize = WIDE as usize;

/// [`FANOUT`], as the numbers of nodes count.
const WIDE: u32 = 16;

/// The levels of the tree under its root: the leaves are at this level.
pub const DEPTH: u8 = 4;

/// The leaves of the tree: [`FANOUT`] to the power [`DEPTH`]. A leaf is numbered by the
/// first 16 bits of an id.
pub const LEAVES: usize = 1 << 16;

/// The bytes of a digest on the wire.
pub const SHORT: usize = 16;

/// A digest as it travels: the first [`SHORT`] bytes of a [`Sum`].
pub type Short = [u8; SHORT];

/// The secret that keys the hashes of the digests: the same on every node of a cluster,
/// from the node's configuration. A node that holds another compares as if it held nothing
/// in common.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret([u8; 32]);

impl Secret {
    /// The secret of the bytes `bytes`.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// A check of it, to store beside what it keyed: the same secret gives the same check,
    /// and the check tells nothing of the secret.
    pub fn check(&self) -> [u8; 8] {
        let hash = blake3::keyed_hash(&self.0, b"urd entropy secret check");
        let mut check = [0; 8];
        check.copy_from_slice(&hash.as_bytes()[..8]);
        check
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// A number modulo 2^256: a digest, or a term of one. Four words, the least first.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Sum([u64; 4]);

impl Sum {
    /// Zero: the digest of the empty set.
    pub const ZERO: Self = Self([0; 4]);

    /// The number whose bytes, the least first, are `bytes`.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        let mut words = [0; 4];
        for (word, chunk) in words.iter_mut().zip(bytes.as_chunks::<8>().0) {
            *word = u64::from_le_bytes(*chunk);
        }
        Self(words)
    }

    /// Its bytes, the least first.
    pub fn to_bytes(self) -> [u8; 32] {
        let mut bytes = [0; 32];
        for (chunk, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(self.0) {
            *chunk = word.to_le_bytes();
        }
        bytes
    }

    /// Its first [`SHORT`] bytes: it modulo 2^128, as it travels.
    pub fn short(self) -> Short {
        let mut short = [0; SHORT];
        short.copy_from_slice(&self.to_bytes()[..SHORT]);
        short
    }

    /// Whether it is zero.
    pub fn is_zero(self) -> bool {
        self == Self::ZERO
    }

    /// Adds `other`, modulo 2^256.
    pub fn add(&mut self, other: Self) {
        let mut carry = false;
        for (word, add) in self.0.iter_mut().zip(other.0) {
            let (sum, over) = word.overflowing_add(add);
            let (sum, over_carry) = sum.overflowing_add(u64::from(carry));
            *word = sum;
            carry = over || over_carry;
        }
    }

    /// Takes `other` away, modulo 2^256.
    pub fn sub(&mut self, other: Self) {
        let mut borrow = false;
        for (word, take) in self.0.iter_mut().zip(other.0) {
            let (diff, under) = word.overflowing_sub(take);
            let (diff, under_borrow) = diff.overflowing_sub(u64::from(borrow));
            *word = diff;
            borrow = under || under_borrow;
        }
    }

    /// The XOR of it and `other`: what a digest by XOR would do, for the tests that show
    /// why the digest adds.
    #[must_use]
    pub fn xor(self, other: Self) -> Self {
        let mut out = self;
        for (word, with) in out.0.iter_mut().zip(other.0) {
            *word ^= with;
        }
        out
    }
}

impl fmt::Debug for Sum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sum(")?;
        for byte in &self.to_bytes()[..8] {
            write!(f, "{byte:02x}")?;
        }
        write!(f, "..)")
    }
}

/// The term of the object `id` in a digest keyed by `secret`.
pub fn object_term(secret: &Secret, id: &Hash) -> Sum {
    let mut hasher = blake3::Hasher::new_keyed(&secret.0);
    hasher.update(b"urd entropy object\0");
    hasher.update(id.as_bytes());
    Sum::from_bytes(*hasher.finalize().as_bytes())
}

/// The term of the record `key`, of value `value`, in a digest keyed by `secret`.
pub fn record_term(secret: &Secret, key: &[u8], value: &[u8]) -> Sum {
    let mut hasher = blake3::Hasher::new_keyed(&secret.0);
    hasher.update(b"urd entropy record\0");
    // The key's length first, so that no key and value read as another.
    hasher.update(&(key.len() as u64).to_le_bytes());
    hasher.update(key);
    hasher.update(value);
    Sum::from_bytes(*hasher.finalize().as_bytes())
}

/// The hash of a record's value, as a listing of records names it.
pub fn value_hash(value: &[u8]) -> Hash {
    Hash::from_bytes(*blake3::hash(value).as_bytes())
}

/// The leaf of the object `id`: the first 16 bits of the id.
pub fn object_leaf(id: &Hash) -> u16 {
    let bytes = id.as_bytes();
    u16::from_be_bytes([bytes[0], bytes[1]])
}

/// The leaf of the record `key`: the first 16 bits of a hash of the key.
pub fn record_leaf(key: &[u8]) -> u16 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"urd entropy record leaf\0");
    hasher.update(key);
    let hash = hasher.finalize();
    u16::from_be_bytes([hash.as_bytes()[0], hash.as_bytes()[1]])
}

/// The first id of leaf `leaf`, and the first id past it, if any: the range of the ids it
/// covers.
pub fn leaf_range(leaf: u16) -> (Hash, Option<Hash>) {
    let first = |leaf: u16| {
        let mut bytes = [0; 32];
        bytes[..2].copy_from_slice(&leaf.to_be_bytes());
        Hash::from_bytes(bytes)
    };
    (first(leaf), leaf.checked_add(1).map(first))
}

/// A node of the tree: its level (0 for the root, [`DEPTH`] for the leaves) and its number
/// at that level, from 0 to `FANOUT^level − 1`, left to right.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Node {
    /// Its level.
    pub level: u8,
    /// Its number at its level.
    pub index: u32,
}

impl Node {
    /// The root.
    pub const ROOT: Self = Self { level: 0, index: 0 };

    /// The leaf `leaf`.
    pub fn leaf(leaf: u16) -> Self {
        Self {
            level: DEPTH,
            index: u32::from(leaf),
        }
    }

    /// Whether it is a node of the tree.
    pub fn is_valid(self) -> bool {
        self.level <= DEPTH && self.index < 1 << (4 * u32::from(self.level))
    }

    /// Whether it is a leaf.
    pub fn is_leaf(self) -> bool {
        self.level == DEPTH
    }

    /// Its children, left to right: none for a leaf.
    pub fn children(self) -> impl Iterator<Item = Self> {
        let count = if self.is_leaf() { 0 } else { WIDE };
        (0..count).map(move |at| Self {
            level: self.level + 1,
            index: self.index * WIDE + at,
        })
    }

    /// The leaves under it, as a range of their numbers: itself, for a leaf.
    pub fn leaves(self) -> std::ops::RangeInclusive<u16> {
        let shift = 4 * u32::from(DEPTH - self.level.min(DEPTH));
        let first = self.index << shift;
        let last = first + (1 << shift) - 1;
        let clamp = |n: u32| u16::try_from(n).unwrap_or(u16::MAX);
        clamp(first)..=clamp(last)
    }
}

/// The tree of one set, sparse: the digest of each leaf that holds something, in the order
/// of the leaves, and nothing for the others. The nodes above the leaves are computed when
/// asked for.
///
/// The leaves' numbers and their digests are kept in two arrays side by side, 34 bytes for
/// each leaf that holds something and no more: a map of leaves would spend as much again
/// on its nodes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tree {
    leaves: Vec<u16>,
    sums: Vec<Sum>,
}

impl Tree {
    /// An empty tree: the tree of the empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// The digest of `leaf`: zero for one that holds nothing.
    pub fn leaf(&self, leaf: u16) -> Sum {
        match self.leaves.binary_search(&leaf) {
            Ok(at) => self.sums[at],
            Err(_) => Sum::ZERO,
        }
    }

    /// Adds the term `term` to `leaf`: at once if `leaf` is the last leaf that holds
    /// something or past it, as when a set is read in the order of its ids; else by moving
    /// the leaves after it. Only that leaf can come to zero, so only it is looked at: a
    /// look at every leaf would make a build of a set of `n` ids cost `n` times the leaves.
    pub fn add(&mut self, leaf: u16, term: Sum) {
        if term.is_zero() {
            return;
        }
        let at = match self.leaves.last() {
            Some(&last) if last == leaf => self.leaves.len() - 1,
            Some(&last) if last > leaf => match self.leaves.binary_search(&leaf) {
                Ok(at) => at,
                Err(at) => {
                    self.leaves.insert(at, leaf);
                    self.sums.insert(at, Sum::ZERO);
                    at
                }
            },
            _ => {
                self.leaves.push(leaf);
                self.sums.push(Sum::ZERO);
                self.leaves.len() - 1
            }
        };
        self.sums[at].add(term);
        if self.sums[at].is_zero() {
            self.leaves.remove(at);
            self.sums.remove(at);
        }
    }

    /// Replaces the digests of the leaves `stale`, in their order, by those of `fresh`, in
    /// the order of their leaves, each of them among `stale`: a leaf of `stale` that is not
    /// in `fresh` holds nothing now. In one pass over the tree.
    pub fn replace(&mut self, stale: &[u16], fresh: &Tree) {
        let mut leaves = Vec::with_capacity(self.leaves.len() + fresh.leaves.len());
        let mut sums = Vec::with_capacity(leaves.capacity());
        let mut new = fresh.leaves.iter().zip(&fresh.sums).peekable();
        let mut gone = stale.iter().peekable();
        for (&leaf, &sum) in self.leaves.iter().zip(&self.sums) {
            while let Some((&next, &with)) = new.next_if(|(next, _)| **next < leaf) {
                leaves.push(next);
                sums.push(with);
            }
            while gone.next_if(|g| **g < leaf).is_some() {}
            if gone.next_if(|g| **g == leaf).is_some() {
                // A stale leaf: its fresh digest, if any, comes from `fresh`.
                if let Some((&next, &with)) = new.next_if(|(next, _)| **next == leaf) {
                    leaves.push(next);
                    sums.push(with);
                }
                continue;
            }
            leaves.push(leaf);
            sums.push(sum);
        }
        for (&next, &with) in new {
            leaves.push(next);
            sums.push(with);
        }
        leaves.shrink_to_fit();
        sums.shrink_to_fit();
        self.leaves = leaves;
        self.sums = sums;
        self.drop_zeros();
    }

    /// Gives back the room its arrays hold beyond its leaves.
    pub fn shrink(&mut self) {
        self.leaves.shrink_to_fit();
        self.sums.shrink_to_fit();
    }

    /// Forgets the leaves whose digest came to zero: they take no room.
    fn drop_zeros(&mut self) {
        if self.sums.iter().all(|sum| !sum.is_zero()) {
            return;
        }
        let mut at = 0;
        self.leaves.retain(|_| {
            at += 1;
            !self.sums[at - 1].is_zero()
        });
        self.sums.retain(|sum| !sum.is_zero());
    }

    /// The digest of `node`: the sum of the leaves under it.
    pub fn node(&self, node: Node) -> Sum {
        let range = node.leaves();
        let from = self.leaves.partition_point(|leaf| leaf < range.start());
        let to = self.leaves.partition_point(|leaf| leaf <= range.end());
        let mut sum = Sum::ZERO;
        for leaf in &self.sums[from..to] {
            sum.add(*leaf);
        }
        sum
    }

    /// The digest of the whole set.
    pub fn root(&self) -> Sum {
        self.node(Node::ROOT)
    }

    /// How many leaves hold something.
    pub fn len(&self) -> usize {
        self.leaves.len()
    }

    /// Whether no leaf holds anything.
    pub fn is_empty(&self) -> bool {
        self.leaves.is_empty()
    }

    /// The bytes it takes in memory, beside its own few words: 34 for each leaf that holds
    /// something.
    pub fn bytes(&self) -> usize {
        self.leaves.capacity() * 2 + self.sums.capacity() * 32
    }

    /// The leaves that hold something, with their digests, in order.
    pub fn leaves(&self) -> impl Iterator<Item = (u16, Sum)> + '_ {
        self.leaves.iter().copied().zip(self.sums.iter().copied())
    }

    /// Its bytes, as a node keeps it on its disk: for each leaf that holds something, in
    /// order, its number (2 bytes, big-endian) and its digest (32 bytes).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.leaves.len() * (2 + 32));
        for (leaf, sum) in self.leaves() {
            out.extend_from_slice(&leaf.to_be_bytes());
            out.extend_from_slice(&sum.to_bytes());
        }
        out
    }

    /// The tree whose bytes are `bytes`, as [`encode`](Self::encode) writes them; `None` if
    /// they are not such bytes: cut short, leaves out of order, or a digest of zero.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if !bytes.len().is_multiple_of(34) {
            return None;
        }
        let mut tree = Self::new();
        for chunk in bytes.as_chunks::<34>().0 {
            let leaf = u16::from_be_bytes([chunk[0], chunk[1]]);
            let mut sum = [0; 32];
            sum.copy_from_slice(&chunk[2..]);
            let sum = Sum::from_bytes(sum);
            if tree.leaves.last().is_some_and(|last| *last >= leaf) || sum.is_zero() {
                return None;
            }
            tree.leaves.push(leaf);
            tree.sums.push(sum);
        }
        tree.leaves.shrink_to_fit();
        tree.sums.shrink_to_fit();
        Some(tree)
    }

    /// Appends the leaves of `other`, all past its own, as [`decode`](Self::decode) of one
    /// part of a tree after another does.
    pub fn extend(&mut self, other: &Tree) -> Option<()> {
        if let (Some(last), Some(first)) = (self.leaves.last(), other.leaves.first())
            && last >= first
        {
            return None;
        }
        self.leaves.extend_from_slice(&other.leaves);
        self.sums.extend_from_slice(&other.sums);
        Some(())
    }
}

/// The digest of the set of objects `ids`, keyed by `secret`, each id counted once.
pub fn digest_of<'a>(secret: &Secret, ids: impl IntoIterator<Item = &'a Hash>) -> Sum {
    let mut seen = std::collections::BTreeSet::new();
    let mut sum = Sum::ZERO;
    for id in ids {
        if seen.insert(*id) {
            sum.add(object_term(secret, id));
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_add_and_take_away_modulo_two_to_the_256() {
        let max = Sum([u64::MAX; 4]);
        let mut sum = max;
        sum.add(Sum([1, 0, 0, 0]));
        assert_eq!(sum, Sum::ZERO);
        sum.sub(Sum([1, 0, 0, 0]));
        assert_eq!(sum, max);
        let mut carry = Sum([u64::MAX, 0, 0, 0]);
        carry.add(Sum([1, 0, 0, 0]));
        assert_eq!(carry, Sum([0, 1, 0, 0]));
        assert_eq!(Sum::from_bytes(max.to_bytes()), max);
    }

    #[test]
    fn a_tree_replaces_the_leaves_it_is_told_are_stale() {
        let term = |n: u64| Sum([n, 0, 0, 0]);
        let mut tree = Tree::new();
        for leaf in [1, 3, 5, 7] {
            tree.add(leaf, term(u64::from(leaf)));
        }
        let mut fresh = Tree::new();
        fresh.add(0, term(10));
        fresh.add(3, term(30));
        fresh.add(6, term(60));
        tree.replace(&[0, 3, 5, 6], &fresh);
        let leaves: Vec<(u16, Sum)> = tree.leaves().collect();
        assert_eq!(
            leaves,
            vec![
                (0, term(10)),
                (1, term(1)),
                (3, term(30)),
                (6, term(60)),
                (7, term(7))
            ]
        );
        assert_eq!(tree.bytes(), 5 * 34);
        tree.add(2, term(2));
        tree.add(2, Sum([u64::MAX - 1, u64::MAX, u64::MAX, u64::MAX]));
        assert_eq!(tree.leaf(2), Sum::ZERO);
        assert_eq!(tree.len(), 5);
    }

    #[test]
    fn a_node_covers_the_leaves_of_its_children() {
        assert_eq!(Node::ROOT.leaves(), 0..=u16::MAX);
        let mut leaves = 0usize;
        for child in Node::ROOT.children() {
            assert!(child.is_valid());
            leaves += child.leaves().count();
        }
        assert_eq!(leaves, LEAVES);
        let leaf = Node::leaf(0x1234);
        assert_eq!(leaf.leaves(), 0x1234..=0x1234);
        assert_eq!(leaf.children().count(), 0);
        let (first, next) = leaf_range(0x1234);
        assert_eq!(object_leaf(&first), 0x1234);
        assert_eq!(next.map(|id| object_leaf(&id)), Some(0x1235));
        assert_eq!(leaf_range(u16::MAX).1, None);
    }
}
