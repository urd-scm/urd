//! The index kept in a metadata store: where it lives, its keys and values, and the
//! reading of its state when a store opens.
//!
//! The caller gives a [`MetaBackend`] and a key prefix. Under the prefix:
//!
//! ```text
//! prefix ‖ "m"                     the state: one value
//! prefix ‖ "n" ‖ segment (u64 BE)  a segment the mark has passed: its length, its last frame
//! prefix ‖ "o" ‖ id (32)           an entry: where the frame of an object is
//! ```
//!
//! The state and the records of segments sort before the entries, so that one scan reads
//! them all when a store opens. Values are little-endian:
//!
//! ```text
//! state  := layout (1) ‖ flags (1) ‖ objects (u64) ‖ segment (u64)
//!         ‖ last offset (u64) ‖ last length (u64) ‖ last id (32) ‖ saved (u64)
//! record := length (u64) ‖ has last (1) ‖ last offset (u64) ‖ last length (u64) ‖ last id (32)
//! entry  := kind (1) ‖ segment (u64) ‖ offset (u64) ‖ length (u64)
//! ```
//!
//! The **mark** is the end of the state's last frame, in the state's segment; segment `0`
//! means that nothing is indexed yet. The flags say whether a rebuild is clearing the index
//! (`1`), and whether the mark's segment was sealed by damage (`2`). **Saved** is what
//! compression saved in the frames before the mark: the bytes they would take more if every
//! object were stored whole. An entry's kind says whether the version that wrote it could
//! read the frame (`0`) or found it foreign (`1`): a later version may read a frame an
//! earlier one marked foreign, and checks it before it relies on it.
//!
//! This is layout `2`. Layout `1` had no saved bytes, and was written by versions that stored
//! every object whole: its state reads as one that saved nothing, and is written again in
//! layout `2` by the next transaction, so that an index of layout `1` needs no rebuild.

use std::fmt;
use std::future::Future;
use std::ops::Bound;
use std::pin::Pin;
use std::sync::Arc;

use urd_meta::{Entry, Key, KeyRange, MetaBackend, MetaError, Outcome, Read, Txn, Write};
use urd_types::Hash;

use crate::state::{Location, Mark};

/// The layout of the keys and values this version writes.
pub(crate) const LAYOUT: u8 = 2;

/// The layout of the versions that stored every object whole, which this version reads.
const WHOLE_LAYOUT: u8 = 1;

/// The most writes in one transaction, the state's included: within the default limits of a
/// metadata store (1,024 conditions and writes).
pub(crate) const MAX_WRITES: usize = 1000;

/// The keys a clearing reads at a time.
const CLEAR_PAGE: usize = 64 * MAX_WRITES;

/// The tag of the state's key.
const STATE: u8 = b'm';
/// The tag of a segment's record.
const RECORD: u8 = b'n';
/// The tag of an entry.
const ENTRY: u8 = b'o';

/// The flag of a state whose rebuild is clearing the index.
const CLEARING: u8 = 1;
/// The flag of a state whose mark's segment was sealed by damage.
const SEALED: u8 = 2;
/// The flag of a state that indexed no frame, and names the last segment started, durable
/// with its directory's entry.
const STARTED: u8 = 4;

const STATE_LEN: usize = WHOLE_STATE_LEN + 8;
/// The length of a state of layout `1`, without its saved bytes.
const WHOLE_STATE_LEN: usize = 2 + 8 * 4 + Hash::LEN;
const RECORD_LEN: usize = 8 + 1 + 8 * 2 + Hash::LEN;
const ENTRY_LEN: usize = 1 + 8 * 3;

/// A future of the metadata store, boxed, so that a store of any type fits behind one handle.
type Boxed<'a, T> = Pin<Box<dyn Future<Output = Result<T, MetaError>> + Send + 'a>>;

/// The calls of [`MetaBackend`] the index makes, in a form that a `dyn` can hold.
trait Backend: Send + Sync + 'static {
    fn txn(&self, txn: Txn) -> Boxed<'_, Outcome>;
    fn get<'a>(&'a self, key: &'a [u8]) -> Boxed<'a, Read<Option<Entry>>>;
    fn get_many(&self, keys: Vec<Key>) -> Boxed<'_, Read<Vec<Option<Entry>>>>;
    fn scan(&self, range: KeyRange, limit: usize) -> Boxed<'_, Read<Vec<(Key, Entry)>>>;
}

impl<M: MetaBackend> Backend for M {
    fn txn(&self, txn: Txn) -> Boxed<'_, Outcome> {
        // Submitted here, when called: the transactions of one caller apply in order.
        Box::pin(MetaBackend::txn(self, txn))
    }

    fn get<'a>(&'a self, key: &'a [u8]) -> Boxed<'a, Read<Option<Entry>>> {
        Box::pin(MetaBackend::get(self, key))
    }

    fn get_many(&self, keys: Vec<Key>) -> Boxed<'_, Read<Vec<Option<Entry>>>> {
        Box::pin(MetaBackend::get_many(self, keys))
    }

    fn scan(&self, range: KeyRange, limit: usize) -> Boxed<'_, Read<Vec<(Key, Entry)>>> {
        Box::pin(MetaBackend::scan(self, range, limit))
    }
}

/// Where a store keeps its index: a metadata store, and the prefix of the keys the index
/// takes in it. See the [crate documentation](crate#the-index).
///
/// Cheap to clone. Nothing else may write under the prefix, and one store at a time may use
/// it: the index describes the segments of one directory.
#[derive(Clone)]
pub struct Index {
    store: Arc<dyn Backend>,
    prefix: Arc<[u8]>,
}

impl fmt::Debug for Index {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Index")
            .field("prefix", &self.prefix.escape_ascii().to_string())
            .finish_non_exhaustive()
    }
}

impl Index {
    /// The index kept in `meta`, under keys that start with `prefix`.
    ///
    /// The store's limits must take keys of the prefix's length and 33 bytes more, and
    /// transactions of 1,024 writes.
    pub fn new<M: MetaBackend>(meta: M, prefix: impl Into<Vec<u8>>) -> Self {
        Self {
            store: Arc::new(meta),
            prefix: prefix.into().into(),
        }
    }

    /// The prefix of its keys.
    pub fn prefix(&self) -> &[u8] {
        &self.prefix
    }

    /// Removes the index: its state first, so that it is missing from then on, then every
    /// other key under its prefix. The next store that opens with it scans every segment,
    /// and one open for writing writes it again. No store may use it meanwhile.
    ///
    /// # Errors
    ///
    /// The error of the metadata store. What was removed stays removed; the index is
    /// missing once the first transaction is answered.
    pub async fn remove(&self) -> Result<(), MetaError> {
        let state = Txn::new(Vec::new(), vec![Write::Delete(self.key(STATE, &[]))]);
        committed(&self.store.txn(state).await?)?;
        self.delete_all(self.after_state()).await
    }

    /// Deletes every key of `range`, a page at a time, the transactions of a page together.
    pub(crate) async fn delete_all(&self, range: KeyRange) -> Result<(), MetaError> {
        loop {
            let page = self.store.scan(range.clone(), CLEAR_PAGE).await?.value;
            if page.is_empty() {
                return Ok(());
            }
            let txns: Vec<Txn> = page
                .chunks(MAX_WRITES)
                .map(|keys| {
                    let deletes = keys.iter().map(|(key, _)| Write::Delete(key.clone()));
                    Txn::new(Vec::new(), deletes.collect())
                })
                .collect();
            self.submit(txns).await?;
        }
    }

    /// Submits `txns` at once, in order, so that the metadata store may join them in one
    /// commit, then waits for each.
    pub(crate) async fn submit(&self, txns: Vec<Txn>) -> Result<(), MetaError> {
        let store = self.store.clone();
        let answers: Vec<_> = txns.into_iter().map(|txn| store.txn(txn)).collect();
        for answer in answers {
            committed(&answer.await?)?;
        }
        Ok(())
    }

    /// Whether the index holds any key but its state: a record or an entry.
    pub(crate) async fn holds_entries(&self) -> Result<bool, MetaError> {
        let found = self.store.scan(self.after_state(), 1).await?;
        Ok(!found.value.is_empty())
    }

    /// The key of `tag` followed by `rest`.
    fn key(&self, tag: u8, rest: &[u8]) -> Key {
        let mut key = Vec::with_capacity(self.prefix.len() + 1 + rest.len());
        key.extend_from_slice(&self.prefix);
        key.push(tag);
        key.extend_from_slice(rest);
        key
    }

    /// The key of the state.
    pub(crate) fn state_key(&self) -> Key {
        self.key(STATE, &[])
    }

    /// The key of the record of `segment`.
    pub(crate) fn record_key(&self, segment: u64) -> Key {
        self.key(RECORD, &segment.to_be_bytes())
    }

    /// The key of the entry of `id`.
    pub(crate) fn entry_key(&self, id: Hash) -> Key {
        self.key(ENTRY, id.as_bytes())
    }

    /// Every key of the index after its state: the records and the entries.
    pub(crate) fn after_state(&self) -> KeyRange {
        KeyRange::prefix(&self.prefix).after(&self.state_key())
    }

    /// Reads the state and the records of segments, in one scan.
    pub(crate) async fn read(&self) -> Result<Known, Rebuild> {
        let failed = |error: MetaError| Rebuild::Failed(error.to_string());
        let range = KeyRange::new(
            Bound::Included(self.key(STATE, &[])),
            Bound::Excluded(self.key(ENTRY, &[])),
        );
        let mut found = Vec::new();
        let mut next = range.clone();
        loop {
            let page = self
                .store
                .scan(next.clone(), CLEAR_PAGE)
                .await
                .map_err(failed)?;
            let full = page.value.len() == CLEAR_PAGE;
            if let Some((last, _)) = page.value.last() {
                next = range.after(last);
            }
            found.extend(page.value);
            if !full {
                break;
            }
        }
        let state_key = self.state_key();
        let mut state = None;
        let mut records = std::collections::BTreeMap::new();
        for (key, entry) in found {
            if key == state_key {
                state = Some(entry.value);
                continue;
            }
            let number = key
                .get(self.prefix.len() + 1..)
                .and_then(|rest| <[u8; 8]>::try_from(rest).ok())
                .map(u64::from_be_bytes)
                .ok_or_else(|| Rebuild::Unreadable("a key of a segment's record".to_owned()))?;
            let record = decode_record(&entry.value)
                .ok_or_else(|| Rebuild::Unreadable(format!("the record of segment {number}")))?;
            records.insert(number, record);
        }
        let state = state.ok_or(Rebuild::Missing)?;
        let layout = state.first().copied().unwrap_or(0);
        if layout != LAYOUT && layout != WHOLE_LAYOUT {
            return Err(Rebuild::Layout(layout));
        }
        let state =
            decode_state(&state).ok_or_else(|| Rebuild::Unreadable("the state".to_owned()))?;
        if state.clearing {
            return Err(Rebuild::Unfinished);
        }
        Ok(Known { state, records })
    }

    /// The entry of `id`, if the index holds one.
    pub(crate) async fn lookup(&self, id: Hash) -> Result<Option<Found>, MetaError> {
        let key = self.entry_key(id);
        let read = self.store.get(&key).await?;
        read.value.map(|entry| decoded(id, &entry)).transpose()
    }

    /// The entries of the ids between `start` and `end`, in the order of the ids, at most
    /// `limit`: each id with where its frame is, whatever the mark. The caller keeps those
    /// it trusts.
    pub(crate) async fn entries(
        &self,
        start: Bound<Hash>,
        end: Bound<Hash>,
        limit: usize,
    ) -> Result<Vec<(Hash, Found)>, MetaError> {
        let key = |id: Hash| self.entry_key(id);
        let start = match start {
            Bound::Included(id) => Bound::Included(key(id)),
            Bound::Excluded(id) => Bound::Excluded(key(id)),
            Bound::Unbounded => Bound::Included(self.key(ENTRY, &[])),
        };
        let end = match end {
            Bound::Included(id) => Bound::Included(key(id)),
            Bound::Excluded(id) => Bound::Excluded(key(id)),
            Bound::Unbounded => Bound::Excluded(self.key(ENTRY + 1, &[])),
        };
        let page = self.store.scan(KeyRange::new(start, end), limit).await?;
        let skip = self.prefix.len() + 1;
        page.value
            .into_iter()
            .map(|(key, entry)| {
                let bytes: [u8; Hash::LEN] = key
                    .get(skip..)
                    .and_then(|rest| rest.try_into().ok())
                    .ok_or_else(|| MetaError::Corrupt("a key of the index's entries".to_owned()))?;
                let id = Hash::from_bytes(bytes);
                Ok((id, decoded(id, &entry)?))
            })
            .collect()
    }

    /// The entry of each of `ids`, in the order given, if the index holds one: in one read
    /// of its store ([`MetaBackend::get_many`]), where a lookup of each would make one read
    /// of each. The caller bounds the list.
    pub(crate) async fn lookup_many(&self, ids: &[Hash]) -> Result<Vec<Option<Found>>, MetaError> {
        let keys = ids.iter().map(|id| self.entry_key(*id)).collect();
        let read = self.store.get_many(keys).await?;
        if read.value.len() != ids.len() {
            return Err(MetaError::Internal(format!(
                "a read of {} keys gave {} answers",
                ids.len(),
                read.value.len()
            )));
        }
        read.value
            .into_iter()
            .zip(ids)
            .map(|(entry, id)| entry.map(|entry| decoded(*id, &entry)).transpose())
            .collect()
    }
}

/// The entry of the object `id` that `entry` holds.
fn decoded(id: Hash, entry: &Entry) -> Result<Found, MetaError> {
    decode_entry(&entry.value)
        .ok_or_else(|| MetaError::Corrupt(format!("the index's entry of object {id} is damaged")))
}

/// The error for an outcome that is not a commit: the index's transactions have no
/// conditions, so a conflict means another writer under the prefix.
fn committed(outcome: &Outcome) -> Result<(), MetaError> {
    match outcome {
        Outcome::Committed { .. } => Ok(()),
        Outcome::Conflict { .. } => Err(MetaError::Internal(
            "a transaction of the index without conditions conflicted".to_owned(),
        )),
    }
}

/// Why a store opened with an index scanned every segment, rather than from the mark.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Rebuild {
    /// The index has no state: it was never written, or it was removed.
    Missing,
    /// The state is of another layout, of another version.
    Layout(u8),
    /// A rebuild began to clear the index, and did not finish.
    Unfinished,
    /// A value of the index can't be read: what it is.
    Unreadable(String),
    /// The metadata store failed while it was read: its error.
    Failed(String),
    /// The segments do not agree with the index.
    Disagrees(Disagreement),
}

impl fmt::Display for Rebuild {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("the index is missing"),
            Self::Layout(layout) => write!(f, "the index is of layout {layout}, not {LAYOUT}"),
            Self::Unfinished => f.write_str("a rebuild of the index did not finish"),
            Self::Unreadable(what) => write!(f, "{what} of the index can't be read"),
            Self::Failed(why) => write!(f, "the index could not be read: {why}"),
            Self::Disagrees(why) => write!(f, "the segments disagree with the index: {why}"),
        }
    }
}

/// How the segments disagree with the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Disagreement {
    /// A segment the index names is gone.
    Missing {
        /// The segment's number.
        segment: u64,
    },
    /// A segment is shorter than its indexed frames, or a segment the mark has passed, and
    /// that never changes again, changed its length.
    Length {
        /// The segment's number.
        segment: u64,
        /// Its length now.
        len: u64,
        /// The length the index expects: at least this much for the mark's segment, exactly
        /// this much for the others.
        indexed: u64,
    },
    /// The last frame the index names in a segment is not there.
    Frame {
        /// The segment's number.
        segment: u64,
        /// Where the frame should start.
        offset: u64,
    },
    /// A segment before the mark that the index does not know.
    Unknown {
        /// The segment's number.
        segment: u64,
    },
}

impl fmt::Display for Disagreement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Missing { segment } => write!(f, "segment {segment} is missing"),
            Self::Length {
                segment,
                len,
                indexed,
            } => write!(
                f,
                "segment {segment} is {len} bytes long, the index expects {indexed}"
            ),
            Self::Frame { segment, offset } => write!(
                f,
                "segment {segment} does not hold the indexed frame at offset {offset}"
            ),
            Self::Unknown { segment } => {
                write!(f, "segment {segment}, before the mark, is not indexed")
            }
        }
    }
}

/// The frame a state or a record names last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Last {
    pub(crate) offset: u64,
    pub(crate) len: u64,
    pub(crate) id: Hash,
}

impl Last {
    pub(crate) fn end(&self) -> u64 {
        self.offset.saturating_add(self.len)
    }
}

/// The state of the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct State {
    /// A rebuild is clearing the index: nothing in it is trusted.
    pub(crate) clearing: bool,
    /// The mark's segment was sealed by damage, and takes no more appends.
    pub(crate) sealed: bool,
    /// The objects the index holds, in frames this version can read.
    pub(crate) objects: u64,
    /// The mark's segment: `0` when nothing is indexed, unless a segment was started since,
    /// durable with its directory's entry, and no frame indexed: then that segment, with no
    /// `last`, and no mark.
    pub(crate) segment: u64,
    /// The last frame indexed: the mark is its end.
    pub(crate) last: Option<Last>,
    /// What compression saved in the frames before the mark: the bytes they would take
    /// more with every object whole.
    pub(crate) saved: u64,
}

impl State {
    /// The state of an index that holds nothing.
    pub(crate) const EMPTY: Self = Self {
        clearing: false,
        sealed: false,
        objects: 0,
        segment: 0,
        last: None,
        saved: 0,
    };

    /// The mark.
    pub(crate) fn mark(&self) -> Mark {
        match self.last {
            Some(last) if self.segment != 0 => Mark {
                segment: self.segment,
                offset: last.end(),
            },
            _ => Mark::NONE,
        }
    }
}

/// What the record of a segment the mark has passed says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Record {
    /// The segment's length when the mark passed it: it never changes again.
    pub(crate) len: u64,
    /// Its last frame, if it holds any.
    pub(crate) last: Option<Last>,
}

/// What the index says when a store opens.
#[derive(Clone, Debug)]
pub(crate) struct Known {
    pub(crate) state: State,
    pub(crate) records: std::collections::BTreeMap<u64, Record>,
}

/// What an entry says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Found {
    /// Whether the frame is foreign: this version can't read it.
    pub(crate) foreign: bool,
    /// Where the frame is.
    pub(crate) at: Location,
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    bytes
        .get(at..at + 8)
        .and_then(|b| <[u8; 8]>::try_from(b).ok())
        .map(u64::from_le_bytes)
}

fn hash_at(bytes: &[u8], at: usize) -> Option<Hash> {
    bytes
        .get(at..at + Hash::LEN)
        .and_then(|b| <[u8; Hash::LEN]>::try_from(b).ok())
        .map(Hash::from_bytes)
}

fn put_last(out: &mut Vec<u8>, last: Option<Last>) {
    let last = last.unwrap_or(Last {
        offset: 0,
        len: 0,
        id: Hash::from_bytes([0; Hash::LEN]),
    });
    out.extend_from_slice(&last.offset.to_le_bytes());
    out.extend_from_slice(&last.len.to_le_bytes());
    out.extend_from_slice(last.id.as_bytes());
}

/// The bytes of `state`.
pub(crate) fn encode_state(state: &State) -> Vec<u8> {
    let mut out = Vec::with_capacity(STATE_LEN);
    out.push(LAYOUT);
    let mut flags = 0;
    if state.clearing {
        flags |= CLEARING;
    }
    if state.sealed {
        flags |= SEALED;
    }
    if state.last.is_none() && state.segment != 0 {
        flags |= STARTED;
    }
    out.push(flags);
    out.extend_from_slice(&state.objects.to_le_bytes());
    let segment = state.segment;
    out.extend_from_slice(&segment.to_le_bytes());
    put_last(&mut out, state.last.filter(|_| segment != 0));
    out.extend_from_slice(&state.saved.to_le_bytes());
    out
}

/// The state in `bytes`, of this layout or of layout `1`, which saved nothing.
fn decode_state(bytes: &[u8]) -> Option<State> {
    let saved = match (bytes.first().copied(), bytes.len()) {
        (Some(LAYOUT), STATE_LEN) => u64_at(bytes, WHOLE_STATE_LEN)?,
        (Some(WHOLE_LAYOUT), WHOLE_STATE_LEN) => 0,
        _ => return None,
    };
    let flags = bytes[1];
    if flags & !(CLEARING | SEALED | STARTED) != 0 {
        return None;
    }
    let segment = u64_at(bytes, 10)?;
    let started = flags & STARTED != 0;
    if started && segment == 0 {
        return None;
    }
    let last = Last {
        offset: u64_at(bytes, 18)?,
        len: u64_at(bytes, 26)?,
        id: hash_at(bytes, 34)?,
    };
    last.offset.checked_add(last.len)?;
    Some(State {
        clearing: flags & CLEARING != 0,
        sealed: flags & SEALED != 0,
        objects: u64_at(bytes, 2)?,
        segment,
        last: (segment != 0 && !started).then_some(last),
        saved,
    })
}

/// The bytes of `record`.
pub(crate) fn encode_record(record: &Record) -> Vec<u8> {
    let mut out = Vec::with_capacity(RECORD_LEN);
    out.extend_from_slice(&record.len.to_le_bytes());
    out.push(u8::from(record.last.is_some()));
    put_last(&mut out, record.last);
    out
}

fn decode_record(bytes: &[u8]) -> Option<Record> {
    if bytes.len() != RECORD_LEN || bytes[8] > 1 {
        return None;
    }
    let last = Last {
        offset: u64_at(bytes, 9)?,
        len: u64_at(bytes, 17)?,
        id: hash_at(bytes, 25)?,
    };
    last.offset.checked_add(last.len)?;
    Some(Record {
        len: u64_at(bytes, 0)?,
        last: (bytes[8] == 1).then_some(last),
    })
}

/// The bytes of an entry.
pub(crate) fn encode_entry(found: &Found) -> Vec<u8> {
    let mut out = Vec::with_capacity(ENTRY_LEN);
    out.push(u8::from(found.foreign));
    out.extend_from_slice(&found.at.segment.to_le_bytes());
    out.extend_from_slice(&found.at.offset.to_le_bytes());
    out.extend_from_slice(&found.at.len.to_le_bytes());
    out
}

fn decode_entry(bytes: &[u8]) -> Option<Found> {
    if bytes.len() != ENTRY_LEN || bytes[0] > 1 {
        return None;
    }
    let at = Location {
        segment: u64_at(bytes, 1)?,
        offset: u64_at(bytes, 9)?,
        len: u64_at(bytes, 17)?,
    };
    at.offset.checked_add(at.len)?;
    Some(Found {
        foreign: bytes[0] == 1,
        at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_read_back_as_written() {
        let id = Hash::from_bytes([7; Hash::LEN]);
        let last = Some(Last {
            offset: 16,
            len: 200,
            id,
        });
        for state in [
            State::EMPTY,
            State {
                clearing: true,
                sealed: true,
                objects: 12,
                segment: 3,
                last,
                saved: 70_000,
            },
        ] {
            assert_eq!(decode_state(&encode_state(&state)), Some(state));
        }
        for record in [
            Record {
                len: 16,
                last: None,
            },
            Record { len: 216, last },
        ] {
            assert_eq!(decode_record(&encode_record(&record)), Some(record));
        }
        let found = Found {
            foreign: true,
            at: Location {
                segment: 2,
                offset: 16,
                len: 52,
            },
        };
        assert_eq!(decode_entry(&encode_entry(&found)), Some(found));
        // A byte more or less, or an unknown flag, is no value.
        let state = encode_state(&State::EMPTY);
        assert_eq!(decode_state(&state[1..]), None);
        let mut flagged = state.clone();
        flagged[1] = 4;
        assert_eq!(decode_state(&flagged), None);
        assert_eq!(decode_entry(&[2; ENTRY_LEN]), None);
    }

    #[test]
    fn a_state_of_the_layout_before_reads_as_one_that_saved_nothing() {
        let id = Hash::from_bytes([7; Hash::LEN]);
        // As a version that stored every object whole wrote it.
        let mut before = vec![1, SEALED];
        before.extend_from_slice(&12_u64.to_le_bytes());
        before.extend_from_slice(&3_u64.to_le_bytes());
        before.extend_from_slice(&16_u64.to_le_bytes());
        before.extend_from_slice(&200_u64.to_le_bytes());
        before.extend_from_slice(id.as_bytes());
        let state = State {
            clearing: false,
            sealed: true,
            objects: 12,
            segment: 3,
            last: Some(Last {
                offset: 16,
                len: 200,
                id,
            }),
            saved: 0,
        };
        assert_eq!(decode_state(&before), Some(state));
        // Written again, in this layout: the same, and its saved bytes after.
        let written = encode_state(&state);
        assert_eq!(written[0], 2);
        assert_eq!(written[1..before.len()], before[1..]);
        assert_eq!(written[before.len()..], 0_u64.to_le_bytes());
        // Each layout with its own length only.
        let mut longer = before.clone();
        longer.extend_from_slice(&[0; 8]);
        assert_eq!(decode_state(&longer), None);
        assert_eq!(decode_state(&written[..before.len()]), None);
        let mut other = written.clone();
        other[0] = 3;
        assert_eq!(decode_state(&other), None);
    }
}
