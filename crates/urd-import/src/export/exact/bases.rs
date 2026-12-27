//! The bases of deltas: for each path, the last object of a kind written there in the pack
//! being written, which the next one written at the path is a delta of.
//!
//! A file or a directory usually changes a little from one version to the next, so the
//! version written before at the same path is a good base, found without a search, as `git
//! fast-import` finds it. Each base is in the pack being written, before the object that
//! is a delta of it: the bases are forgotten when the pack is given to git. A chain of
//! deltas is at most [`MAX_DEPTH`] long, as `git gc` makes them: past it, the object is
//! written whole, and starts a chain. What the bases hold is bounded in bytes: past
//! [`Bases::new`]'s limit, the paths written longest ago are forgotten, and their next
//! version is written whole.

use std::collections::BTreeMap;
use std::sync::Arc;

use urd_git::oid::Oid;

/// The most deltas a chain holds, from an object written whole to the last: git's own
/// limit when it packs (`pack.depth`), and `git fast-import`'s.
pub(crate) const MAX_DEPTH: u32 = 50;

/// An object written, which a later one may be a delta of.
#[derive(Clone, Debug)]
pub(crate) struct Base {
    /// Its id.
    pub(crate) id: Oid,
    /// Its bytes.
    pub(crate) bytes: Arc<Vec<u8>>,
}

/// What is kept of the last object written at a path.
struct Last {
    base: Base,
    /// How many deltas lead to it from an object written whole: 0 for one written whole,
    /// and as many as if each delta offered were made.
    depth: u32,
    /// When it was last used, counted in uses.
    age: u64,
}

/// The last object of one kind written at each path, bounded in bytes.
pub(crate) struct Bases {
    by_path: BTreeMap<Vec<u8>, Last>,
    /// The paths by the time of their last use.
    ages: BTreeMap<u64, Vec<u8>>,
    clock: u64,
    /// The bytes of the objects held.
    held: usize,
    /// The most bytes held; an object larger than a quarter of it is never a base, nor a
    /// delta.
    limit: usize,
}

impl Bases {
    /// Bases of at most `limit` bytes in all.
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            by_path: BTreeMap::new(),
            ages: BTreeMap::new(),
            clock: 0,
            held: 0,
            limit,
        }
    }

    /// The object `id` of bytes `bytes` is written at `path`: gives the base it may be
    /// written as a delta of, the last object written at the path, unless the chain would
    /// be too long; and keeps it as the base of the next.
    pub(crate) fn next(&mut self, path: &[u8], id: Oid, bytes: &Arc<Vec<u8>>) -> Option<Base> {
        let large = bytes.len() > self.limit / 4;
        let last = self.by_path.remove(path);
        if let Some(last) = &last {
            self.ages.remove(&last.age);
            self.held -= last.base.bytes.len();
        }
        let base = last.filter(|last| !large && last.depth < MAX_DEPTH && last.base.id != id);
        if large {
            return None;
        }
        let depth = base.as_ref().map_or(0, |base| base.depth + 1);
        self.clock += 1;
        self.ages.insert(self.clock, path.to_vec());
        self.held += bytes.len();
        self.by_path.insert(
            path.to_vec(),
            Last {
                base: Base {
                    id,
                    bytes: Arc::clone(bytes),
                },
                depth,
                age: self.clock,
            },
        );
        while self.held > self.limit {
            let Some((_, oldest)) = self.ages.pop_first() else {
                break;
            };
            if let Some(last) = self.by_path.remove(&oldest) {
                self.held -= last.base.bytes.len();
            }
        }
        base.map(|last| last.base)
    }

    /// Forgets every base: the pack they are in was given to git.
    pub(crate) fn clear(&mut self) {
        self.by_path.clear();
        self.ages.clear();
        self.held = 0;
    }

    /// The bytes of the objects held.
    pub(crate) fn held(&self) -> usize {
        self.held
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use urd_git::oid::Oid;

    use super::{Bases, MAX_DEPTH};

    fn id(n: u8) -> Oid {
        Oid::from_sha1([n; 20])
    }

    #[test]
    fn each_version_is_a_delta_of_the_one_before_until_the_chain_is_too_long() {
        let mut bases = Bases::new(1 << 20);
        let bytes = Arc::new(vec![0; 100]);
        assert!(
            bases.next(b"f", id(0), &bytes).is_none(),
            "the first is whole"
        );
        let mut whole = 1;
        for n in 1..=2 * MAX_DEPTH + 2 {
            let base = bases.next(b"f", id((n % 200) as u8 + 1), &bytes);
            if base.is_none() {
                whole += 1;
            }
        }
        // One whole, then `MAX_DEPTH` deltas, then whole again.
        assert_eq!(whole, 3);
        // Another path has its own.
        assert!(bases.next(b"g", id(9), &bytes).is_none());
        let base = bases.next(b"g", id(10), &bytes).unwrap();
        assert_eq!(base.id, id(9));
        // The same object again is no delta of itself.
        assert!(bases.next(b"g", id(10), &bytes).is_none());
    }

    #[test]
    fn past_the_limit_the_paths_written_longest_ago_are_forgotten() {
        let mut bases = Bases::new(1000);
        let bytes = Arc::new(vec![0; 200]);
        for (n, path) in (0..).zip([b"a", b"b", b"c", b"d", b"e"]) {
            bases.next(path, id(n), &bytes);
        }
        assert_eq!(bases.held(), 1000);
        bases.next(b"f", id(9), &bytes);
        assert_eq!(bases.held(), 1000);
        assert!(
            bases.next(b"a", id(10), &bytes).is_none(),
            "a was forgotten"
        );
        assert_eq!(bases.next(b"f", id(11), &bytes).unwrap().id, id(9));
        // Too large to be a base, or a delta.
        let large = Arc::new(vec![0; 300]);
        assert!(bases.next(b"f", id(12), &large).is_none());
        assert!(bases.next(b"f", id(13), &bytes).is_none());
        bases.clear();
        assert_eq!(bases.held(), 0);
        assert!(bases.next(b"b", id(14), &bytes).is_none());
    }
}
