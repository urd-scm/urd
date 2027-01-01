//! The store of objects of a round of lands, as its members see it: what they write waits
//! in memory, and the round writes it all together before its transaction; what they read
//! is kept for the round, so that what one member read, the next reads from memory.
//!
//! The members of a round land one after the other, each on the tip the one before it
//! made, so each reads what the one before wrote: the objects of its tree, its derived
//! values. Held here, those reads cost nothing, and the writes of the whole round go to the
//! store together, where each member's would wait for the one before: the objects all at
//! once, then the records in one [`set_records`](ObjectBackend::set_records), in the order
//! they were set. The same keys and values reach the store, in the same order of
//! durability: every object before any record, the records in their order (a changeset's
//! derived values after its parent's), all before the transaction that makes the
//! changesets known.
//!
//! What it keeps of what it reads: the records found, which are set once and never change
//! (but those of a region, which a drop removes), and the objects, within a bound. A record
//! not found is not kept: another writer may set it. A region's namespace is the store's,
//! untouched. A record found in a bubble, under its prefix, is kept apart, for the round
//! alone: it says nothing of what the permanent store holds, so a record set under its key
//! is written. A read of what a member lands looks, past the permanent store, in its
//! workspace's bubble alone ([`Overlay::expecting`]).
//!
//! What waits is bounded too: past [`HELD_BYTES`] of objects, a put writes everything
//! waiting first, as a round would before its transaction.
//!
//! Across rounds, a lander keeps the graph records it read or wrote ([`Kept`]): the walk
//! from the head that answers a question of ancestry reads the records the rounds before
//! it read or made, so a round pays only for those of the history it never saw.

use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use urd_derive::{GraphRecord, RootTree, mapping_key};
use urd_store::{
    BubbleId, Namespace, ObjectBackend, Put, REGION_RECORDS_PREFIX, RegionId, SetOnce, StoreError,
    Stored, check_key, check_keys, check_object, check_record, check_records,
};
use urd_types::Hash;
use urd_types::id::ChangesetId;
use urd_types::object::ObjectType;

use crate::join::join_all;
use crate::scope::{FindsRecords, FoundRecord};

/// The most bytes of objects that wait before a put writes them all.
const HELD_BYTES: usize = 64 << 20;

/// The most bytes of objects read that it keeps; past it, it forgets them all.
const READ_BYTES: usize = 64 << 20;

/// The largest object read that it keeps.
const READ_LARGEST: usize = 1 << 20;

/// The most objects written at the same time.
const PUTS_AT_ONCE: usize = 1024;

/// The most bytes of graph records a lander keeps in each of its two generations.
const KEPT_BYTES: usize = 8 << 20;

/// What a record kept costs beside its key and value: its place in a map.
const KEPT_OVERHEAD: usize = 64;

/// The graph records a lander read or wrote, kept across its rounds: those of the
/// changesets near the head, which the walk of each question of ancestry starts from, and
/// those its climbs land on. A record never changes once set, and only those of a region
/// go away, which graph records are not; so a record kept stays true. Clones share one.
///
/// Bounded: at most [`KEPT_BYTES`] in each of two generations; when the newer is full, the
/// older is forgotten and the newer takes its place. A record found in the older moves to
/// the newer.
#[derive(Clone)]
pub(crate) struct Kept {
    state: Arc<Mutex<KeptState>>,
    /// The start of the key of every graph record.
    prefix: Arc<[u8]>,
}

/// The two generations of [`Kept`].
#[derive(Default)]
struct KeptState {
    newer: BTreeMap<Vec<u8>, Vec<u8>>,
    newer_bytes: usize,
    older: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl Default for Kept {
    fn default() -> Self {
        let zero = Hash::from_bytes([0; Hash::LEN]);
        let mut prefix = mapping_key::<GraphRecord>(ChangesetId::from_hash(zero));
        prefix.truncate(prefix.len().saturating_sub(Hash::LEN));
        Self {
            state: Arc::default(),
            prefix: prefix.into(),
        }
    }
}

impl Kept {
    fn lock(&self) -> MutexGuard<'_, KeptState> {
        // Every change under the lock is one step: a task that panicked left it whole.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a record under `key` is one this keeps.
    fn keeps(&self, key: &[u8]) -> bool {
        key.starts_with(&self.prefix)
    }

    /// The value kept under `key`, if any.
    fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        if !self.keeps(key) {
            return None;
        }
        let mut state = self.lock();
        if let Some(value) = state.newer.get(key) {
            return Some(value.clone());
        }
        let (key, value) = state.older.remove_entry(key)?;
        state.insert(key, value.clone());
        Some(value)
    }

    /// Keeps `value`, set or found under `key`, if it is a graph record.
    fn keep(&self, key: &[u8], value: &[u8]) {
        if self.keeps(key) {
            self.lock().insert(key.to_vec(), value.to_vec());
        }
    }

    /// The bytes kept in the newer generation, for tests.
    #[cfg(test)]
    fn bytes(&self) -> usize {
        self.lock().newer_bytes
    }
}

impl KeptState {
    fn insert(&mut self, key: Vec<u8>, value: Vec<u8>) {
        let cost = key.len() + value.len() + KEPT_OVERHEAD;
        if self.newer.contains_key(&key) {
            return;
        }
        if self.newer_bytes.saturating_add(cost) > KEPT_BYTES {
            self.older = std::mem::take(&mut self.newer);
            self.newer_bytes = 0;
        }
        self.newer.insert(key, value);
        self.newer_bytes = self.newer_bytes.saturating_add(cost);
    }
}

/// The store of objects `O` as the members of one round see it: see the [module
/// documentation](self). Clones share what it holds.
pub(crate) struct Overlay<O> {
    inner: O,
    state: Arc<Mutex<State>>,
    kept: Kept,
    /// The bubble its reads look in first, if any ([`Overlay::expecting`]).
    expected: Option<BubbleId>,
}

impl<O: Clone> Clone for Overlay<O> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            state: Arc::clone(&self.state),
            kept: self.kept.clone(),
            expected: self.expected,
        }
    }
}

/// What an overlay knows of a record.
enum Held {
    /// Its value, or that it is taken as absent.
    Known(Option<Vec<u8>>),
    /// Nothing: the store below has to say.
    Below,
}

/// What an overlay holds.
#[derive(Default)]
struct State {
    /// The objects put and not written yet.
    waiting: BTreeMap<Hash, (ObjectType, Vec<u8>)>,
    /// Their bytes, together.
    waiting_bytes: usize,
    /// The records set and not written yet, in the order they were set.
    unwritten: Vec<(Vec<u8>, Vec<u8>)>,
    /// The value of each record set, written or not, and of each found in the store below,
    /// in its permanent namespace: a record set again is the same or a conflict.
    values: BTreeMap<Vec<u8>, Vec<u8>>,
    /// The value of each record found in a bubble, under its prefix: read again from here,
    /// never taken as one the permanent namespace holds, so a record set under its key is
    /// written.
    in_bubbles: BTreeMap<Vec<u8>, Vec<u8>>,
    /// The keys of records taken as absent from the store below, unread: those of the
    /// derived values of changesets the round makes.
    absent: BTreeSet<Vec<u8>>,
    /// Objects read from the store below.
    read: BTreeMap<Hash, Stored>,
    /// Their bytes, together.
    read_bytes: usize,
    /// The objects it wrote to the store below, of those that waited: the store holds them
    /// in its public namespace.
    written: BTreeSet<Hash>,
}

impl State {
    /// The object `id`, waiting or read.
    fn object(&self, id: Hash) -> Option<Stored> {
        match self.waiting.get(&id) {
            Some((ty, bytes)) => Some(Stored {
                ty: *ty,
                bytes: bytes.clone(),
            }),
            None => self.read.get(&id).cloned(),
        }
    }

    /// Keeps `stored`, the object `id` read from the store below, within the bounds.
    fn keep_read(&mut self, id: Hash, stored: &Stored) {
        let len = stored.bytes.len();
        if len > READ_LARGEST {
            return;
        }
        if self.read_bytes.saturating_add(len) > READ_BYTES {
            self.read.clear();
            self.read_bytes = 0;
        }
        if self.read.insert(id, stored.clone()).is_none() {
            self.read_bytes = self.read_bytes.saturating_add(len);
        }
    }

    /// Sets the record `key` to `value`, once, as promise 6 says; `kept` is the value the
    /// store holds under it, known from a round before, if any.
    fn set(
        &mut self,
        key: Vec<u8>,
        value: Vec<u8>,
        kept: Option<Vec<u8>>,
    ) -> Result<SetOnce, StoreError> {
        if let Some(existing) = kept.filter(|_| !self.values.contains_key(&key)) {
            self.values.insert(key.clone(), existing);
        }
        match self.values.get(&key) {
            Some(existing) if *existing == value => Ok(SetOnce::Same),
            Some(existing) => Err(StoreError::RecordConflict {
                existing: existing.clone(),
                key,
            }),
            None => {
                self.values.insert(key.clone(), value.clone());
                self.unwritten.push((key, value));
                Ok(SetOnce::Stored)
            }
        }
    }
}

/// Whether a record found under `key` is kept: one of a region's goes with a drop.
fn keeps(key: &[u8]) -> bool {
    !key.starts_with(REGION_RECORDS_PREFIX)
}

impl<O: ObjectBackend> Overlay<O> {
    /// Nothing held yet, over `inner`, with the graph records `kept` across rounds.
    pub(crate) fn new(inner: O, kept: Kept) -> Self {
        Self {
            inner,
            state: Arc::default(),
            kept,
            expected: None,
        }
    }

    /// The same overlay, holding the same, whose reads of objects look first in the public
    /// part of `bubble`, if any, where the caller expects them, and whose reads of records
    /// look, past the permanent store, under its prefix alone (see [`FindsRecords`]): the
    /// store below, a round's, would look in each of its bubbles in turn. A round reads
    /// each member's stack at once, each in its workspace's bubble. An object is the same
    /// wherever it is found; a bubble in the trash holds nothing.
    pub(crate) fn expecting(&self, bubble: Option<BubbleId>) -> Self {
        Self {
            expected: bubble,
            ..self.clone()
        }
    }

    /// What is known here of the record `key`: its value held for the round or kept
    /// across rounds, or found in a bubble, or that it is taken as absent; or that the
    /// store below has to say.
    fn held(&self, state: &State, key: &[u8]) -> Held {
        match state
            .values
            .get(key)
            .cloned()
            .or_else(|| self.kept.get(key))
            .or_else(|| state.in_bubbles.get(key).cloned())
        {
            Some(value) => Held::Known(Some(value)),
            None if state.absent.contains(key) => Held::Known(None),
            None => Held::Below,
        }
    }

    /// The objects it wrote to the store below so far, of those that waited: the store
    /// holds each in its public namespace.
    pub(crate) fn written(&self) -> BTreeSet<Hash> {
        self.lock().written.clone()
    }

    /// Takes the derived values of the changeset `id` as absent from the store below: its
    /// tree and its graph record, which a member derives as it makes it (see
    /// [`absent`](Self::absent)).
    pub(crate) fn made(&self, id: ChangesetId) {
        self.absent([mapping_key::<RootTree>(id), mapping_key::<GraphRecord>(id)]);
    }

    /// Takes the records under `keys` as absent from the store below, and reads them no
    /// more: the derived values of a changeset the round made, whose bytes name a parent
    /// made in the round or the ref's head, so that it is new unless the very same
    /// changeset was made before. If it was, its values are derived again, the same, and
    /// the store finds them there already when they are written.
    pub(crate) fn absent(&self, keys: impl IntoIterator<Item = Vec<u8>>) {
        self.lock().absent.extend(keys);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Every change under the lock is one step: a task that panicked left it whole.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes what waits: every object at the same time, at most [`PUTS_AT_ONCE`] at once,
    /// then, once all are written, the records in one call, in the order they were set.
    ///
    /// # Errors
    ///
    /// The store's: what was not written is dropped, and the round that wrote it fails.
    pub(crate) async fn flush(&self) -> Result<(), StoreError> {
        let waiting = self.take();
        self.write_objects(waiting.objects).await?;
        self.write_records(waiting.records).await
    }

    /// What waits, taken out to be written, in two steps: [`Overlay::write_objects`], then,
    /// once it is done, the records. A round joins the first step with the promotion's
    /// objects, and sets the records in one call with the promotion's, so that both share
    /// the store's syncs, then keeps them ([`Overlay::wrote_records`]).
    pub(crate) fn take(&self) -> Waiting {
        let mut state = self.lock();
        state.waiting_bytes = 0;
        Waiting {
            objects: std::mem::take(&mut state.waiting).into_iter().collect(),
            records: std::mem::take(&mut state.unwritten),
        }
    }

    /// Writes `objects`, taken out of those waiting: every one at the same time, at most
    /// [`PUTS_AT_ONCE`] at once.
    ///
    /// # Errors
    ///
    /// The store's: the round that wrote them fails.
    pub(crate) async fn write_objects(
        &self,
        objects: Vec<(Hash, (ObjectType, Vec<u8>))>,
    ) -> Result<(), StoreError> {
        for turn in objects.chunks(PUTS_AT_ONCE) {
            let puts = join_all(
                turn.iter()
                    .map(|(id, (ty, bytes))| self.inner.put(*ty, *id, bytes.clone())),
            )
            .await;
            for put in puts {
                put?;
            }
            // Held as read now: the store below holds them, and the round's checks read
            // them again.
            let mut state = self.lock();
            for (id, (ty, bytes)) in turn {
                let stored = Stored {
                    ty: *ty,
                    bytes: bytes.clone(),
                };
                state.keep_read(*id, &stored);
                state.written.insert(*id);
            }
        }
        Ok(())
    }

    /// The object `id`, if it holds it: waiting to be written, written, or read.
    pub(crate) fn held_object(&self, id: Hash) -> Option<Stored> {
        self.lock().object(id)
    }

    /// Writes `records`, taken out of those waiting, in one call, in the order they were
    /// set: once the objects they may name are written.
    ///
    /// # Errors
    ///
    /// The store's: the round that wrote them fails.
    pub(crate) async fn write_records(
        &self,
        records: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        if !records.is_empty() {
            self.inner.set_records(records.clone()).await?;
            self.wrote_records(&records);
        }
        Ok(())
    }

    /// Keeps `records`, taken out of those waiting, as the store holds them: set, once the
    /// objects they may name were written, the store answering stored or the same.
    pub(crate) fn wrote_records(&self, records: &[(Vec<u8>, Vec<u8>)]) {
        for (key, value) in records {
            self.kept.keep(key, value);
        }
    }
}

impl<O: FindsRecords> Overlay<O> {
    /// The records of `keys`, as [`ObjectBackend::records`] reads them: those it holds from
    /// memory, the others in one read of the store below, each looked for, past its
    /// permanent namespace, in the bubble `expected` gives it (one for each key, or none:
    /// see [`FindsRecords`]). A round reads ahead the records of its members' stacks so,
    /// each in its workspace's bubble.
    ///
    /// # Errors
    ///
    /// The store's.
    pub(crate) async fn records_expecting(
        &self,
        keys: &[Vec<u8>],
        expected: &[Option<BubbleId>],
    ) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        check_keys(keys)?;
        let held: Vec<Held> = {
            let state = self.lock();
            keys.iter().map(|key| self.held(&state, key)).collect()
        };
        let (missing, expecting): (Vec<Vec<u8>>, Vec<Option<BubbleId>>) = keys
            .iter()
            .enumerate()
            .zip(&held)
            .filter(|(_, held)| matches!(held, Held::Below))
            .map(|((place, key), _)| (key.clone(), expected.get(place).copied().flatten()))
            .unzip();
        let mut found = if missing.is_empty() {
            Vec::new()
        } else {
            self.read_below(&missing, &expecting).await?
        }
        .into_iter();
        let values = held
            .into_iter()
            .map(|held| match held {
                Held::Known(value) => value,
                Held::Below => found.next().flatten(),
            })
            .collect();
        Ok(values)
    }

    /// The records of `keys` in the store below, each looked for as `expected` says (see
    /// [`FindsRecords`]), and kept as found: one of its permanent namespace for the round
    /// and, a graph record, across rounds ([`Kept`]); one of a bubble for the round alone,
    /// apart, as it does not say what the permanent namespace holds. A record of a region
    /// is not kept: a drop removes it.
    async fn read_below(
        &self,
        keys: &[Vec<u8>],
        expected: &[Option<BubbleId>],
    ) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let found = self.inner.records_found(keys, expected).await?;
        let mut state = self.lock();
        let values = keys
            .iter()
            .zip(found)
            .map(|(key, found)| {
                let FoundRecord { value, permanent } = found?;
                match (keeps(key), permanent) {
                    (false, _) => {}
                    (true, true) => {
                        self.kept.keep(key, &value);
                        state.values.insert(key.clone(), value.clone());
                    }
                    (true, false) => {
                        state.in_bubbles.insert(key.clone(), value.clone());
                    }
                }
                Some(value)
            })
            .collect();
        Ok(values)
    }
}

/// What an overlay held to write, taken out of it ([`Overlay::take`]).
pub(crate) struct Waiting {
    /// The objects, by id, with their types and bytes.
    pub(crate) objects: Vec<(Hash, (ObjectType, Vec<u8>))>,
    /// The records, in the order they were set.
    pub(crate) records: Vec<(Vec<u8>, Vec<u8>)>,
}

impl<O: FindsRecords> ObjectBackend for Overlay<O> {
    /// Checks the object as a store does (promise 2), and holds it.
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        check_object(ty, id, &bytes)?;
        let full = self.lock().waiting_bytes >= HELD_BYTES;
        if full {
            self.flush().await?;
        }
        let mut state = self.lock();
        if state.waiting.contains_key(&id) || state.read.contains_key(&id) {
            return Ok(Put::AlreadyThere);
        }
        state.waiting_bytes = state.waiting_bytes.saturating_add(bytes.len());
        state.waiting.insert(id, (ty, bytes));
        Ok(Put::Stored)
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        if let Some(stored) = self.lock().object(id) {
            return Ok(Some(stored));
        }
        let expected = match self.expected {
            Some(bubble) => {
                let ns = Namespace::PUBLIC.in_bubble(bubble);
                match self.inner.get_in(&ns, id).await {
                    Err(StoreError::InTrash { .. }) => None,
                    found => found?,
                }
            }
            None => None,
        };
        let got = match expected {
            Some(found) => Some(found),
            None => self.inner.get(id).await?,
        };
        if let Some(stored) = &got {
            self.lock().keep_read(id, stored);
        }
        Ok(got)
    }

    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        let held = {
            let state = self.lock();
            state.waiting.contains_key(&id) || state.read.contains_key(&id)
        };
        if held {
            return Ok(true);
        }
        self.inner.has(id).await
    }

    /// Checks the record as a store does (promise 6), and holds it.
    fn set_record(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> impl Future<Output = Result<SetOnce, StoreError>> + Send {
        ready(check_record(&key, &value).and_then(|()| {
            let kept = self.kept.get(&key);
            self.lock().set(key, value, kept)
        }))
    }

    fn set_records(
        &self,
        records: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> impl Future<Output = Result<Vec<SetOnce>, StoreError>> + Send {
        ready(check_records(&records).and_then(|()| {
            let kept: Vec<Option<Vec<u8>>> =
                records.iter().map(|(key, _)| self.kept.get(key)).collect();
            let mut state = self.lock();
            records
                .into_iter()
                .zip(kept)
                .map(|((key, value), kept)| state.set(key, value, kept))
                .collect()
        }))
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        check_key(key)?;
        if let Held::Known(value) = self.held(&self.lock(), key) {
            return Ok(value);
        }
        let mut found = self.read_below(&[key.to_vec()], &[self.expected]).await?;
        Ok(found.pop().flatten())
    }

    /// Those it holds from memory, the others in one read of the store below.
    async fn records(&self, keys: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        self.records_expecting(keys, &vec![self.expected; keys.len()])
            .await
    }

    fn put_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        let ns = ns.clone();
        async move {
            if ns.is_public() {
                self.put(ty, id, bytes).await
            } else {
                self.inner.put_in(&ns, ty, id, bytes).await
            }
        }
    }

    fn put_frame_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        let ns = ns.clone();
        async move {
            if ns.is_public() {
                self.put(ty, id, bytes).await
            } else {
                self.inner.put_frame_in(&ns, ty, id, bytes, frame).await
            }
        }
    }

    fn get_in(
        &self,
        ns: &Namespace,
        id: Hash,
    ) -> impl Future<Output = Result<Option<Stored>, StoreError>> + Send {
        let ns = ns.clone();
        async move {
            if ns.is_public() {
                self.get(id).await
            } else {
                self.inner.get_in(&ns, id).await
            }
        }
    }

    fn frame_in(
        &self,
        ns: &Namespace,
        id: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
        let ns = ns.clone();
        async move {
            if ns.is_public() {
                self.frame(id).await
            } else {
                self.inner.frame_in(&ns, id).await
            }
        }
    }

    fn has_in(
        &self,
        ns: &Namespace,
        id: Hash,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send {
        let ns = ns.clone();
        async move {
            if ns.is_public() {
                self.has(id).await
            } else {
                self.inner.has_in(&ns, id).await
            }
        }
    }

    fn has_many_in(
        &self,
        ns: &Namespace,
        ids: &[Hash],
    ) -> impl Future<Output = Result<Vec<bool>, StoreError>> + Send {
        let ns = ns.clone();
        async move {
            if !ns.is_public() {
                return self.inner.has_many_in(&ns, ids).await;
            }
            let mut held: Vec<bool> = {
                let state = self.lock();
                ids.iter()
                    .map(|id| state.waiting.contains_key(id) || state.read.contains_key(id))
                    .collect()
            };
            let missing: Vec<Hash> = ids
                .iter()
                .zip(&held)
                .filter(|(_, held)| !**held)
                .map(|(id, _)| *id)
                .collect();
            if missing.is_empty() {
                return Ok(held);
            }
            let mut found = self.inner.has_many_in(&ns, &missing).await?.into_iter();
            for one in &mut held {
                if !*one {
                    *one = found.next().unwrap_or(false);
                }
            }
            Ok(held)
        }
    }

    fn regions_held(&self) -> impl Future<Output = Result<Vec<RegionId>, StoreError>> + Send {
        self.inner.regions_held()
    }

    fn drop_region(
        &self,
        region: &RegionId,
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        self.inner.drop_region(region)
    }

    fn make_bubble(
        &self,
        bubble: &BubbleId,
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        self.inner.make_bubble(bubble)
    }

    fn open_bubbles(
        &self,
        bubbles: &[BubbleId],
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        self.inner.open_bubbles(bubbles)
    }

    fn drop_bubbles(
        &self,
        bubbles: &[BubbleId],
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        self.inner.drop_bubbles(bubbles)
    }

    fn restore_bubble(
        &self,
        bubble: &BubbleId,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.inner.restore_bubble(bubble)
    }

    fn remove_bubbles(
        &self,
        bubbles: &[BubbleId],
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        self.inner.remove_bubbles(bubbles)
    }

    fn bubbles_in_trash(&self) -> impl Future<Output = Result<Vec<BubbleId>, StoreError>> + Send {
        self.inner.bubbles_in_trash()
    }

    fn bubble_bytes(
        &self,
        bubble: &BubbleId,
    ) -> impl Future<Output = Result<u64, StoreError>> + Send {
        self.inner.bubble_bytes(bubble)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use urd_store::{
        BubbleId, MemObjects, ObjectBackend, SetOnce, StoreError, bubble_records_prefix,
    };

    use super::{KEPT_BYTES, Kept, Overlay};
    use crate::scope::{InRound, Scope, Scoped};

    fn run<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn graph_key(kept: &Kept, n: u32) -> Vec<u8> {
        let mut key = kept.prefix.to_vec();
        key.extend_from_slice(&[0; 28]);
        key.extend_from_slice(&n.to_be_bytes());
        key
    }

    #[test]
    fn only_graph_records_are_kept_and_within_their_bound() {
        let kept = Kept::default();
        kept.keep(b"content/info/1/x", b"v");
        assert_eq!(kept.get(b"content/info/1/x"), None);

        let value = vec![7; 200];
        let first = graph_key(&kept, 0);
        kept.keep(&first, &value);
        assert_eq!(kept.get(&first), Some(value.clone()));
        // Enough records to fill the newer generation once: the first goes to the older,
        // and a read of it brings it back.
        let per_generation = KEPT_BYTES / (first.len() + value.len() + super::KEPT_OVERHEAD);
        for n in 1..=u32::try_from(per_generation).unwrap() {
            kept.keep(&graph_key(&kept, n), &value);
            assert!(kept.bytes() <= KEPT_BYTES);
        }
        assert_eq!(kept.get(&first), Some(value.clone()), "found in the older");
        // Two generations more: forgotten.
        for n in 0..u32::try_from(2 * per_generation).unwrap() {
            kept.keep(&graph_key(&kept, 1_000_000 + n), &value);
        }
        assert_eq!(kept.get(&first), None);
    }

    #[test]
    fn a_graph_record_written_by_a_round_is_known_to_the_next_without_a_read() {
        run(async {
            let kept = Kept::default();
            let key = graph_key(&kept, 1);
            let store = MemObjects::new();
            let round = Overlay::new(Scoped::permanent(store.clone()), kept.clone());
            assert_eq!(
                round.set_record(key.clone(), b"r".to_vec()).await.unwrap(),
                SetOnce::Stored
            );
            assert_eq!(
                store.record(&key).await.unwrap(),
                None,
                "waits for the flush"
            );
            round.flush().await.unwrap();
            assert_eq!(store.record(&key).await.unwrap(), Some(b"r".to_vec()));

            // The next round, over a store that holds nothing, answers from what was kept,
            // as the store it was written to would; and writes nothing it holds.
            let empty = MemObjects::new();
            let next = Overlay::new(Scoped::permanent(empty.clone()), kept);
            assert_eq!(next.record(&key).await.unwrap(), Some(b"r".to_vec()));
            assert_eq!(
                next.set_record(key.clone(), b"r".to_vec()).await.unwrap(),
                SetOnce::Same
            );
            assert!(matches!(
                next.set_record(key.clone(), b"other".to_vec()).await,
                Err(StoreError::RecordConflict { existing, .. }) if existing == b"r"
            ));
            next.flush().await.unwrap();
            assert_eq!(empty.record(&key).await.unwrap(), None);
        });
    }

    #[test]
    fn a_record_taken_as_absent_is_unread_and_its_value_set_again_is_the_same_below() {
        run(async {
            let store = MemObjects::new();
            store
                .set_record(b"d/1".to_vec(), b"v".to_vec())
                .await
                .unwrap();
            let round = Overlay::new(Scoped::permanent(store.clone()), Kept::default());
            round.absent([b"d/1".to_vec(), b"d/2".to_vec()]);
            assert_eq!(round.record(b"d/1").await.unwrap(), None);
            let keys = [b"d/2".to_vec(), b"d/1".to_vec()];
            assert_eq!(round.records(&keys).await.unwrap(), [None, None]);
            // Derived again, the same: set, then found there already when written.
            assert_eq!(
                round
                    .set_record(b"d/1".to_vec(), b"v".to_vec())
                    .await
                    .unwrap(),
                SetOnce::Stored
            );
            assert_eq!(round.record(b"d/1").await.unwrap(), Some(b"v".to_vec()));
            round.flush().await.unwrap();
            assert_eq!(store.record(b"d/1").await.unwrap(), Some(b"v".to_vec()));
        });
    }

    /// A round's overlay over `store`, through the scope of a round of lands of workspaces
    /// whose bubbles are `bubbles`.
    fn in_round(
        store: &MemObjects,
        bubbles: &[BubbleId],
        kept: Kept,
    ) -> Overlay<Scoped<MemObjects>> {
        let scope = Scope::Round(Arc::new(InRound::new(bubbles.to_vec())));
        Overlay::new(Scoped::permanent(store.clone()).with_scope(scope), kept)
    }

    #[test]
    fn a_record_found_in_a_bubble_is_never_taken_as_the_permanent_stores() {
        run(async {
            let kept = Kept::default();
            let key = graph_key(&kept, 1);
            let bubble = BubbleId::from_bytes([1; 16]);
            let store = MemObjects::new();
            let under = [&bubble_records_prefix(&bubble)[..], &key].concat();
            store.set_record(under, b"r".to_vec()).await.unwrap();

            // Read, then read again from memory; but not kept for the next round.
            let round = in_round(&store, &[bubble], kept.clone());
            assert_eq!(round.record(&key).await.unwrap(), Some(b"r".to_vec()));
            let keys = [key.clone()];
            assert_eq!(round.records(&keys).await.unwrap(), [Some(b"r".to_vec())]);
            let next = in_round(&MemObjects::new(), &[], kept.clone());
            assert_eq!(next.record(&key).await.unwrap(), None, "kept from a bubble");

            // Set under its key, it is written to the permanent store.
            assert_eq!(
                round.set_record(key.clone(), b"r".to_vec()).await.unwrap(),
                SetOnce::Stored
            );
            round.flush().await.unwrap();
            assert_eq!(store.record(&key).await.unwrap(), Some(b"r".to_vec()));
            let next = in_round(&MemObjects::new(), &[], kept);
            assert_eq!(next.record(&key).await.unwrap(), Some(b"r".to_vec()));
        });
    }

    #[test]
    fn a_record_the_permanent_store_lacks_is_read_in_the_bubble_expected_alone() {
        run(async {
            let key = b"d/1".to_vec();
            let (one, two) = (BubbleId::from_bytes([1; 16]), BubbleId::from_bytes([2; 16]));
            let store = MemObjects::new();
            let under = [&bubble_records_prefix(&two)[..], &key].concat();
            store.set_record(under, b"v".to_vec()).await.unwrap();

            let round = in_round(&store, &[one, two], Kept::default());
            let keys = [key.clone()];
            assert_eq!(round.expecting(Some(one)).record(&key).await.unwrap(), None);
            assert_eq!(
                round.expecting(Some(one)).records(&keys).await.unwrap(),
                [None]
            );
            let expected = [Some(one)];
            let read = round.records_expecting(&keys, &expected).await.unwrap();
            assert_eq!(read, [None]);
            // Nothing expected: every bubble of the round.
            let read = round.records_expecting(&keys, &[None]).await.unwrap();
            assert_eq!(read, [Some(b"v".to_vec())]);
            let round = in_round(&store, &[one, two], Kept::default());
            let expected = [Some(two)];
            let read = round.records_expecting(&keys, &expected).await.unwrap();
            assert_eq!(read, [Some(b"v".to_vec())]);
            assert_eq!(
                round.expecting(Some(one)).record(&key).await.unwrap(),
                Some(b"v".to_vec()),
                "read again from memory, wherever it was found"
            );
        });
    }
}
