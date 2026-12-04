//! The map from changeset ids to node indexes.
//!
//! A general hash map would store each 32-byte id a second time, next to its index. This
//! table stores only the 4-byte index, and compares the id it looks for with the one the
//! graph keeps at that index. Ids are uniform hashes, so a few of their bytes make a good
//! hash already; they are multiplied by an odd number drawn from the table's seed, so that
//! ids crafted to collide under one seed don't collide under another. The seed comes from
//! the caller: this crate reads no randomness of its own. Nodes are never removed, so the
//! table needs no deletion markers.
//!
//! Nothing iterates over the table: no result can depend on where an index sits in it, nor
//! on the seed.

use urd_types::id::ChangesetId;

/// A slot that holds no index.
const EMPTY: u32 = u32::MAX;

/// The smallest table, in slots.
const MIN_SLOTS: usize = 16;

/// An open-addressing table of node indexes, keyed by the ids the graph keeps for them.
#[derive(Clone)]
pub(crate) struct IdIndex {
    /// A power of two of slots, each [`EMPTY`] or a node index. At most three quarters are
    /// full, so a probe always ends.
    slots: Vec<u32>,
    /// The number of full slots.
    len: usize,
    /// An odd number drawn from the seed: the hash of an id is its first eight bytes times
    /// this.
    multiplier: u64,
}

/// Spreads `seed` over all 64 bits, so that seeds that are close, or small, still give
/// unrelated multipliers.
fn mix(seed: u64) -> u64 {
    let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

impl IdIndex {
    /// An empty table, seeded with `seed`.
    pub(crate) fn new(seed: u64) -> Self {
        Self {
            slots: Vec::new(),
            len: 0,
            multiplier: mix(seed) | 1,
        }
    }

    /// The index of `id`, given the ids of the graph by index.
    pub(crate) fn find(&self, ids: &[ChangesetId], id: ChangesetId) -> Option<u32> {
        if self.slots.is_empty() {
            return None;
        }
        let mut probe = self.probe(id);
        loop {
            let index = self.slots[probe.slot];
            if index == EMPTY {
                return None;
            }
            if ids[index as usize] == id {
                return Some(index);
            }
            probe.next();
        }
    }

    /// Adds `index`, whose id `ids[index]` is not in the table yet.
    pub(crate) fn insert(&mut self, ids: &[ChangesetId], index: u32) {
        if (self.len + 1) * 4 > self.slots.len() * 3 {
            self.grow(ids);
        }
        self.place(ids[index as usize], index);
        self.len += 1;
    }

    /// The bytes of heap memory the table holds.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.slots.capacity() * size_of::<u32>()
    }

    /// Doubles the table and places every index again.
    fn grow(&mut self, ids: &[ChangesetId]) {
        let slots = (self.slots.len() * 2).max(MIN_SLOTS);
        let old = std::mem::replace(&mut self.slots, vec![EMPTY; slots]);
        for index in old.into_iter().filter(|&index| index != EMPTY) {
            self.place(ids[index as usize], index);
        }
    }

    /// Puts `index` in the first empty slot of the probe sequence of `id`.
    fn place(&mut self, id: ChangesetId, index: u32) {
        let mut probe = self.probe(id);
        while self.slots[probe.slot] != EMPTY {
            probe.next();
        }
        self.slots[probe.slot] = index;
    }

    /// The probe sequence of `id`: its home slot, then triangular steps (1, 2, 3, ...
    /// slots further), which visit every slot of a power-of-two table.
    fn probe(&self, id: ChangesetId) -> Probe {
        let mut first = [0; 8];
        first.copy_from_slice(&id.hash().as_bytes()[..8]);
        let hash = u64::from_le_bytes(first).wrapping_mul(self.multiplier);
        // The high bits of a product are the well-mixed ones. The table has at least
        // `MIN_SLOTS` slots, so the shift is less than 64.
        let bits = self.slots.len().trailing_zeros();
        let home = hash >> (64 - bits);
        let mask = self.slots.len() - 1;
        Probe {
            // `home` has `bits` bits, and the table has `1 << bits` slots: it fits.
            slot: usize::try_from(home).unwrap_or(0) & mask,
            step: 0,
            mask,
        }
    }
}

/// A position in a probe sequence.
struct Probe {
    slot: usize,
    step: usize,
    mask: usize,
}

impl Probe {
    fn next(&mut self) {
        self.step += 1;
        self.slot = (self.slot + self.step) & self.mask;
    }
}
