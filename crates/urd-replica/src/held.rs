//! Records as a store node holds them: **committed** or **provisional**, and the index of the
//! committed ones by the leaf of their key, for anti-entropy.
//!
//! A writer first sets the records of a run provisional on `W` owners, then commits them
//! (see [Records](crate::replicated#records)). The rules a node follows, for each record:
//!
//! | held \ written       | provisional          | committed            |
//! |----------------------|----------------------|----------------------|
//! | nothing              | stored, provisional  | stored, committed    |
//! | the same value       | the same             | made committed       |
//! | another, provisional | refused ([`OtherProvisional`]) | replaced, committed |
//! | another, committed   | a conflict           | a conflict           |
//!
//! So a node holds one value at a time; a committed value is never replaced; and a value
//! reaches a node only as provisional while that node holds no other value, so at most one
//! value of a key is ever held by `W` owners (two would share a node). Writers commit only
//! a value held by `W` owners, and readers and rounds copy only committed values: a
//! committed value is the one value of its key. A provisional value alone may be a write
//! that failed, and gives way.
//!
//! # What the metadata store holds
//!
//! Each record in the repository's local store, under [`urd_local::RECORD_PREFIX`], as a
//! server keeps it (the node is the one writer of its repositories' records); and beside it:
//!
//! - for a provisional record, the mark [`PROVISIONAL_PREFIX`] followed by its key, with an
//!   empty value;
//! - for a committed record, its entry in the index: [`RECORD_INDEX_PREFIX`], the leaf of
//!   its key ([`crate::digest::record_leaf`], 2 bytes, big-endian), the key; an empty value.
//!   An entry whose record is gone (its region dropped, its bubble removed) is skipped.
//!
//! # Why a crash at any point is safe
//!
//! A record, its mark or its entry, and the removal of a mark, are written in one
//! transaction: no record is committed without its entry, nor provisional without its mark.
//! The transactions of one call are durable one after the other, in the order of the
//! records. The index of the records a node held before it kept one is written whole, then
//! the key [`INDEXED_KEY`] that says so: a crash before leaves the key absent, and the next
//! opening builds it again, from the start: entries written twice are the same.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Bound;
use std::sync::{Mutex, MutexGuard, PoisonError};

use urd_env::Env;
use urd_local::Local;
use urd_meta::{Cond, Entry, KeyRange, MetaBackend, Outcome, Txn, Write};
use urd_store::{MAX_RECORDS_READ, SetOnce, StoreError};

use crate::digest;

/// What the marks of provisional records start with, then the record's key: short, so
/// that the longest key fits the metadata store's keys.
pub const PROVISIONAL_PREFIX: &[u8] = b"p/";

/// What the entries of the index of committed records start with: then the leaf (2 bytes,
/// big-endian) and the key.
pub const RECORD_INDEX_PREFIX: &[u8] = b"r/";

/// The key that says the index of committed records is whole.
pub const INDEXED_KEY: &[u8] = b"entropy/records-indexed";

/// The most records one transaction sets: each takes at most four conditions and writes.
const RECORDS_AT_ONCE: usize = 200;

/// The most bytes of keys and values one transaction sets.
const BYTES_AT_ONCE: usize = 3 << 20;

/// The most entries one scan reads.
const SCAN: usize = 1024;

/// A record a node holds: its value, and whether it is provisional.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    /// Its value.
    pub value: Vec<u8>,
    /// Whether it is provisional: set by a writer that may have failed.
    pub provisional: bool,
}

/// Why a provisional write of a record was refused: the node holds another value of it,
/// provisional. Not a conflict: that value may be a write that failed. Carried in
/// [`StoreError::Failed`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtherProvisional {
    /// The key of the record.
    pub key: Vec<u8>,
}

impl fmt::Display for OtherProvisional {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the record {:?} holds another value, provisional",
            String::from_utf8_lossy(&self.key)
        )
    }
}

impl std::error::Error for OtherProvisional {}

/// The key of the record a refusal of a provisional write names, if `error` is one
/// ([`OtherProvisional`]): the store did not fail.
pub fn other_provisional(error: &StoreError) -> Option<&[u8]> {
    match error {
        StoreError::Failed(cause) => cause
            .downcast_ref::<OtherProvisional>()
            .map(|other| other.key.as_slice()),
        _ => None,
    }
}

/// The provisional records of one repository, as the node knows them, and the lock its
/// writes of records take, one at a time.
#[derive(Default)]
pub(crate) struct RepoRecords {
    provisional: Mutex<BTreeSet<Vec<u8>>>,
    writing: tokio::sync::Mutex<()>,
}

impl RepoRecords {
    fn marks(&self) -> MutexGuard<'_, BTreeSet<Vec<u8>>> {
        self.provisional
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// The key of the mark of the provisional record `key`.
fn mark_key(key: &[u8]) -> Vec<u8> {
    [PROVISIONAL_PREFIX, key].concat()
}

/// The key of the entry of the committed record `key` in the index.
fn index_key(key: &[u8]) -> Vec<u8> {
    let leaf = digest::record_leaf(key).to_be_bytes();
    [RECORD_INDEX_PREFIX, &leaf, key].concat()
}

/// The key of the record `key` in the local store.
fn record_key(key: &[u8]) -> Vec<u8> {
    [urd_local::RECORD_PREFIX, key].concat()
}

/// Reads the marks of the provisional records of `local`, and builds the index if it is not
/// whole: for a repository as it opens, before any write.
pub(crate) async fn open<E: Env>(local: &Local<E>) -> Result<RepoRecords, StoreError> {
    let mut marks = BTreeSet::new();
    scan(local, PROVISIONAL_PREFIX, |key, _| {
        marks.insert(key[PROVISIONAL_PREFIX.len()..].to_vec());
    })
    .await?;
    let indexed = local.meta().get(INDEXED_KEY).await;
    if indexed.map_err(StoreError::failed)?.value.is_none() {
        build_index(local, &marks).await?;
    }
    Ok(RepoRecords {
        provisional: Mutex::new(marks),
        writing: tokio::sync::Mutex::new(()),
    })
}

/// Writes the entry of every committed record of `local`, then the key that says the index
/// is whole.
async fn build_index<E: Env>(
    local: &Local<E>,
    provisional: &BTreeSet<Vec<u8>>,
) -> Result<(), StoreError> {
    let mut writes = Vec::new();
    scan(local, urd_local::RECORD_PREFIX, |key, _| {
        let key = &key[urd_local::RECORD_PREFIX.len()..];
        if !provisional.contains(key) {
            writes.push(Write::Put(index_key(key), Vec::new()));
        }
    })
    .await?;
    for turn in writes.chunks(SCAN) {
        txn(local, Vec::new(), turn.to_vec()).await?;
    }
    let done = vec![Write::Put(INDEXED_KEY.to_vec(), vec![1])];
    txn(local, Vec::new(), done).await
}

/// Calls `each` with every key of `local` that starts with `prefix`, and its entry, in the
/// order of the keys.
async fn scan<E: Env>(
    local: &Local<E>,
    prefix: &[u8],
    mut each: impl FnMut(&[u8], &Entry),
) -> Result<(), StoreError> {
    let mut range = KeyRange::prefix(prefix);
    loop {
        let found = local.meta().scan(range.clone(), SCAN).await;
        let found = found.map_err(StoreError::failed)?.value;
        let Some((last, _)) = found.last() else {
            return Ok(());
        };
        for (key, entry) in &found {
            each(key, entry);
        }
        range = KeyRange::new(Bound::Excluded(last.clone()), range.end);
    }
}

/// Commits `writes` under `conditions` in `local`, durably.
async fn txn<E: Env>(
    local: &Local<E>,
    conditions: Vec<Cond>,
    writes: Vec<Write>,
) -> Result<(), StoreError> {
    let outcome = local.meta().txn(Txn::new(conditions, writes)).await;
    match outcome.map_err(StoreError::failed)? {
        Outcome::Committed { .. } => Ok(()),
        Outcome::Conflict { .. } => Err(StoreError::failed(
            "the records changed under a write that holds their lock",
        )),
    }
}

/// What a write of records did.
#[derive(Debug, Default)]
pub(crate) struct Wrote {
    /// What was done of each record, in order, up to the first refused or failed.
    pub(crate) answers: Vec<SetOnce>,
    /// The first refusal or failure, if any: the records after it were not written.
    pub(crate) error: Option<StoreError>,
    /// The keys of the records the write committed: stored or replaced committed, or made
    /// committed.
    pub(crate) committed: Vec<Vec<u8>>,
}

/// Sets `records` in `local`, whose provisional records `held` knows, in their order,
/// provisional if `provisional` asks, else committed, as the rules of the [module
/// documentation](self) say. One write at a time in a repository.
pub(crate) async fn write<E: Env>(
    local: &Local<E>,
    held: &RepoRecords,
    records: Vec<(Vec<u8>, Vec<u8>)>,
    provisional: bool,
) -> Wrote {
    let mut wrote = Wrote::default();
    if let Err(error) = urd_store::check_records(&records) {
        wrote.error = Some(error);
        return wrote;
    }
    let _one = held.writing.lock().await;
    let mut records = records.into_iter().peekable();
    while records.peek().is_some() && wrote.error.is_none() {
        let mut turn = Vec::new();
        let (mut keys, mut bytes) = (BTreeSet::new(), 0);
        // A key given twice goes to the next transaction, which reads it set.
        while let Some((key, value)) = records.next_if(|(key, value)| {
            turn.is_empty()
                || (turn.len() < RECORDS_AT_ONCE
                    && bytes + key.len() + value.len() <= BYTES_AT_ONCE
                    && !keys.contains(key))
        }) {
            bytes += key.len() + value.len();
            keys.insert(key.clone());
            turn.push((key, value));
        }
        if let Err(error) = write_turn(local, held, &turn, provisional, &mut wrote).await {
            wrote.error = Some(error);
        }
    }
    wrote
}

/// What one transaction of a write does: its conditions and writes, the marks it puts and
/// takes away, the answers and the keys it commits, and the refusal it stops at.
#[derive(Default)]
struct Turn {
    conditions: Vec<Cond>,
    writes: Vec<Write>,
    marked: Vec<Vec<u8>>,
    unmarked: Vec<Vec<u8>>,
    answers: Vec<SetOnce>,
    committed: Vec<Vec<u8>>,
    refused: Option<StoreError>,
}

/// Writes `records`, those of one transaction, as [`write`] says, up to the first refused.
async fn write_turn<E: Env>(
    local: &Local<E>,
    held: &RepoRecords,
    records: &[(Vec<u8>, Vec<u8>)],
    provisional: bool,
    wrote: &mut Wrote,
) -> Result<(), StoreError> {
    let keys: Vec<Vec<u8>> = records.iter().map(|(key, _)| record_key(key)).collect();
    let now = local.meta().get_many(keys).await;
    let now = now.map_err(StoreError::failed)?.value;
    let mut turn = Turn::default();
    {
        let marks = held.marks();
        for ((key, value), entry) in records.iter().zip(&now) {
            let was = entry.as_ref().map(|entry| (entry, marks.contains(key)));
            if !step(key, value, was, provisional, &mut turn) {
                break;
            }
        }
    }
    if !turn.writes.is_empty() {
        txn(local, turn.conditions, turn.writes).await?;
        let mut marks = held.marks();
        marks.extend(turn.marked);
        for key in &turn.unmarked {
            marks.remove(key);
        }
    }
    wrote.answers.extend(turn.answers);
    wrote.committed.extend(turn.committed);
    wrote.error = turn.refused;
    Ok(())
}

/// Adds to `turn` what the record `key` takes, asked `value` and holding `was` (its entry,
/// and whether it is provisional), for a write provisional if `provisional`: whether the
/// write goes on past it.
fn step(
    key: &[u8],
    value: &[u8],
    was: Option<(&Entry, bool)>,
    provisional: bool,
    turn: &mut Turn,
) -> bool {
    let stored = record_key(key);
    let index = Write::Put(index_key(key), Vec::new());
    match was {
        None => {
            turn.conditions.push(Cond::Absent(stored.clone()));
            turn.writes.push(Write::Put(stored, value.to_vec()));
            if provisional {
                turn.writes.push(Write::Put(mark_key(key), Vec::new()));
                // An entry left by a record since gone, as its region was dropped.
                turn.writes.push(Write::Delete(index_key(key)));
                turn.marked.push(key.to_vec());
            } else {
                turn.writes.push(index);
                turn.committed.push(key.to_vec());
            }
            turn.answers.push(SetOnce::Stored);
        }
        Some((entry, was_provisional)) if entry.value == value => {
            if was_provisional && !provisional {
                turn.conditions.push(Cond::VersionEq(stored, entry.version));
                turn.writes.push(Write::Delete(mark_key(key)));
                turn.writes.push(index);
                turn.unmarked.push(key.to_vec());
                turn.committed.push(key.to_vec());
            }
            turn.answers.push(SetOnce::Same);
        }
        Some((entry, true)) if !provisional => {
            turn.conditions
                .push(Cond::VersionEq(stored.clone(), entry.version));
            turn.writes.push(Write::Put(stored, value.to_vec()));
            turn.writes.push(Write::Delete(mark_key(key)));
            turn.writes.push(index);
            turn.unmarked.push(key.to_vec());
            turn.committed.push(key.to_vec());
            turn.answers.push(SetOnce::Stored);
        }
        Some((_, true)) => {
            let refusal = OtherProvisional { key: key.to_vec() };
            turn.refused = Some(StoreError::failed(refusal));
            return false;
        }
        Some((entry, false)) => {
            turn.refused = Some(StoreError::RecordConflict {
                key: key.to_vec(),
                existing: entry.value.clone(),
            });
            return false;
        }
    }
    true
}

/// The records of `keys` in `local`, each with whether it is provisional, as `held` knows:
/// for each [`MAX_RECORDS_READ`] keys.
pub(crate) async fn read<E: Env>(
    local: &Local<E>,
    held: &RepoRecords,
    keys: &[Vec<u8>],
) -> Result<Vec<Option<Held>>, StoreError> {
    let mut out = Vec::with_capacity(keys.len());
    for chunk in keys.chunks(MAX_RECORDS_READ) {
        let values = urd_store::ObjectBackend::records(local, chunk).await?;
        let marks = held.marks();
        out.extend(chunk.iter().zip(values).map(|(key, value)| {
            value.map(|value| Held {
                value,
                provisional: marks.contains(key),
            })
        }));
    }
    Ok(out)
}

/// Records by leaf: for each leaf, its records, keys and values, in the order of the keys.
pub(crate) type Leaves = BTreeMap<u16, Vec<(Vec<u8>, Vec<u8>)>>;

/// The committed records of `local` in the leaves of `leaves`, ranges of neighbours, as
/// `held` knows them: for each leaf that holds any, its keys and values, in the order of
/// the keys.
pub(crate) async fn in_leaves<E: Env>(
    local: &Local<E>,
    held: &RepoRecords,
    leaves: &[(u16, u16)],
) -> Result<Leaves, StoreError> {
    let mut keys = Vec::new();
    for &(first, last) in leaves {
        let start = [RECORD_INDEX_PREFIX, &first.to_be_bytes()].concat();
        let end = match last.checked_add(1) {
            Some(next) => Bound::Excluded([RECORD_INDEX_PREFIX, &next.to_be_bytes()].concat()),
            None => KeyRange::prefix(RECORD_INDEX_PREFIX).end,
        };
        let mut range = KeyRange::new(Bound::Included(start), end);
        loop {
            let found = local.meta().scan(range.clone(), SCAN).await;
            let found = found.map_err(StoreError::failed)?.value;
            let Some((last_key, _)) = found.last() else {
                break;
            };
            let entries = found.iter().filter_map(|(key, _)| read_entry(key));
            keys.extend(entries.map(|(leaf, key)| (leaf, key.to_vec())));
            range = KeyRange::new(Bound::Excluded(last_key.clone()), range.end);
        }
    }
    let asked: Vec<Vec<u8>> = keys.iter().map(|(_, key)| key.clone()).collect();
    let records = read(local, held, &asked).await?;
    let mut found = Leaves::new();
    for ((leaf, key), record) in keys.into_iter().zip(records) {
        if let Some(Held {
            value,
            provisional: false,
        }) = record
        {
            found.entry(leaf).or_default().push((key, value));
        }
    }
    Ok(found)
}

/// The leaf and the record's key an entry of the index names.
fn read_entry(key: &[u8]) -> Option<(u16, &[u8])> {
    let rest = key.strip_prefix(RECORD_INDEX_PREFIX)?;
    let (leaf, record) = rest.split_at_checked(2)?;
    Some((u16::from_be_bytes(leaf.try_into().ok()?), record))
}
