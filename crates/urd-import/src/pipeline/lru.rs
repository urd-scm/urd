//! Maps that hold at most a number of entries, letting go of those used longest ago:
//! exactly ([`Lru`]), or about ([`Recent`]), at a lookup's cost.

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::mem;

/// A map of at most `limit` entries: an insertion past it lets go of the entry used longest
/// ago. A lookup is a use.
#[derive(Debug)]
pub(crate) struct Lru<K, V> {
    limit: usize,
    /// The time of the last use, counted in uses.
    clock: u64,
    entries: BTreeMap<K, (u64, V)>,
    /// The keys by the time of their last use.
    ages: BTreeMap<u64, K>,
}

impl<K: Ord + Clone, V: Clone> Lru<K, V> {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            clock: 0,
            entries: BTreeMap::new(),
            ages: BTreeMap::new(),
        }
    }

    /// The value of `key`, if it is held; it is then the one used last.
    pub(crate) fn get(&mut self, key: &K) -> Option<V> {
        let (age, value) = self.entries.get_mut(key)?;
        self.ages.remove(age);
        self.clock += 1;
        *age = self.clock;
        self.ages.insert(self.clock, key.clone());
        Some(value.clone())
    }

    /// Holds `value` under `key`, as the one used last, and lets go of those used longest
    /// ago past the limit.
    pub(crate) fn insert(&mut self, key: K, value: V) {
        self.clock += 1;
        if let Some((age, _)) = self.entries.insert(key.clone(), (self.clock, value)) {
            self.ages.remove(&age);
        }
        self.ages.insert(self.clock, key);
        while self.entries.len() > self.limit {
            let Some((_, oldest)) = self.ages.pop_first() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    /// How many entries are held.
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// A map of at most `limit` entries in two halves: entries go to the new half, and one
/// found in the old half moves to the new one; once the new half holds half the limit, it
/// becomes the old one, and the old one is let go of. So an entry used in the last
/// `limit / 2` insertions is held, and a lookup in the new half changes nothing: the cost
/// of one lookup, where [`Lru`] pays three.
#[derive(Debug)]
pub(crate) struct Recent<K, V> {
    half: usize,
    new: BTreeMap<K, V>,
    old: BTreeMap<K, V>,
}

impl<K: Ord, V: Clone> Recent<K, V> {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            half: limit / 2,
            new: BTreeMap::new(),
            old: BTreeMap::new(),
        }
    }

    /// The value of `key`, if it is held; it is then in the new half.
    pub(crate) fn get<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        if let Some(value) = self.new.get(key) {
            return Some(value.clone());
        }
        let (key, value) = self.old.remove_entry(key)?;
        self.insert(key, value.clone());
        Some(value)
    }

    /// Holds `value` under `key`, in the new half.
    pub(crate) fn insert(&mut self, key: K, value: V) {
        if self.half == 0 {
            return;
        }
        self.old.remove(&key);
        self.new.insert(key, value);
        if self.new.len() >= self.half {
            self.old = mem::take(&mut self.new);
        }
    }

    /// How many entries are held.
    pub(crate) fn len(&self) -> usize {
        self.new.len() + self.old.len()
    }
}

#[cfg(test)]
mod tests {
    use super::{Lru, Recent};

    #[test]
    fn what_was_used_in_the_last_half_of_the_limit_is_held() {
        let mut recent = Recent::new(4);
        recent.insert(1, 'a');
        recent.insert(2, 'b');
        // The new half is full: it is the old one.
        assert_eq!(recent.len(), 2);
        recent.insert(3, 'c');
        // Found in the old half, 1 moves to the new one, which is full again.
        assert_eq!(recent.get(&1), Some('a'));
        assert_eq!(recent.len(), 2);
        assert_eq!(recent.get(&2), None);
        assert_eq!((recent.get(&1), recent.get(&3)), (Some('a'), Some('c')));
        recent.insert(4, 'd');
        recent.insert(1, 'e');
        assert_eq!(recent.get(&1), Some('e'));
        assert!(recent.len() <= 4);
        let mut none = Recent::new(1);
        none.insert(1, 'a');
        assert_eq!((none.len(), none.get(&1)), (0, None));
    }

    #[test]
    fn the_entry_used_longest_ago_goes_first() {
        let mut lru = Lru::new(2);
        lru.insert(1, 'a');
        lru.insert(2, 'b');
        assert_eq!(lru.get(&1), Some('a'));
        lru.insert(3, 'c');
        assert_eq!(lru.get(&2), None);
        assert_eq!((lru.get(&1), lru.get(&3)), (Some('a'), Some('c')));
        // Held again, a key is used again, and nothing else goes.
        lru.insert(1, 'd');
        assert_eq!(lru.len(), 2);
        assert_eq!(lru.get(&1), Some('d'));
        let mut none = Lru::new(0);
        none.insert(1, 'a');
        assert_eq!((none.len(), none.get(&1)), (0, None));
    }
}
