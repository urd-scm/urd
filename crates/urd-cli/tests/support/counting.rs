//! A store of objects that counts the calls made of it, by kind and by the type of the
//! objects it gives: what a command costs, below the engine.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use urd_store::{ObjectBackend, Put, SetOnce, StoreError, Stored};
use urd_types::Hash;
use urd_types::object::ObjectType;

/// The calls made of a [`Counting`] store.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoreCalls {
    /// The objects got, by their type.
    pub got: BTreeMap<String, u64>,
    /// The gets of objects the store lacked.
    pub missed: u64,
    pub has: u64,
    pub puts: u64,
    pub records: u64,
    pub set_records: u64,
}

impl StoreCalls {
    /// The objects of type `ty` got.
    pub fn got(&self, ty: ObjectType) -> u64 {
        self.got.get(&format!("{ty:?}")).copied().unwrap_or(0)
    }

    /// The nodes of trees got: roots of directories and their shards.
    pub fn tree_nodes(&self) -> u64 {
        self.got(ObjectType::Tree) + self.got(ObjectType::TreeShard)
    }

    /// Every call, whatever its kind.
    pub fn all(&self) -> u64 {
        self.got.values().sum::<u64>()
            + self.missed
            + self.has
            + self.puts
            + self.records
            + self.set_records
    }
}

/// A store `B` whose calls are counted. Clones share the counts.
#[derive(Clone, Debug)]
pub struct Counting<B> {
    pub inner: B,
    calls: Arc<Mutex<StoreCalls>>,
}

impl<B> Counting<B> {
    pub fn new(inner: B) -> Self {
        Self {
            inner,
            calls: Arc::default(),
        }
    }

    /// The calls so far.
    pub fn calls(&self) -> StoreCalls {
        self.calls.lock().unwrap().clone()
    }

    /// Forgets the calls so far.
    pub fn reset(&self) {
        *self.calls.lock().unwrap() = StoreCalls::default();
    }

    fn count(&self, what: impl FnOnce(&mut StoreCalls)) {
        what(&mut self.calls.lock().unwrap());
    }
}

impl<B: ObjectBackend> ObjectBackend for Counting<B> {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        self.count(|calls| calls.puts += 1);
        self.inner.put(ty, id, bytes).await
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        let got = self.inner.get(id).await?;
        self.count(|calls| match &got {
            Some(stored) => *calls.got.entry(format!("{:?}", stored.ty)).or_default() += 1,
            None => calls.missed += 1,
        });
        Ok(got)
    }

    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        self.count(|calls| calls.has += 1);
        self.inner.has(id).await
    }

    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        self.count(|calls| calls.set_records += 1);
        self.inner.set_record(key, value).await
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.count(|calls| calls.records += 1);
        self.inner.record(key).await
    }
}
