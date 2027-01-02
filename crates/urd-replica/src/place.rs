//! Placement: on which store nodes a key lives.
//!
//! Every object and every record of a repository has `R` **owners** among the store nodes
//! of the map, found by rendezvous hashing (highest random weight): each node gets a score
//! for the key, a function of the key, the node and its capacity alone, and the key lives on
//! the nodes of the best scores. So every reader and every writer that holds the same map
//! finds the same owners with no table to share, and a node added to the map takes from
//! each other node only the keys it now scores best for: nothing else moves.
//!
//! # The score
//!
//! The key is digested once with BLAKE3, with the repository and what the key is (an object's
//! id, or a record's key, in separate domains); each node's number once, when the map is read.
//! The score of a node for a key is `-ln(u) / capacity`, where `u` in `(0, 1)` comes from the
//! two digests mixed; the lowest score is the best. That is weighted rendezvous hashing: a
//! node's chance to be first is its share of the capacity.
//!
//! Every reader must find the same owners, on every system: so the logarithm is computed
//! here with additions, multiplications and divisions alone, which IEEE 754 rounds the same
//! everywhere, and never with the system's mathematics library, which may differ in its
//! last bit. Two equal scores are ordered by the nodes' numbers.
//!
//! # Failure domains
//!
//! The `R` owners are taken in the order of their scores, skipping a node whose failure
//! domain an owner taken before has, while there are enough domains; then, if there are fewer
//! domains than `R`, the nodes skipped, in the same order: distinct nodes always, distinct
//! domains while there are enough. The **fallbacks** of a key follow its owners: the other
//! nodes, in the order of their scores. A write that an owner can't take goes to the first
//! fallback that can, with a hint naming the owner; a read that finds the key at no owner
//! asks the fallbacks, where such a hint may be (see [`crate::replicated`]).

use urd_types::Hash;

use crate::RepoKey;
use crate::map::{Map, NodeId};

/// What a key names: an object, by its id, or a record, by its key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key<'a> {
    /// An object, in any namespace: an object lives on the same nodes in every namespace,
    /// so that a copy from a bubble to the permanent store stays on them.
    Object(Hash),
    /// A set-once record.
    Record(&'a [u8]),
}

/// Where the keys of one version of the map live, and where they lived in the maps before
/// it whose keys are still moving.
#[derive(Clone, Debug)]
pub struct Placement {
    epoch: u64,
    nodes: Vec<Candidate>,
    /// The placements of the maps before, oldest first.
    before: Vec<Self>,
}

/// A store node, as placement reads it.
#[derive(Clone, Debug)]
struct Candidate {
    id: NodeId,
    /// The digest of its number.
    seed: u64,
    /// Its capacity.
    weight: f64,
    /// Its failure domain, as a number: the same for nodes of the same domain.
    domain: usize,
}

/// The nodes of a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    /// Its owners, best first: `R` of them, or every store node if there are fewer.
    pub owners: Vec<NodeId>,
    /// The nodes after them, best first, as many as asked and as there are.
    pub fallbacks: Vec<NodeId>,
}

impl Placement {
    /// The placement of the store nodes of `map`: those with the role `store` and some
    /// capacity.
    pub fn new(map: &Map) -> Self {
        let mut domains: Vec<&str> = Vec::new();
        let nodes = map
            .stores()
            .map(|member| {
                let domain = if let Some(at) = domains.iter().position(|d| *d == member.domain) {
                    at
                } else {
                    domains.push(&member.domain);
                    domains.len() - 1
                };
                Candidate {
                    id: member.node,
                    seed: node_seed(member.node),
                    #[allow(clippy::cast_precision_loss, reason = "a weight, not a count")]
                    weight: member.capacity as f64,
                    domain,
                }
            })
            .collect();
        Self {
            epoch: map.epoch,
            nodes,
            before: map.before.iter().map(Self::new).collect(),
        }
    }

    /// The epoch of the map it places on.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The epochs of its map and of those before it: see [`Map::epochs`].
    pub fn epochs(&self) -> Vec<u64> {
        let mut epochs: Vec<u64> = self.before.iter().map(|p| p.epoch).collect();
        epochs.push(self.epoch);
        epochs
    }

    /// The placements of the maps before it whose keys are still moving, oldest first.
    pub fn before(&self) -> &[Self] {
        &self.before
    }

    /// The owners of `key` of `repo` in each map whose keys may be on them: this one's
    /// first, then those before, newest first; `replicas` of them in each, or every store
    /// node of a map with fewer.
    pub fn owners_by_map(&self, repo: &RepoKey, key: Key<'_>, replicas: usize) -> Vec<Vec<NodeId>> {
        std::iter::once(self)
            .chain(self.before.iter().rev())
            .map(|placement| {
                let replicas = replicas.min(placement.len()).max(1);
                placement.place(repo, key, replicas, 0).owners
            })
            .collect()
    }

    /// The owners of `key` of `repo` in the maps before this one that are not its owners
    /// in this one, newest map first, each once.
    pub fn old_owners(&self, repo: &RepoKey, key: Key<'_>, replicas: usize) -> Vec<NodeId> {
        let mut by_map = self.owners_by_map(repo, key, replicas).into_iter();
        let now = by_map.next().unwrap_or_default();
        let mut old = Vec::new();
        for node in by_map.flatten() {
            if !now.contains(&node) && !old.contains(&node) {
                old.push(node);
            }
        }
        old
    }

    /// The store nodes, in the map's order.
    pub fn nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.nodes.iter().map(|node| node.id)
    }

    /// How many store nodes there are.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether there is no store node.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Every store node, in the order of its score for `key` of `repo`, best first.
    pub fn order(&self, repo: &RepoKey, key: Key<'_>) -> Vec<NodeId> {
        self.ranked(repo, key)
            .into_iter()
            .map(|at| self.nodes[at].id)
            .collect()
    }

    /// The owners of `key` of `repo`, `replicas` of them in distinct failure domains while
    /// there are enough, and then up to `fallbacks` more nodes (see the
    /// [module documentation](self)).
    pub fn place(&self, repo: &RepoKey, key: Key<'_>, replicas: usize, fallbacks: usize) -> Placed {
        let ranked = self.ranked(repo, key);
        let mut owners: Vec<usize> = Vec::with_capacity(replicas);
        let mut skipped = Vec::new();
        for &at in &ranked {
            if owners.len() == replicas {
                break;
            }
            let domain = self.nodes[at].domain;
            if owners.iter().any(|&o| self.nodes[o].domain == domain) {
                skipped.push(at);
            } else {
                owners.push(at);
            }
        }
        let missing = replicas.saturating_sub(owners.len());
        owners.extend(skipped.into_iter().take(missing));
        let rest = ranked
            .iter()
            .filter(|at| !owners.contains(at))
            .take(fallbacks)
            .map(|&at| self.nodes[at].id)
            .collect();
        Placed {
            owners: owners.into_iter().map(|at| self.nodes[at].id).collect(),
            fallbacks: rest,
        }
    }

    /// The positions of the nodes in [`Self::nodes`], best first for `key`.
    fn ranked(&self, repo: &RepoKey, key: Key<'_>) -> Vec<usize> {
        let digest = key_digest(repo, key);
        let mut scored: Vec<(f64, NodeId, usize)> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(at, node)| (score(digest, node), node.id, at))
            .collect();
        scored.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, _, at)| at).collect()
    }
}

/// The score of `node` for the key of digest `digest`: the lowest is the best.
fn score(digest: u64, node: &Candidate) -> f64 {
    let mixed = mix(digest ^ node.seed);
    // 53 random bits, as a number in (0, 1): never 0, never 1.
    #[allow(clippy::cast_precision_loss, reason = "53 bits fit a double exactly")]
    let u = ((mixed >> 11) as f64 + 0.5) * (1.0 / (1u64 << 53) as f64);
    -ln(u) / node.weight
}

/// The digest of the number of `node`.
fn node_seed(node: NodeId) -> u64 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"urd placement node\0");
    hasher.update(&node.get().to_le_bytes());
    first_word(&hasher.finalize())
}

/// The digest of `key` of `repo`.
fn key_digest(repo: &RepoKey, key: Key<'_>) -> u64 {
    let mut hasher = blake3::Hasher::new();
    match key {
        Key::Object(id) => {
            hasher.update(b"urd placement object\0");
            hasher.update(repo.as_bytes());
            hasher.update(id.as_bytes());
        }
        Key::Record(key) => {
            hasher.update(b"urd placement record\0");
            hasher.update(repo.as_bytes());
            hasher.update(key);
        }
    }
    first_word(&hasher.finalize())
}

/// The first 8 bytes of `hash`, as a number.
fn first_word(hash: &blake3::Hash) -> u64 {
    let mut word = [0; 8];
    word.copy_from_slice(&hash.as_bytes()[..8]);
    u64::from_le_bytes(word)
}

/// Mixes the bits of `z` (the finalizer of SplitMix64): a bijection in which each bit of the
/// result depends on every bit of `z`.
const fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// The natural logarithm of `x`, for `x` in `(0, 1]`, with IEEE 754's basic operations
/// alone, so that every system computes the same bits: `x = m · 2^e` with `m` in
/// `[√½, √2)`, and `ln m = 2·atanh(s)`, `s = (m − 1)/(m + 1)`, summed as its series, whose
/// terms fall by at least 33 times each (`|s| ≤ 0.172`): 14 terms are below the last bit.
fn ln(x: f64) -> f64 {
    const LN_2: f64 = std::f64::consts::LN_2;
    const SQRT_2: f64 = std::f64::consts::SQRT_2;
    let bits = x.to_bits();
    #[allow(clippy::cast_possible_wrap, reason = "an exponent of 11 bits")]
    let mut exponent = ((bits >> 52) & 0x7ff) as i64 - 1023;
    let mut mantissa = f64::from_bits((bits & 0x000f_ffff_ffff_ffff) | 0x3ff0_0000_0000_0000);
    if mantissa >= SQRT_2 {
        mantissa /= 2.0;
        exponent += 1;
    }
    let s = (mantissa - 1.0) / (mantissa + 1.0);
    let s2 = s * s;
    let mut term = s;
    let mut sum = 0.0;
    let mut divisor = 1.0;
    for _ in 0..14 {
        sum += term / divisor;
        term *= s2;
        divisor += 2.0;
    }
    #[allow(clippy::cast_precision_loss, reason = "an exponent of 11 bits")]
    let scaled = exponent as f64 * LN_2;
    2.0 * sum + scaled
}

#[cfg(test)]
mod tests {
    use super::ln;

    #[test]
    fn the_logarithm_is_the_systems_within_a_bit_or_two() {
        let mut x = 1.0f64;
        for _ in 0..2000 {
            let (ours, system) = (ln(x), x.ln());
            let ulp = f64::EPSILON * system.abs().max(1.0);
            assert!(
                (ours - system).abs() <= 4.0 * ulp,
                "ln({x}): {ours} and {system}"
            );
            x *= 0.981;
        }
    }
}
