//! The contract can fail: small broken stores, each a wrapper of `MemObjects` with one bug,
//! and the contract refuses each, naming the promise it breaks.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

use urd_store::contract::{self, Outcome, Promise};
use urd_store::{
    MAX_VALUE_LEN, MemObjects, ObjectBackend, Put, SetOnce, StoreError, Stored, check_object,
    check_record,
};
use urd_types::Hash;
use urd_types::object::ObjectType;

/// One bug each.
#[derive(Clone, Copy, Debug)]
enum Bug {
    /// `put` stores an object under the id it is given, without checking it.
    AcceptsWrongIds,
    /// `get` of an id it doesn't hold returns the object of another id.
    GetsANeighbour,
    /// `set_record` on a key that holds another value replaces it.
    OverwritesRecords,
    /// `has` says yes for every id.
    HasEverything,
    /// `put` says "already there", and stores nothing, when it holds the same bytes under
    /// another type.
    DedupesBytes,
    /// `set_record` reads the key, waits, then writes: of two tasks that set one key at
    /// once to different values, both win.
    BothWin,
    /// `put` and `set_record` say "stored" when the object or the value was there already.
    AlwaysStored,
    /// `set_record` on a key that holds another value is refused with a conflict that
    /// carries the value refused, not the one that stays.
    CarriesTheRefusedValue,
    /// `set_record` of a value too long is refused as if its key were invalid.
    MisnamesLongValues,
    /// `set_record` reads the key, waits, then writes, and takes a conflict met then for
    /// the same value: of two tasks that set one key at once to different values, the one
    /// that loses says "same". One call at a time, it refuses another value.
    LosersSucceed,
    /// `set_record` says "stored", and stores nothing.
    ForgetsRecords,
    /// `put` says "stored", and stores nothing.
    ForgetsObjects,
}

const BUGS: [Bug; 12] = [
    Bug::AcceptsWrongIds,
    Bug::GetsANeighbour,
    Bug::OverwritesRecords,
    Bug::HasEverything,
    Bug::DedupesBytes,
    Bug::BothWin,
    Bug::AlwaysStored,
    Bug::CarriesTheRefusedValue,
    Bug::MisnamesLongValues,
    Bug::LosersSucceed,
    Bug::ForgetsRecords,
    Bug::ForgetsObjects,
];

#[derive(Clone)]
struct Broken {
    bug: Bug,
    inner: MemObjects,
    side: Arc<Mutex<Side>>,
}

/// What a broken store keeps beside its `MemObjects`.
#[derive(Default)]
struct Side {
    /// Objects stored under a wrong id.
    objects: BTreeMap<Hash, Stored>,
    /// Records that replaced others.
    records: BTreeMap<Vec<u8>, Vec<u8>>,
    /// The ids stored, in order.
    ids: Vec<Hash>,
    /// The bytes stored, whatever their type.
    bytes: BTreeSet<Vec<u8>>,
}

impl Broken {
    fn new(bug: Bug) -> Self {
        Self {
            bug,
            inner: MemObjects::new(),
            side: Arc::default(),
        }
    }

    fn side(&self) -> MutexGuard<'_, Side> {
        self.side.lock().unwrap()
    }
}

impl ObjectBackend for Broken {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        let right = ty.hash(&bytes) == id;
        match self.bug {
            Bug::ForgetsObjects => {
                check_object(ty, id, &bytes)?;
                return Ok(Put::Stored);
            }
            Bug::AcceptsWrongIds if !right => {
                let stored = Stored { ty, bytes };
                return Ok(match self.side().objects.insert(id, stored) {
                    None => Put::Stored,
                    Some(_) => Put::AlreadyThere,
                });
            }
            Bug::DedupesBytes if right && self.side().bytes.contains(&bytes) => {
                return Ok(Put::AlreadyThere);
            }
            _ => {}
        }
        let answer = self.inner.put(ty, id, bytes.clone()).await;
        match answer {
            Ok(Put::Stored) => {
                let mut side = self.side();
                side.ids.push(id);
                side.bytes.insert(bytes);
            }
            Ok(Put::AlreadyThere) if matches!(self.bug, Bug::AlwaysStored) => {
                return Ok(Put::Stored);
            }
            _ => {}
        }
        answer
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        if let Some(stored) = self.side().objects.get(&id) {
            return Ok(Some(stored.clone()));
        }
        let found = self.inner.get(id).await?;
        if found.is_none()
            && let Bug::GetsANeighbour = self.bug
        {
            let neighbour = self.side().ids.last().copied();
            if let Some(other) = neighbour {
                return self.inner.get(other).await;
            }
        }
        Ok(found)
    }

    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        if let Bug::HasEverything = self.bug {
            return Ok(true);
        }
        if self.side().objects.contains_key(&id) {
            return Ok(true);
        }
        self.inner.has(id).await
    }

    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        if matches!(self.bug, Bug::MisnamesLongValues) && value.len() > MAX_VALUE_LEN {
            return Err(StoreError::InvalidKey { len: key.len() });
        }
        check_record(&key, &value)?;
        match self.bug {
            Bug::ForgetsRecords => return Ok(SetOnce::Stored),
            Bug::OverwritesRecords => {}
            Bug::BothWin if self.record(&key).await?.is_none() => {
                // The read and the write are two steps, with a wait between them.
                tokio::task::yield_now().await;
            }
            Bug::AlwaysStored => {
                return match self.inner.set_record(key, value).await {
                    Ok(SetOnce::Same) => Ok(SetOnce::Stored),
                    answer => answer,
                };
            }
            Bug::LosersSucceed if self.record(&key).await?.is_none() => {
                tokio::task::yield_now().await;
                return match self.inner.set_record(key, value).await {
                    Err(StoreError::RecordConflict { .. }) => Ok(SetOnce::Same),
                    answer => answer,
                };
            }
            Bug::CarriesTheRefusedValue => {
                return match self.inner.set_record(key, value.clone()).await {
                    Err(StoreError::RecordConflict { key, .. }) => {
                        Err(StoreError::RecordConflict {
                            key,
                            existing: value,
                        })
                    }
                    answer => answer,
                };
            }
            _ => return self.inner.set_record(key, value).await,
        }
        match self.inner.set_record(key.clone(), value.clone()).await {
            Err(StoreError::RecordConflict { existing, .. }) if existing != value => {
                self.side().records.insert(key, value);
                Ok(SetOnce::Stored)
            }
            answer => answer,
        }
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let replaced = self.side().records.get(key).cloned();
        let value = self.inner.record(key).await?;
        Ok(replaced.or(value))
    }
}

#[tokio::test]
async fn check_refuses_each_broken_store() {
    for bug in BUGS {
        let expected = match bug {
            Bug::AcceptsWrongIds => Promise::Checked,
            Bug::GetsANeighbour => Promise::Exact,
            Bug::OverwritesRecords
            | Bug::BothWin
            | Bug::CarriesTheRefusedValue
            | Bug::MisnamesLongValues
            | Bug::LosersSucceed
            | Bug::ForgetsRecords => Promise::SetOnce,
            Bug::HasEverything => Promise::Has,
            Bug::ForgetsObjects => Promise::Durable,
            Bug::DedupesBytes | Bug::AlwaysStored => Promise::PutOnce,
        };
        match contract::check(async || Broken::new(bug)).await {
            Ok(()) => panic!("check passed a store with the bug {bug:?}"),
            Err(violation) => {
                assert_eq!(violation.promise(), expected, "{bug:?}: {violation}");
            }
        }
    }
}

#[tokio::test]
async fn check_finds_a_wrong_conflict_at_the_first_one() {
    // What the error carries is part of the promise, so the first conflict, one call at a
    // time, must be refused already; a race shows the bug too, but later.
    let store = async || Broken::new(Bug::CarriesTheRefusedValue);
    let violation = contract::check(store).await.unwrap_err();
    assert_eq!(violation.promise(), Promise::SetOnce, "{violation}");
    let message = violation.message();
    assert!(message.contains("on a key that holds"), "{message}");
    assert!(!message.contains("race"), "{message}");
}

#[tokio::test]
async fn the_model_refuses_each_broken_store() {
    for bug in BUGS {
        let mut refused = 0;
        for seed in 0..20 {
            if let Err(violation) = contract::agrees_with_model(Broken::new(bug), seed, 300).await {
                let message = violation.message();
                assert!(message.starts_with(&format!("seed {seed}, ")), "{message}");
                refused += 1;
            }
        }
        // Every bug is common enough to show in every run of 300 steps.
        assert_eq!(refused, 20, "{bug:?}: refused by {refused} seeds of 20");
    }
}

/// Runs of one step from the seeds `0..200`, on `MemObjects` and on the store with `bug`:
/// wherever `MemObjects` says it stored something (`stored`), the broken store must be
/// refused. Returns the number of such seeds.
async fn one_step_runs(bug: Bug, stored: Outcome) -> u64 {
    let mut seeds = 0;
    for seed in 0..200 {
        let coverage = contract::agrees_with_model(MemObjects::new(), seed, 1).await;
        if coverage.unwrap().count(stored) == 0 {
            continue;
        }
        seeds += 1;
        let answer = contract::agrees_with_model(Broken::new(bug), seed, 1).await;
        assert!(
            answer.is_err(),
            "{bug:?}, seed {seed}: one step stored something, and a store that kept nothing \
             passed"
        );
    }
    seeds
}

#[tokio::test]
async fn a_run_compares_at_the_end_what_it_wrote_and_never_read() {
    // A long run reads back what it wrote sooner or later. A run of one step doesn't: only
    // the comparison at the end can see that the store kept nothing.
    for (bug, stored) in [
        (Bug::ForgetsRecords, Outcome::SetStored),
        (Bug::ForgetsObjects, Outcome::PutStored),
    ] {
        let seeds = one_step_runs(bug, stored).await;
        assert!(seeds >= 10, "{bug:?}: only {seeds} seeds stored something");
    }
}

#[tokio::test]
async fn a_broken_store_passes_the_calls_its_bug_does_not_touch() {
    // Each broken store answers like `MemObjects` until its bug shows: a put, a get and a
    // record on a new key are all fine, except that a store that forgets finds nothing.
    for bug in BUGS {
        let store = Broken::new(bug);
        let id = ObjectType::Content.hash(b"fine");
        let answer = store.put(ObjectType::Content, id, b"fine".to_vec()).await;
        assert_eq!(answer.unwrap(), Put::Stored, "{bug:?}");
        let found = store.get(id).await.unwrap().map(|stored| stored.bytes);
        let kept = !matches!(bug, Bug::ForgetsObjects);
        assert_eq!(found, kept.then(|| b"fine".to_vec()), "{bug:?}");
        let answer = store.set_record(b"k".to_vec(), b"v".to_vec()).await;
        assert_eq!(answer.unwrap(), SetOnce::Stored, "{bug:?}");
        let kept = !matches!(bug, Bug::ForgetsRecords);
        let value = store.record(b"k").await.unwrap();
        assert_eq!(value, kept.then(|| b"v".to_vec()), "{bug:?}");
    }
}
