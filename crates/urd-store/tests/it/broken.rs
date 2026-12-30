//! The contract can fail: small broken stores, each a wrapper of `MemObjects` with one bug,
//! in the public namespace or in those of regions, and the contract refuses each, naming
//! the promise it breaks.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

use urd_store::contract::{self, Outcome, Promise};
use urd_store::{
    MAX_VALUE_LEN, MemObjects, Namespace, ObjectBackend, Put, RegionId, SetOnce, StoreError,
    Stored, check_object, check_record,
};
use urd_types::Hash;
use urd_types::frame::{self, Codec, Frame};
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
    /// `has_many_in` asks `has` of the first id alone, and says yes for the others.
    HasManyAfterTheFirst,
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

    async fn has_many_in(&self, ns: &Namespace, ids: &[Hash]) -> Result<Vec<bool>, StoreError> {
        let mut held = Vec::with_capacity(ids.len());
        for (at, id) in ids.iter().enumerate() {
            let skipped = at > 0 && matches!(self.bug, Bug::HasManyAfterTheFirst);
            held.push(skipped || self.has_in(ns, *id).await?);
        }
        Ok(held)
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
            Bug::HasManyAfterTheFirst => unreachable!("not among the bugs of every call"),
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
async fn check_refuses_a_store_that_answers_many_ids_right_for_the_first_alone() {
    // Each id alone is answered right, and many at once right for the first: only an id
    // never put, given among the others, shows the bug. (The model asks of one id at a
    // time: this bug is not among those it must refuse.)
    let store = async || Broken::new(Bug::HasManyAfterTheFirst);
    let violation = contract::check(store).await.unwrap_err();
    assert_eq!(violation.promise(), Promise::Has, "{violation}");
    assert!(violation.message().contains("at once"), "{violation}");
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

/// One bug each, in the namespaces of regions.
#[derive(Clone, Copy, Debug)]
enum RegionBug {
    /// `regions_held` names none, as a store that keeps no regions.
    HoldsNone,
    /// `drop_region` drops nothing, as a store that keeps no regions.
    DropsNothing,
    /// `get_in` of an object a region lacks finds it in the public namespace.
    GetsFromPublic,
    /// `frame_in` of an object a region lacks finds its frame in the public namespace.
    FramesFromPublic,
    /// `frame_in` in a region gives a frame whose last byte of payload is another.
    FramesOtherBytes,
    /// `frame_in` in a region gives a frame tagged with the other type of files.
    FramesOtherType,
    /// `put_frame_in` in a region stores in the public namespace.
    PutsFramesInPublic,
    /// `put_in` in a region stores in the public namespace an object of a type that lives
    /// only there, and says so.
    TakesAnyType,
    /// `put_in` in a region says "stored" for bytes that don't hash to their id, and stores
    /// nothing.
    AcceptsWrongIdsInRegions,
}

const REGION_BUGS: [RegionBug; 9] = [
    RegionBug::HoldsNone,
    RegionBug::DropsNothing,
    RegionBug::GetsFromPublic,
    RegionBug::FramesFromPublic,
    RegionBug::FramesOtherBytes,
    RegionBug::FramesOtherType,
    RegionBug::PutsFramesInPublic,
    RegionBug::TakesAnyType,
    RegionBug::AcceptsWrongIdsInRegions,
];

#[derive(Clone)]
struct BrokenRegions {
    bug: RegionBug,
    inner: MemObjects,
}

/// The frame `bytes`, whole and of a region's object, made again with `change` applied.
fn reframed(bytes: &[u8], change: impl FnOnce(&mut Frame<'_>, &mut Vec<u8>)) -> Vec<u8> {
    let (mut frame, _) = frame::decode(bytes).unwrap();
    let mut payload = frame.payload.to_vec();
    assert_eq!(frame.codec, Codec::None);
    change(&mut frame, &mut payload);
    frame.payload = &payload;
    let mut out = Vec::new();
    frame::encode(&frame, &mut out).unwrap();
    out
}

impl ObjectBackend for BrokenRegions {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        self.inner.put(ty, id, bytes).await
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        self.inner.get(id).await
    }

    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        self.inner.has(id).await
    }

    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        self.inner.set_record(key, value).await
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.record(key).await
    }

    async fn put_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> Result<Put, StoreError> {
        if !ns.is_public() {
            match self.bug {
                RegionBug::TakesAnyType if !ns.admits(ty) => {
                    return self.inner.put(ty, id, bytes).await;
                }
                RegionBug::AcceptsWrongIdsInRegions if ty.hash(&bytes) != id => {
                    return Ok(Put::Stored);
                }
                _ => {}
            }
        }
        self.inner.put_in(ns, ty, id, bytes).await
    }

    async fn put_frame_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Vec<u8>,
    ) -> Result<Put, StoreError> {
        if !ns.is_public() && matches!(self.bug, RegionBug::PutsFramesInPublic) {
            return self.inner.put_frame(ty, id, bytes, frame).await;
        }
        self.inner.put_frame_in(ns, ty, id, bytes, frame).await
    }

    async fn get_in(&self, ns: &Namespace, id: Hash) -> Result<Option<Stored>, StoreError> {
        let found = self.inner.get_in(ns, id).await?;
        if found.is_none() && !ns.is_public() && matches!(self.bug, RegionBug::GetsFromPublic) {
            return self.inner.get(id).await;
        }
        Ok(found)
    }

    async fn frame_in(&self, ns: &Namespace, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let found = self.inner.frame_in(ns, id).await?;
        if ns.is_public() {
            return Ok(found);
        }
        Ok(match (self.bug, found) {
            (RegionBug::FramesFromPublic, None) => self.inner.frame(id).await?,
            (RegionBug::FramesOtherBytes, Some(bytes)) => Some(reframed(&bytes, |_, payload| {
                if let Some(last) = payload.last_mut() {
                    *last ^= 1;
                }
            })),
            (RegionBug::FramesOtherType, Some(bytes)) => Some(reframed(&bytes, |frame, _| {
                frame.tag = if frame.tag == ObjectType::Content.tag() {
                    ObjectType::Chunk.tag()
                } else {
                    ObjectType::Content.tag()
                };
            })),
            (_, found) => found,
        })
    }

    async fn has_in(&self, ns: &Namespace, id: Hash) -> Result<bool, StoreError> {
        self.inner.has_in(ns, id).await
    }

    async fn regions_held(&self) -> Result<Vec<RegionId>, StoreError> {
        match self.bug {
            RegionBug::HoldsNone => Ok(Vec::new()),
            _ => self.inner.regions_held().await,
        }
    }

    async fn drop_region(&self, region: &RegionId) -> Result<(), StoreError> {
        match self.bug {
            RegionBug::DropsNothing => Ok(()),
            _ => self.inner.drop_region(region).await,
        }
    }
}

#[tokio::test]
async fn check_regions_refuses_each_store_broken_in_a_region() {
    // Each bug where the contract meets it first: the promise, and when and what it saw.
    for bug in REGION_BUGS {
        let (promise, seen) = match bug {
            RegionBug::HoldsNone => (
                Promise::Dropped,
                "after a record in each of two regions: the regions held are []",
            ),
            RegionBug::DropsNothing => (Promise::Dropped, "after a drop: the regions held are"),
            RegionBug::GetsFromPublic => (Promise::Namespaces, "after a public put: get of"),
            RegionBug::FramesFromPublic => (Promise::Namespaces, "after a public put: frame of"),
            RegionBug::FramesOtherBytes | RegionBug::FramesOtherType => {
                (Promise::Namespaces, "after a first put: frame of")
            }
            RegionBug::PutsFramesInPublic => {
                (Promise::Namespaces, "after a put with its frame: get of")
            }
            RegionBug::TakesAnyType => (Promise::Namespaces, "answered Stored, not a refusal"),
            RegionBug::AcceptsWrongIdsInRegions => (
                Promise::Checked,
                "of bytes that don't hash to their id answered Stored",
            ),
        };
        let store = async || BrokenRegions {
            bug,
            inner: MemObjects::new(),
        };
        match contract::check_regions(store).await {
            Ok(()) => panic!("check_regions passed a store with the bug {bug:?}"),
            Err(violation) => {
                assert_eq!(violation.promise(), promise, "{bug:?}: {violation}");
                assert!(violation.message().contains(seen), "{bug:?}: {violation}");
            }
        }
    }
}

/// A store in memory that refuses a frame given with an object unless it is the object's.
#[derive(Clone, Default)]
struct ChecksFrames(MemObjects);

impl ObjectBackend for ChecksFrames {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        self.0.put(ty, id, bytes).await
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        self.0.get(id).await
    }

    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        self.0.has(id).await
    }

    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        self.0.set_record(key, value).await
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.0.record(key).await
    }

    async fn put_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> Result<Put, StoreError> {
        self.0.put_in(ns, ty, id, bytes).await
    }

    async fn put_frame_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Vec<u8>,
    ) -> Result<Put, StoreError> {
        let theirs = frame::decode(&frame).is_ok_and(|(decoded, used)| {
            used == frame.len()
                && decoded.id == id
                && decoded.tag == ty.tag()
                && decoded.codec == Codec::None
                && decoded.payload == bytes.as_slice()
        });
        if !theirs {
            return Err(StoreError::failed("a frame that is not the object's"));
        }
        self.0.put_frame_in(ns, ty, id, bytes, frame).await
    }

    async fn get_in(&self, ns: &Namespace, id: Hash) -> Result<Option<Stored>, StoreError> {
        self.0.get_in(ns, id).await
    }

    async fn has_in(&self, ns: &Namespace, id: Hash) -> Result<bool, StoreError> {
        self.0.has_in(ns, id).await
    }

    async fn regions_held(&self) -> Result<Vec<RegionId>, StoreError> {
        self.0.regions_held().await
    }

    async fn drop_region(&self, region: &RegionId) -> Result<(), StoreError> {
        self.0.drop_region(region).await
    }
}

#[tokio::test]
async fn check_regions_gives_the_frame_of_the_object_it_puts_with_one() {
    contract::check_regions(async || ChecksFrames::default())
        .await
        .unwrap();
}
