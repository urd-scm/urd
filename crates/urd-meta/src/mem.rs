//! The store in memory: the reference model.

use std::collections::BTreeMap;
use std::future::{self, Future};
use std::ops::Bound;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::MetaBackend;
use crate::error::MetaError;
use crate::machine::{self, Table, View};
use crate::read::{Entry, KeyRange, Read};
use crate::txn::{Key, Limits, Outcome, Txn};

/// The store in memory, over a `BTreeMap`: nothing is durable.
///
/// It is the reference model of the rules, and the store other crates use in their tests.
/// Clones share one state. Every call does its work at once, when it is made, and the future
/// it returns only carries the answer.
#[derive(Clone, Debug, Default)]
pub struct MemMeta {
    state: Arc<Mutex<State>>,
    limits: Limits,
}

#[derive(Debug, Default)]
struct State {
    revision: u64,
    entries: BTreeMap<Key, Entry>,
}

impl View for State {
    fn revision(&self) -> Result<u64, MetaError> {
        Ok(self.revision)
    }

    fn version(&self, key: &[u8]) -> Result<Option<u64>, MetaError> {
        Ok(self.entries.get(key).map(|entry| entry.version))
    }
}

impl Table for State {
    fn put(&mut self, key: &[u8], value: &[u8], version: u64) -> Result<(), MetaError> {
        let entry = Entry {
            value: value.to_vec(),
            version,
        };
        self.entries.insert(key.to_vec(), entry);
        Ok(())
    }

    fn delete(&mut self, key: &[u8]) -> Result<(), MetaError> {
        self.entries.remove(key);
        Ok(())
    }

    fn set_revision(&mut self, revision: u64) -> Result<(), MetaError> {
        self.revision = revision;
        Ok(())
    }
}

impl MemMeta {
    /// An empty store at revision 0, with the default [`Limits`].
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty store at revision 0, with these limits.
    pub fn with_limits(limits: Limits) -> Self {
        Self {
            state: Arc::default(),
            limits,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // The state changes only through the rules, which never panic half way.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn apply(&self, txn: &Txn) -> Result<Outcome, MetaError> {
        txn.validate(&self.limits)?;
        machine::apply(&mut *self.lock(), txn)
    }

    fn read_entry(&self, key: &[u8]) -> Read<Option<Entry>> {
        let state = self.lock();
        Read {
            revision: state.revision,
            value: state.entries.get(key).cloned(),
        }
    }

    fn read_entries(&self, keys: &[Key]) -> Read<Vec<Option<Entry>>> {
        let state = self.lock();
        Read {
            revision: state.revision,
            value: keys
                .iter()
                .map(|key| state.entries.get(key).cloned())
                .collect(),
        }
    }

    fn read_range(&self, range: &KeyRange, limit: usize) -> Read<Vec<(Key, Entry)>> {
        let state = self.lock();
        let value = if range.is_empty() {
            Vec::new()
        } else {
            let bounds = (as_slice(&range.start), as_slice(&range.end));
            state
                .entries
                .range::<[u8], _>(bounds)
                .take(limit)
                .map(|(key, entry)| (key.clone(), entry.clone()))
                .collect()
        };
        Read {
            revision: state.revision,
            value,
        }
    }
}

fn as_slice(bound: &Bound<Key>) -> Bound<&[u8]> {
    bound.as_ref().map(Vec::as_slice)
}

impl MetaBackend for MemMeta {
    /// Applies `txn` at once, when called; the future only carries the outcome.
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        future::ready(self.apply(&txn))
    }

    /// Reads at once, when called.
    fn get(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Read<Option<Entry>>, MetaError>> + Send {
        future::ready(Ok(self.read_entry(key)))
    }

    /// Reads every key at once, when called, under one lock.
    fn get_many(
        &self,
        keys: Vec<Key>,
    ) -> impl Future<Output = Result<Read<Vec<Option<Entry>>>, MetaError>> + Send {
        future::ready(Ok(self.read_entries(&keys)))
    }

    /// Reads at once, when called.
    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, Entry)>>, MetaError>> + Send {
        future::ready(Ok(self.read_range(&range, limit)))
    }
}
