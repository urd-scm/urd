//! The store in memory: ordered maps behind a lock.
//!
//! It is the **reference model** of [`ObjectBackend`]: when the promises and `MemObjects`
//! disagree, one of them has a bug. So it is as plain as it can be. Every call takes the
//! lock once, does its work on the maps, and lets go, all when the call is made: the
//! future it returns is ready at once. The lock is never held across an `.await` (there is
//! none), so a plain [`std::sync::Mutex`] does, and every call is atomic. Calls made at
//! once get the answers they would get one at a time, in the order they took the lock.
//! Objects are hashed before the lock is taken.
//!
//! The objects of the public namespace are in one map, those of each region in a map of its
//! own: so the public namespace costs what it cost before regions, and a region's objects
//! are keyed by `(namespace, id)`.
//!
//! The maps are ordered, so nothing here depends on a hasher seeded at random.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use urd_types::Hash;
use urd_types::object::ObjectType;

use crate::{
    Namespace, ObjectBackend, Put, REGION_RECORDS_PREFIX, RegionId, SetOnce, StoreError, Stored,
    check_key, check_keys, check_namespace, check_object, check_record, check_records,
    region_records_prefix,
};

/// A store in memory, and the reference model of [`ObjectBackend`]. It keeps regions: each
/// namespace apart.
///
/// Clones share one store. Nothing is ever freed: it is meant for tests, and for as long
/// as a test needs it.
///
/// ```
/// use urd_store::{MemObjects, ObjectBackend, Put};
/// use urd_types::object::ObjectType;
///
/// # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
/// let store = MemObjects::new();
/// let id = ObjectType::Content.hash(b"hello");
/// assert_eq!(store.put(ObjectType::Content, id, b"hello".to_vec()).await?, Put::Stored);
/// assert_eq!(store.counts().objects, 1);
/// # Ok::<(), urd_store::StoreError>(())
/// # }).unwrap();
/// ```
#[derive(Clone, Default)]
pub struct MemObjects {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Default)]
struct Inner {
    /// The objects of the public namespace.
    objects: BTreeMap<Hash, Stored>,
    /// The objects of each region.
    regions: BTreeMap<RegionId, BTreeMap<Hash, Stored>>,
    records: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl Inner {
    /// The objects of `ns`, if any were ever put there.
    fn objects(&self, ns: &Namespace) -> Option<&BTreeMap<Hash, Stored>> {
        match ns {
            Namespace::Public => Some(&self.objects),
            Namespace::Region(region) => self.regions.get(region),
        }
    }
}

/// What a [`MemObjects`] holds, as [`MemObjects::counts`] gives it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// The number of objects, in every namespace: an object in two namespaces counts twice.
    pub objects: usize,
    /// Their total length, in bytes.
    pub object_bytes: u64,
    /// The number of records.
    pub records: usize,
    /// The total length of their keys and values, in bytes.
    pub record_bytes: u64,
}

impl MemObjects {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// What the store holds: the number of objects and records, and their bytes.
    ///
    /// It counts everything each time, so it costs as much as the store is large.
    pub fn counts(&self) -> Counts {
        let inner = self.lock();
        let all = || std::iter::once(&inner.objects).chain(inner.regions.values());
        Counts {
            objects: all().map(BTreeMap::len).sum(),
            object_bytes: all()
                .flat_map(BTreeMap::values)
                .map(|o| len(&o.bytes))
                .sum(),
            records: inner.records.len(),
            record_bytes: inner.records.iter().map(|(k, v)| len(k) + len(v)).sum(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // Every call changes the maps with one insertion, which can't be seen half done:
        // a panic elsewhere while the lock was held leaves them whole.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn len(bytes: &[u8]) -> u64 {
    u64::try_from(bytes.len()).unwrap_or(u64::MAX)
}

/// Shows what the store holds, not its bytes.
impl fmt::Debug for MemObjects {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("MemObjects").field(&self.counts()).finish()
    }
}

// Each call does its work when it is made, and returns a future that is ready at once:
// there is nothing to wait for in memory.
impl ObjectBackend for MemObjects {
    fn put(
        &self,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        ready(self.put_now(ty, id, bytes))
    }

    fn get(&self, id: Hash) -> impl Future<Output = Result<Option<Stored>, StoreError>> + Send {
        ready(Ok(self.lock().objects.get(&id).cloned()))
    }

    fn has(&self, id: Hash) -> impl Future<Output = Result<bool, StoreError>> + Send {
        ready(Ok(self.lock().objects.contains_key(&id)))
    }

    fn set_record(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> impl Future<Output = Result<SetOnce, StoreError>> + Send {
        ready(self.set_record_now(key, value))
    }

    fn record(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
        ready(check_key(key).map(|()| self.lock().records.get(key).cloned()))
    }

    /// Under one lock: each in turn, as `set_record` would, until a conflict.
    fn set_records(
        &self,
        records: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> impl Future<Output = Result<Vec<SetOnce>, StoreError>> + Send {
        ready(self.set_records_now(records))
    }

    fn put_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        ready(self.put_now_in(ns, ty, id, bytes))
    }

    fn get_in(
        &self,
        ns: &Namespace,
        id: Hash,
    ) -> impl Future<Output = Result<Option<Stored>, StoreError>> + Send {
        let inner = self.lock();
        ready(Ok(inner
            .objects(ns)
            .and_then(|objects| objects.get(&id))
            .cloned()))
    }

    fn has_in(
        &self,
        ns: &Namespace,
        id: Hash,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send {
        let inner = self.lock();
        ready(Ok(inner
            .objects(ns)
            .is_some_and(|objects| objects.contains_key(&id))))
    }

    fn regions_held(&self) -> impl Future<Output = Result<Vec<RegionId>, StoreError>> + Send {
        let inner = self.lock();
        let mut held: BTreeSet<RegionId> = inner.regions.keys().cloned().collect();
        let records = inner
            .records
            .range(REGION_RECORDS_PREFIX.to_vec()..)
            .map(|(key, _)| key)
            .take_while(|key| key.starts_with(REGION_RECORDS_PREFIX));
        for key in records {
            let rest = &key[REGION_RECORDS_PREFIX.len()..];
            let id = rest.split(|&byte| byte == b'/').next().unwrap_or_default();
            if let Some(region) = std::str::from_utf8(id)
                .ok()
                .and_then(|id| RegionId::new(id).ok())
            {
                held.insert(region);
            }
        }
        ready(Ok(held.into_iter().collect()))
    }

    fn drop_region(
        &self,
        region: &RegionId,
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        let mut inner = self.lock();
        inner.regions.remove(region);
        let prefix = region_records_prefix(region);
        inner.records.retain(|key, _| !key.starts_with(&prefix));
        ready(Ok(()))
    }

    /// Every key under one lock.
    fn records(
        &self,
        keys: &[Vec<u8>],
    ) -> impl Future<Output = Result<Vec<Option<Vec<u8>>>, StoreError>> + Send {
        ready(check_keys(keys).map(|()| {
            let inner = self.lock();
            keys.iter()
                .map(|key| inner.records.get(key).cloned())
                .collect()
        }))
    }
}

impl MemObjects {
    fn put_now(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        check_object(ty, id, &bytes)?;
        Ok(Self::insert(&mut self.lock().objects, ty, id, bytes))
    }

    fn put_now_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> Result<Put, StoreError> {
        let Namespace::Region(region) = ns else {
            return self.put_now(ty, id, bytes);
        };
        check_object(ty, id, &bytes)?;
        check_namespace(ns, ty, id)?;
        let mut inner = self.lock();
        let objects = inner.regions.entry(region.clone()).or_default();
        Ok(Self::insert(objects, ty, id, bytes))
    }

    /// Puts the object in `objects`, unless it is there.
    fn insert(
        objects: &mut BTreeMap<Hash, Stored>,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> Put {
        match objects.entry(id) {
            Entry::Occupied(_) => Put::AlreadyThere,
            Entry::Vacant(entry) => {
                entry.insert(Stored { ty, bytes });
                Put::Stored
            }
        }
    }

    fn set_record_now(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        check_record(&key, &value)?;
        Self::set_in(&mut self.lock().records, key, value)
    }

    fn set_records_now(
        &self,
        records: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<SetOnce>, StoreError> {
        check_records(&records)?;
        let mut inner = self.lock();
        records
            .into_iter()
            .map(|(key, value)| Self::set_in(&mut inner.records, key, value))
            .collect()
    }

    /// Sets the record `key` to `value` in `records`, once.
    fn set_in(
        records: &mut BTreeMap<Vec<u8>, Vec<u8>>,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> Result<SetOnce, StoreError> {
        match records.entry(key) {
            Entry::Occupied(entry) if *entry.get() == value => Ok(SetOnce::Same),
            Entry::Occupied(entry) => Err(StoreError::RecordConflict {
                existing: entry.get().clone(),
                key: entry.key().clone(),
            }),
            Entry::Vacant(entry) => {
                entry.insert(value);
                Ok(SetOnce::Stored)
            }
        }
    }
}
