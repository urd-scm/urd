//! What reads return, and the ranges that scans cover.

use std::ops::Bound;

use crate::txn::{Key, Value};

/// A key's value, and its version: the revision of the transaction that last wrote it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Entry {
    /// The value.
    pub value: Value,
    /// The version.
    pub version: u64,
}

/// What a read found, and the revision of the store it was read at.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Read<T> {
    /// The revision of the store that the read saw: it saw every transaction up to this one,
    /// and none after.
    pub revision: u64,
    /// What it found.
    pub value: T,
}

/// A range of keys, for a scan.
///
/// Keys compare bytewise. A range whose start comes after its end is empty, and a scan of it
/// finds nothing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct KeyRange {
    /// Where the range starts.
    pub start: Bound<Key>,
    /// Where it ends.
    pub end: Bound<Key>,
}

impl KeyRange {
    /// The range between these bounds.
    pub fn new(start: Bound<Key>, end: Bound<Key>) -> Self {
        Self { start, end }
    }

    /// Every key.
    pub fn all() -> Self {
        Self::new(Bound::Unbounded, Bound::Unbounded)
    }

    /// The keys that start with `prefix`: a table, or a log written with
    /// [`Write::Append`](crate::Write::Append).
    pub fn prefix(prefix: &[u8]) -> Self {
        Self::new(Bound::Included(prefix.to_vec()), successor(prefix))
    }

    /// The keys of this range that come after `key`: where to go on after a scan that ended
    /// at `key`.
    #[must_use]
    pub fn after(&self, key: &[u8]) -> Self {
        let start = if self.starts_by(key) {
            Bound::Excluded(key.to_vec())
        } else {
            self.start.clone()
        };
        Self::new(start, self.end.clone())
    }

    /// Whether `key` is in the range.
    pub fn contains(&self, key: &[u8]) -> bool {
        let before_end = match &self.end {
            Bound::Included(end) => key <= end.as_slice(),
            Bound::Excluded(end) => key < end.as_slice(),
            Bound::Unbounded => true,
        };
        self.starts_by(key) && before_end
    }

    /// Whether the range starts at or before `key`.
    fn starts_by(&self, key: &[u8]) -> bool {
        match &self.start {
            Bound::Included(start) => key >= start.as_slice(),
            Bound::Excluded(start) => key > start.as_slice(),
            Bound::Unbounded => true,
        }
    }

    /// Whether no key can be in the range. Ordered maps refuse to iterate such a range, so
    /// scans check this first.
    pub(crate) fn is_empty(&self) -> bool {
        match (&self.start, &self.end) {
            (Bound::Included(start), Bound::Included(end)) => start > end,
            (Bound::Included(start), Bound::Excluded(end))
            | (Bound::Excluded(start), Bound::Included(end)) => start >= end,
            (Bound::Excluded(start), Bound::Excluded(end)) => {
                // Nothing lies between a key and the same key followed by a zero byte.
                start >= end || end.split_last() == Some((&0, start.as_slice()))
            }
            (Bound::Unbounded, _) | (_, Bound::Unbounded) => false,
        }
    }
}

/// The bound just past every key that starts with `prefix`.
fn successor(prefix: &[u8]) -> Bound<Key> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if last < u8::MAX {
            end.push(last + 1);
            return Bound::Excluded(end);
        }
    }
    Bound::Unbounded
}
