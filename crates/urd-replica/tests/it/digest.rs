//! The set digests: two sets are equal exactly when their digests are, a set built to cancel
//! under an XOR of its terms does not cancel in a sum, and the tree's nodes are the sums of
//! the leaves under them.

use std::collections::BTreeSet;

use urd_replica::digest::{
    self, DEPTH, Node, Secret, Sum, Tree, digest_of, object_leaf, object_term,
};
use urd_types::Hash;

fn secret() -> Secret {
    Secret::from_bytes([7; 32])
}

/// Id number `n`: a hash of it.
fn id(n: u64) -> Hash {
    Hash::from_bytes(*blake3::hash(&n.to_le_bytes()).as_bytes())
}

/// A generator of numbers, the same from run to run.
struct Numbers(u64);

impl Numbers {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    /// A set of up to `len` numbers below `n`.
    fn set(&mut self, n: u64, len: u64) -> BTreeSet<u64> {
        let count = self.below(len + 1);
        (0..count).map(|_| self.below(n)).collect()
    }
}

#[test]
fn two_sets_are_equal_exactly_when_their_digests_are() {
    let mut numbers = Numbers(0x5eed);
    let mut equal = 0;
    for _ in 0..2000 {
        let one = numbers.set(48, 30);
        // Often the same set, or one that differs by an id or two.
        let other = match numbers.below(3) {
            0 => one.clone(),
            1 => {
                let mut near = one.clone();
                let n = numbers.below(48);
                if !near.remove(&n) {
                    near.insert(n);
                }
                near
            }
            _ => numbers.set(48, 30),
        };
        let ones: Vec<Hash> = one.iter().map(|n| id(*n)).collect();
        let others: Vec<Hash> = other.iter().map(|n| id(*n)).collect();
        let (a, b) = (digest_of(&secret(), &ones), digest_of(&secret(), &others));
        assert_eq!(a == b, one == other, "{one:?} and {other:?}");
        equal += usize::from(one == other);
        // Nor does the order, or a shorter digest, change what is equal.
        let reversed: Vec<Hash> = ones.iter().rev().copied().collect();
        assert_eq!(digest_of(&secret(), &reversed), a);
        assert_eq!(a.short() == b.short(), one == other);
    }
    assert!(equal > 500, "{equal}");
}

#[test]
fn a_node_of_the_tree_is_the_sum_of_the_leaves_under_it() {
    let mut numbers = Numbers(0xfeed);
    for _ in 0..300 {
        let ids: Vec<Hash> = numbers.set(100_000, 300).iter().map(|n| id(*n)).collect();
        let mut tree = Tree::new();
        for one in &ids {
            tree.add(object_leaf(one), object_term(&secret(), one));
        }
        assert_eq!(tree.root(), digest_of(&secret(), &ids));
        let level = u8::try_from(numbers.below(u64::from(DEPTH) + 1)).unwrap();
        let index = u32::try_from(numbers.below(1 << (4 * u32::from(level)))).unwrap();
        let node = Node { level, index };
        let under: Vec<Hash> = ids
            .iter()
            .copied()
            .filter(|one| node.leaves().contains(&object_leaf(one)))
            .collect();
        assert_eq!(tree.node(node), digest_of(&secret(), &under));
        let children = node.children().fold(Sum::ZERO, |mut sum, child| {
            sum.add(tree.node(child));
            sum
        });
        if !node.is_leaf() {
            assert_eq!(children, tree.node(node));
        }
        assert_eq!(Tree::decode(&tree.encode()), Some(tree.clone()));
        // A leaf's digest is 32 bytes and its number 2, on the disk.
        assert_eq!(tree.encode().len(), 34 * tree.len());
    }
}

/// A subset of `terms`, not empty, whose XOR is zero: found by elimination over the 256
/// bits, as a writer who sees the terms would. Its members by their places in `terms`.
fn cancelling_under_xor(terms: &[Sum]) -> Vec<usize> {
    // Each row: a term, reduced, and the set of the terms it is the XOR of.
    let mut rows: Vec<(Sum, BTreeSet<usize>)> = Vec::new();
    for (at, term) in terms.iter().enumerate() {
        let mut value = *term;
        let mut made_of = BTreeSet::from([at]);
        for (pivot, pivot_of) in &rows {
            let bit = highest_bit(*pivot).expect("rows are not zero");
            if bit_set(value, bit) {
                value = value.xor(*pivot);
                made_of = made_of.symmetric_difference(pivot_of).copied().collect();
            }
        }
        if value.is_zero() {
            return made_of.into_iter().collect();
        }
        rows.push((value, made_of));
        rows.sort_by_key(|(value, _)| std::cmp::Reverse(highest_bit(*value)));
    }
    panic!(
        "{} terms of 256 bits are always dependent past 256",
        terms.len()
    );
}

fn bit_set(sum: Sum, bit: usize) -> bool {
    sum.to_bytes()[bit / 8] >> (bit % 8) & 1 == 1
}

fn highest_bit(sum: Sum) -> Option<usize> {
    (0..256).rev().find(|bit| bit_set(sum, *bit))
}

#[test]
fn a_set_built_to_cancel_under_xor_does_not_cancel_in_the_sum() {
    let secret = secret();
    let ids: Vec<Hash> = (0..300).map(id).collect();
    let terms: Vec<Sum> = ids.iter().map(|one| object_term(&secret, one)).collect();
    let subset = cancelling_under_xor(&terms);
    assert!(subset.len() > 1, "{subset:?}");
    let xor = subset.iter().fold(Sum::ZERO, |acc, &at| acc.xor(terms[at]));
    assert!(xor.is_zero(), "the subset cancels under XOR");
    let sum = subset.iter().fold(Sum::ZERO, |mut acc, &at| {
        acc.add(terms[at]);
        acc
    });
    assert!(!sum.is_zero(), "the subset cancels in the sum too");
    // A node that lacks exactly that subset has another digest than one that holds all.
    let all = digest_of(&secret, &ids);
    let lacking: Vec<Hash> = ids
        .iter()
        .enumerate()
        .filter(|(at, _)| !subset.contains(at))
        .map(|(_, one)| *one)
        .collect();
    assert_ne!(digest_of(&secret, &lacking), all);
    // With another secret, every term is another: no term is known without the secret.
    let other = Secret::from_bytes([8; 32]);
    assert_ne!(object_term(&other, &ids[0]), terms[0]);
    assert_eq!(
        digest::leaf_range(object_leaf(&ids[0])).0.as_bytes()[..2],
        ids[0].as_bytes()[..2]
    );
}
