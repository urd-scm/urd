//! Git's ids that never change, held in memory and bounded: the git blob id of a content,
//! and git's id of a plain directory. See the [crate
//! documentation](crate#facts-held-in-memory).

use std::fmt;
use std::mem::size_of;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use urd_git::oid::Oid;
use urd_types::Hash;
use urd_types::id::{ContentId, TreeId};

/// The entries of a bucket: an entry goes to one of its two buckets, and is looked for in
/// those two only.
const WAYS: usize = 8;

/// The buckets of a chunk, the unit the table grows by.
const CHUNK_BUCKETS: usize = 31;

/// The entries of a chunk: 248, of 64 bytes each, so that a chunk and its pointer take
/// 15,888 bytes, and 4,096 of them fit in 64 MiB.
const CHUNK_SLOTS: usize = CHUNK_BUCKETS * WAYS;

/// What a slot holds.
const EMPTY: u8 = 0;
const BLOB: u8 = 1;
const TREE: u8 = 2;

/// One entry: the 32 bytes of an id, the 20 of git's, what kind of fact it is, and when it
/// was last used.
#[derive(Clone, Copy)]
struct Slot {
    key: [u8; Hash::LEN],
    value: [u8; 20],
    kind: u8,
    used: u64,
}

const VACANT: Slot = Slot {
    key: [0; Hash::LEN],
    value: [0; 20],
    kind: EMPTY,
    used: 0,
};

/// The bytes of a chunk, and of the pointer to it.
const CHUNK_BYTES: usize = CHUNK_SLOTS * size_of::<Slot>() + size_of::<Box<[Slot]>>();

/// The bytes the cache holds whatever it holds: the table and its lock, and the counts of
/// the shared allocation they are in.
const FIXED_BYTES: usize = size_of::<Mutex<Table>>() + 2 * size_of::<usize>();

/// Git's ids that never change, held in memory, at most [`bound`](Self::bound) bytes of it:
/// the git blob id of a content (a function of its bytes), and git's id of a **plain**
/// directory, one with nothing kept outside Urd's tree at or below it (a function of its
/// [`TreeId`]). They are the facts that the records of contents' infos and of directories'
/// git ids hold: a derivation of [`GitTree`](crate::GitTree) with a cache
/// ([`derive_with`](crate::derive_with)) reads the record of a fact only when the cache
/// does not hold it, and gives the same value, byte for byte, writing the same records.
///
/// A fact is learned from its record once read, or written: a directory computed is
/// learned once its record is written. So, over one store, every fact the cache holds is
/// in the store too. The facts are the same in every repository, so a cache may serve
/// several; the records it spares reading are not written then.
///
/// # Bound and eviction
///
/// The cache is a table of slots of 64 bytes, in buckets of eight. An id has two buckets,
/// which its first eight bytes and its next eight choose; it goes to the emptier, and is
/// compared there whole. Two choices keep the buckets even: the table fills to about half
/// before a bucket and its other choice are both full. The table starts empty, and takes
/// chunks of 248 slots as it fills, doubling when a fact finds both its buckets full, up to
/// the most that its bound holds with every byte counted ([`bytes`](Self::bytes)): 4,096
/// chunks, 1,015,808 facts, in 64 MiB. Once the table is at its largest, a fact that finds
/// both its buckets full takes the place of the one of them that was used least recently:
/// a hit or a fact learned marks it used. A cache too small for one chunk holds nothing.
///
/// Clones share one cache; it serves many tasks at once, each holding its lock for a
/// lookup or a learning of a directory's facts, never across a wait.
#[derive(Clone)]
pub struct GitIdCache {
    table: Arc<Mutex<Table>>,
    bound: usize,
}

/// The table: its chunks, and the clock of its uses.
struct Table {
    /// The chunks, each [`CHUNK_SLOTS`] slots long: their number is a power of two, at most
    /// `max_chunks`; the pointers are allocated for `max_chunks` with the first chunk.
    chunks: Vec<Box<[Slot]>>,
    max_chunks: usize,
    /// The slots that hold a fact.
    len: usize,
    /// The clock of uses: raised at each hit and each fact learned.
    tick: u64,
}

impl GitIdCache {
    /// An empty cache that holds at most `bound` bytes.
    pub fn new(bound: usize) -> Self {
        let mut max_chunks = 0_usize;
        while let Some(next) = max_chunks.checked_mul(2).map(|n| n.max(1))
            && next
                .checked_mul(CHUNK_BYTES)
                .and_then(|bytes| bytes.checked_add(FIXED_BYTES))
                .is_some_and(|bytes| bytes <= bound)
        {
            max_chunks = next;
        }
        Self {
            table: Arc::new(Mutex::new(Table {
                chunks: Vec::new(),
                max_chunks,
                len: 0,
                tick: 0,
            })),
            bound,
        }
    }

    /// The most bytes the cache holds.
    pub fn bound(&self) -> usize {
        self.bound
    }

    /// The bytes the cache holds now: its slots, the pointers to them, the table and its
    /// lock. At most [`bound`](Self::bound).
    pub fn bytes(&self) -> usize {
        let table = self.lock();
        FIXED_BYTES
            + table.chunks.capacity() * size_of::<Box<[Slot]>>()
            + table.chunks.len() * CHUNK_SLOTS * size_of::<Slot>()
    }

    /// The most facts the cache holds, at its largest.
    pub fn capacity(&self) -> usize {
        self.lock().max_chunks * CHUNK_SLOTS
    }

    /// The facts the cache holds now.
    pub fn len(&self) -> usize {
        self.lock().len
    }

    /// Whether the cache holds no fact.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The git blob id of `content`, if the cache holds it.
    pub fn blob(&self, content: ContentId) -> Option<Oid> {
        self.lock().get(BLOB, content.hash()).map(Oid::from_sha1)
    }

    /// Git's id of the plain directory `tree`, if the cache holds it.
    pub fn tree(&self, tree: TreeId) -> Option<Oid> {
        self.lock().get(TREE, tree.hash()).map(Oid::from_sha1)
    }

    /// Looks up many facts under one lock: `blob` for each content of `contents`, then
    /// `tree` for each directory of `trees`, each answer given to `found` with its place.
    pub(crate) fn look_up(
        &self,
        contents: impl IntoIterator<Item = (usize, ContentId)>,
        trees: impl IntoIterator<Item = (usize, TreeId)>,
        mut found: impl FnMut(usize, Oid),
    ) {
        let mut table = self.lock();
        for (at, content) in contents {
            if let Some(id) = table.get(BLOB, content.hash()) {
                found(at, Oid::from_sha1(id));
            }
        }
        for (at, tree) in trees {
            if let Some(id) = table.get(TREE, tree.hash()) {
                found(at, Oid::from_sha1(id));
            }
        }
    }

    /// Learns, under one lock, the git blob id of each content of `blobs` and git's id of
    /// each plain directory of `trees`: each read from its record, or written to it.
    pub(crate) fn learn(&self, blobs: &[(ContentId, Oid)], trees: &[(TreeId, Oid)]) {
        if blobs.is_empty() && trees.is_empty() {
            return;
        }
        let mut table = self.lock();
        // An id of SHA-1 is 20 bytes: one of another length is not held.
        for (content, id) in blobs {
            if let Ok(value) = <[u8; 20]>::try_from(id.as_bytes()) {
                table.insert(BLOB, content.hash(), value);
            }
        }
        for (tree, id) in trees {
            if let Ok(value) = <[u8; 20]>::try_from(id.as_bytes()) {
                table.insert(TREE, tree.hash(), value);
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, Table> {
        // Every change to the table is whole before the lock is let go: a panic elsewhere
        // can't leave it half done.
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Shows what the cache holds, not the facts.
impl fmt::Debug for GitIdCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitIdCache")
            .field("facts", &self.len())
            .field("bytes", &self.bytes())
            .field("bound", &self.bound)
            .finish_non_exhaustive()
    }
}

impl Table {
    /// The number of buckets.
    fn buckets(&self) -> usize {
        self.chunks.len() * CHUNK_BUCKETS
    }

    /// The bucket that the bytes `part` (0 or 1) of `key` choose among `buckets`: its eight
    /// bytes from `8 × part`, as a number below 2⁶⁴, scaled to the buckets. Doubling the
    /// buckets sends a fact of bucket `b`, by the part that chose it, to `2b` or `2b + 1`.
    fn bucket_of(key: &[u8; Hash::LEN], part: usize, buckets: usize) -> usize {
        let mut eight = [0; 8];
        eight.copy_from_slice(&key[8 * part..8 * part + 8]);
        let wide = u128::from(u64::from_le_bytes(eight)) * buckets as u128;
        // Below `buckets`, which is a `usize`.
        usize::try_from(wide >> 64).unwrap_or(0)
    }

    /// The two buckets of `key`.
    fn buckets_of(&self, key: &[u8; Hash::LEN]) -> [usize; 2] {
        let buckets = self.buckets();
        [
            Self::bucket_of(key, 0, buckets),
            Self::bucket_of(key, 1, buckets),
        ]
    }

    /// The slots of bucket `bucket`.
    fn slots(&mut self, bucket: usize) -> &mut [Slot] {
        let (chunk, at) = (bucket / CHUNK_BUCKETS, (bucket % CHUNK_BUCKETS) * WAYS);
        match self.chunks.get_mut(chunk) {
            Some(chunk) => &mut chunk[at..at + WAYS],
            None => &mut [],
        }
    }

    /// The slot that holds the fact `kind` of `key`, in either of its buckets.
    fn find(&mut self, kind: u8, key: &[u8; Hash::LEN]) -> Option<&mut Slot> {
        let [first, second] = self.buckets_of(key);
        let holds = |slot: &&mut Slot| slot.kind == kind && slot.key == *key;
        if self.slots(first).iter_mut().any(|slot| holds(&slot)) {
            return self.slots(first).iter_mut().find(holds);
        }
        self.slots(second).iter_mut().find(holds)
    }

    fn get(&mut self, kind: u8, key: Hash) -> Option<[u8; 20]> {
        if self.chunks.is_empty() {
            return None;
        }
        self.tick += 1;
        let tick = self.tick;
        let slot = self.find(kind, key.as_bytes())?;
        slot.used = tick;
        Some(slot.value)
    }

    fn insert(&mut self, kind: u8, key: Hash, value: [u8; 20]) {
        if self.max_chunks == 0 {
            return;
        }
        if self.chunks.is_empty() {
            self.chunks.reserve_exact(self.max_chunks);
            self.chunks.push(new_chunk());
        }
        let key = *key.as_bytes();
        self.tick += 1;
        let fact = Slot {
            key,
            value,
            kind,
            used: self.tick,
        };
        if let Some(slot) = self.find(kind, &key) {
            *slot = fact;
            return;
        }
        loop {
            let [first, second] = self.buckets_of(&key);
            let free = |table: &mut Self, bucket| {
                table
                    .slots(bucket)
                    .iter()
                    .filter(|slot| slot.kind == EMPTY)
                    .count()
            };
            // The emptier of the two, the first if they are as empty.
            let (free_first, free_second) = (free(self, first), free(self, second));
            let bucket = if free_first >= free_second {
                first
            } else {
                second
            };
            if free_first.max(free_second) > 0 {
                if let Some(slot) = self
                    .slots(bucket)
                    .iter_mut()
                    .find(|slot| slot.kind == EMPTY)
                {
                    *slot = fact;
                    self.len += 1;
                }
                return;
            }
            if self.chunks.len() < self.max_chunks {
                self.double();
                continue;
            }
            // At its largest: the fact used least recently in the two buckets gives way.
            let oldest = |table: &mut Self, bucket| {
                table
                    .slots(bucket)
                    .iter()
                    .map(|slot| slot.used)
                    .min()
                    .unwrap_or(0)
            };
            let bucket = if oldest(self, first) <= oldest(self, second) {
                first
            } else {
                second
            };
            if let Some(slot) = self.slots(bucket).iter_mut().min_by_key(|slot| slot.used) {
                *slot = fact;
            }
            return;
        }
    }

    /// Doubles the buckets: new chunks at the end, then the facts of each bucket, from the
    /// last down, each to `2b` or `2b + 1` by the part of its id that chose `b`: buckets
    /// that no fact of a bucket below goes to, and that take at most the facts of one.
    fn double(&mut self) {
        let before = self.buckets();
        for _ in 0..self.chunks.len() {
            self.chunks.push(new_chunk());
        }
        let after = self.buckets();
        for bucket in (0..before).rev() {
            let mut held = [VACANT; WAYS];
            for (slot, keep) in self.slots(bucket).iter_mut().zip(&mut held) {
                *keep = std::mem::replace(slot, VACANT);
            }
            for fact in held.into_iter().filter(|slot| slot.kind != EMPTY) {
                let part = usize::from(Self::bucket_of(&fact.key, 0, before) != bucket);
                let to = Self::bucket_of(&fact.key, part, after);
                if let Some(slot) = self.slots(to).iter_mut().find(|slot| slot.kind == EMPTY) {
                    *slot = fact;
                }
            }
        }
    }
}

fn new_chunk() -> Box<[Slot]> {
    vec![VACANT; CHUNK_SLOTS].into_boxed_slice()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(first: u64, rest: u64) -> Hash {
        let mut bytes = [0; Hash::LEN];
        bytes[..8].copy_from_slice(&first.to_le_bytes());
        bytes[8..16].copy_from_slice(&rest.to_le_bytes());
        Hash::from_bytes(bytes)
    }

    /// The `n`-th of many ids, spread as hashes are.
    fn spread(n: u64) -> Hash {
        ContentId::of(&n.to_le_bytes()).hash()
    }

    fn oid(n: u64) -> Oid {
        let mut bytes = [0; 20];
        bytes[..8].copy_from_slice(&n.to_le_bytes());
        Oid::from_sha1(bytes)
    }

    #[test]
    fn a_slot_is_64_bytes_and_4096_chunks_fit_in_64_mib() {
        assert_eq!(size_of::<Slot>(), 64);
        let cache = GitIdCache::new(64 << 20);
        assert_eq!(cache.capacity(), 4_096 * 248);
        const { assert!(FIXED_BYTES + 4_096 * CHUNK_BYTES <= 64 << 20) };
        assert!(GitIdCache::new(1 << 20).capacity() > 0);
    }

    #[test]
    fn a_cache_too_small_for_a_chunk_holds_nothing() {
        for bound in [0, FIXED_BYTES, FIXED_BYTES + CHUNK_BYTES - 1] {
            let cache = GitIdCache::new(bound);
            cache.learn(&[(ContentId::from_hash(spread(1)), oid(1))], &[]);
            assert_eq!(cache.capacity(), 0);
            assert_eq!(cache.blob(ContentId::from_hash(spread(1))), None);
            assert!(cache.is_empty());
            assert!(cache.bytes() <= bound.max(FIXED_BYTES));
        }
        let one = GitIdCache::new(FIXED_BYTES + CHUNK_BYTES);
        assert_eq!(one.capacity(), CHUNK_SLOTS);
    }

    #[test]
    fn ids_that_share_their_first_eight_bytes_are_two_facts() {
        let cache = GitIdCache::new(1 << 20);
        let (a, b) = (hash(7, 1), hash(7, 2));
        cache.learn(
            &[(ContentId::from_hash(a), oid(1))],
            &[(TreeId::from_hash(b), oid(2))],
        );
        cache.learn(&[(ContentId::from_hash(b), oid(3))], &[]);
        assert_eq!(cache.blob(ContentId::from_hash(a)), Some(oid(1)));
        assert_eq!(cache.blob(ContentId::from_hash(b)), Some(oid(3)));
        assert_eq!(cache.tree(TreeId::from_hash(b)), Some(oid(2)));
        // A content's id is not a directory's, though the bytes are the same.
        assert_eq!(cache.tree(TreeId::from_hash(a)), None);
        assert_eq!(cache.len(), 3);
    }

    #[test]
    fn the_cache_grows_by_doubling_and_keeps_every_fact_until_it_is_full() {
        let cache = GitIdCache::new(64 << 20);
        let facts: Vec<(ContentId, Oid)> = (0..20_000)
            .map(|n| (ContentId::from_hash(spread(n)), oid(n)))
            .collect();
        for chunk in facts.chunks(100) {
            cache.learn(chunk, &[]);
        }
        assert_eq!(cache.len(), facts.len());
        for (content, id) in &facts {
            assert_eq!(cache.blob(*content), Some(*id));
        }
        let table = cache.lock();
        assert!(table.chunks.len().is_power_of_two());
        assert!(table.chunks.len() < table.max_chunks);
        // Two choices keep it dense: at most two slots for each fact it holds.
        let slots = table.chunks.len() * CHUNK_SLOTS;
        assert!(
            slots <= 2 * facts.len(),
            "{slots} slots for {}",
            facts.len()
        );
    }

    #[test]
    fn a_fact_in_either_of_its_buckets_is_found_through_every_doubling() {
        let cache = GitIdCache::new(64 << 20);
        // Ids whose first eight bytes are one: all choose one bucket first, so that most
        // go to their other, and doubling moves each by the part that chose its bucket.
        let facts: Vec<(ContentId, Oid)> = (0..400_u64)
            .map(|n| {
                (
                    ContentId::from_hash(hash(42, n.wrapping_mul(0x9e37_79b9_7f4a_7c15))),
                    oid(n),
                )
            })
            .collect();
        for fact in &facts {
            cache.learn(std::slice::from_ref(fact), &[]);
            for (content, id) in &facts[..=facts.iter().position(|f| f == fact).unwrap()] {
                assert_eq!(cache.blob(*content), Some(*id));
            }
        }
        assert_eq!(cache.len(), 400);
        assert!(cache.lock().chunks.len() > 1, "the table doubled");
    }

    #[test]
    fn at_its_bound_the_cache_holds_the_facts_used_last() {
        // Eight chunks: 1,984 facts at most.
        let bound = FIXED_BYTES + 8 * CHUNK_BYTES;
        let cache = GitIdCache::new(bound);
        assert_eq!(cache.capacity(), 1_984);
        let content = |n: u64| ContentId::from_hash(spread(n));
        // A few facts used all along, among 50,000 that come once.
        let hot: Vec<u64> = (0..20).map(|n| 1_000_000 + n).collect();
        for n in 0..50_000_u64 {
            cache.learn(&[(content(n), oid(n))], &[]);
            if n % 100 == 0 {
                let hot: Vec<(ContentId, Oid)> =
                    hot.iter().map(|&h| (content(h), oid(h))).collect();
                cache.learn(&hot, &[]);
            }
            assert!(cache.bytes() <= bound, "{} bytes", cache.bytes());
            assert!(cache.len() <= cache.capacity());
            for h in &hot {
                if n > 100 {
                    assert_eq!(
                        cache.blob(content(*h)),
                        Some(oid(*h)),
                        "a fact in use evicted"
                    );
                }
            }
        }
        assert!(cache.len() > 1_500, "{} facts held", cache.len());
        // The last facts that came are held; the first are gone.
        for n in 49_990..50_000 {
            assert_eq!(cache.blob(content(n)), Some(oid(n)));
        }
        let first = (0..100)
            .filter(|&n| cache.blob(content(n)).is_some())
            .count();
        assert_eq!(first, 0, "facts of long ago held");
    }
}
