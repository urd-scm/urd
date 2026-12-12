//! A map that holds at most a number of entries, letting go of those used longest ago.

use std::collections::BTreeMap;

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

#[cfg(test)]
mod tests {
    use super::Lru;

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
