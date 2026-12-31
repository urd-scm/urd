//! The sources of an import, each declared once with the hash of its configuration, and the
//! map of each: from an id the source gives a commit to the changeset it became, set once.
//!
//! Two writes of one map could each read an entry absent and write it with two changesets.
//! A condition on each entry would hold them apart, but two operations an entry (the
//! condition and the write) leave a transaction of the metadata store room for 512 entries
//! only. So the declaration of the source keeps them apart: each write of entries reads it
//! first, then the entries, and puts it again, unchanged, on the condition of the version
//! it read. A write between the two reads changes that version: the later write finds its
//! condition broken, reads again, and finds the entries the other wrote.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use urd_env::Env;
use urd_meta::{Cond, KeyRange, MetaBackend, MetaError, Outcome, Txn, Write};
use urd_store::ObjectBackend;
use urd_types::Hash;
use urd_types::id::ChangesetId;

use crate::engine::{Engine, Known, check_ids};
use crate::join::join_all;
use crate::refs::contradiction;
use crate::state::{
    decode_declaration, decode_mapped, encode_declaration, encode_mapped, map_key, map_prefix,
    source_key,
};
use crate::{
    Damage, Error, FoundMapped, MAX_ENTRIES, MAX_MATCHES, Refusal, SourceId, SourceIdPrefix,
    SourceName,
};

/// The hash of the configuration `source` was declared with, if it was: one read.
pub(crate) async fn declaration<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    source: &SourceName,
) -> Result<Option<Hash>, Error> {
    let key = source_key(source);
    let read = engine.meta.get(&key).await.map_err(Error::meta)?;
    Ok(read
        .value
        .map(|entry| decode_declaration(&key, &entry.value))
        .transpose()?)
}

/// Declares `source` with the hash of its configuration `config`, unless it is declared
/// with it. See [`RepoApi::declare_source`](crate::RepoApi::declare_source).
pub(crate) async fn declare<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    source: &SourceName,
    config: Hash,
) -> Result<(), Error> {
    let key = source_key(source);
    let declared = |recorded: Hash| {
        if recorded == config {
            Ok(())
        } else {
            Err(Error::Refused(Refusal::SourceDeclared {
                source: source.clone(),
                recorded,
            }))
        }
    };
    if let Some(recorded) = declaration(engine, source).await? {
        return declared(recorded);
    }
    let txn = Txn::new(
        vec![Cond::Absent(key.clone())],
        vec![Write::Put(key.clone(), encode_declaration(config))],
    );
    match engine.meta.txn(txn).await.map_err(Error::meta)? {
        Outcome::Committed { .. } => Ok(()),
        // Declared by another call since it was read: read it. A declaration is never
        // removed.
        Outcome::Conflict { .. } => match declaration(engine, source).await? {
            Some(recorded) => declared(recorded),
            None => Err(contradiction(&key)),
        },
    }
}

/// The most times a write of a map reads the map again, after other writes of it came
/// between its reads and its transaction: past it, the store is busy.
const ROUNDS: usize = 16;

/// The changesets the ids `ids` of `source` became, in their order. See
/// [`RepoApi::mapped_ids`](crate::RepoApi::mapped_ids).
pub(crate) async fn mapped_ids<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    source: &SourceName,
    ids: &[SourceId],
) -> Result<Vec<Option<ChangesetId>>, Error> {
    check_ids(ids.len())?;
    let reads = join_all(ids.iter().map(|id| entry(engine, source, id))).await;
    reads.into_iter().collect()
}

/// The changeset the id `id` of `source` became, if it is mapped.
async fn entry<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    source: &SourceName,
    id: &SourceId,
) -> Result<Option<ChangesetId>, Error> {
    let key = map_key(source, id);
    let read = engine.meta.get(&key).await.map_err(Error::meta)?;
    Ok(read
        .value
        .map(|found| decode_mapped(&key, &found.value))
        .transpose()?)
}

/// The entries of the map of `source` whose ids start with `prefix`: one scan of the keys
/// the prefix names. See [`RepoApi::find_mapped_ids`](crate::RepoApi::find_mapped_ids).
pub(crate) async fn find_mapped_ids<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    source: &SourceName,
    prefix: &SourceIdPrefix,
) -> Result<FoundMapped, Error> {
    let base = map_prefix(source);
    let read = engine
        .meta
        .scan(prefix_range(&base, prefix), MAX_MATCHES + 1)
        .await
        .map_err(Error::meta)?;
    let mut found = Vec::with_capacity(read.value.len());
    for (key, entry) in read.value {
        let changeset = decode_mapped(&key, &entry.value)?;
        let id = key
            .strip_prefix(base.as_slice())
            .and_then(|bytes| SourceId::new(bytes).ok());
        match id {
            Some(id) => found.push((id, changeset)),
            None => return Err(Error::damaged(Damage::MapKey { key })),
        }
    }
    Ok(match found.len() {
        0 => FoundMapped::None,
        1 => {
            let (id, changeset) = found.swap_remove(0);
            FoundMapped::One(id, changeset)
        }
        n => {
            found.truncate(MAX_MATCHES);
            FoundMapped::Several {
                first: found,
                more: n > MAX_MATCHES,
            }
        }
    })
}

/// The keys of the map whose prefix is `base` that hold the ids `prefix` names: those that
/// start with its whole bytes, and when its last digit is alone in its byte, whose next
/// byte has that digit in its high half. The ids of the map lie after `base` in the order
/// of their bytes, so they are one range, which ends before the keys of any other source:
/// `base` ends with `/`, which no name of a source holds.
fn prefix_range(base: &[u8], prefix: &SourceIdPrefix) -> KeyRange {
    let (whole, last) = prefix.parts();
    let start = [base, whole].concat();
    match last {
        None => KeyRange::prefix(&start),
        Some(high) => {
            // From the next byte `h0` to the last key that starts with `hf`.
            let first = [&start[..], &[high]].concat();
            let end = KeyRange::prefix(&[&start[..], &[high | 0x0f]].concat()).end;
            KeyRange::new(Bound::Included(first), end)
        }
    }
}

/// Writes the entries `entries` of the map of `source`, those not there yet. See
/// [`RepoApi::map_ids`](crate::RepoApi::map_ids).
pub(crate) async fn map_ids<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    source: &SourceName,
    entries: Vec<(SourceId, ChangesetId)>,
) -> Result<(), Error> {
    if entries.len() > MAX_ENTRIES {
        return Err(Error::Refused(Refusal::TooManyItems {
            count: entries.len(),
            max: MAX_ENTRIES,
        }));
    }
    let key = source_key(source);
    // Whether each changeset is known, looked up once: what is known stays known.
    let mut known: BTreeMap<ChangesetId, Known> = BTreeMap::new();
    for _ in 0..ROUNDS {
        // The declaration, and the version of the map: read before the entries.
        let read = engine.meta.get(&key).await.map_err(Error::meta)?;
        let Some(declared) = read.value else {
            return Err(Error::Refused(Refusal::Undeclared {
                source: source.clone(),
            }));
        };
        decode_declaration(&key, &declared.value)?;
        let ids: BTreeSet<&SourceId> = entries.iter().map(|(id, _)| id).collect();
        let reads = join_all(ids.iter().map(|id| entry(engine, source, id))).await;
        let mut mapped = BTreeMap::new();
        for (id, read) in ids.into_iter().zip(reads) {
            if let Some(changeset) = read? {
                mapped.insert(id, changeset);
            }
        }
        let unseen: BTreeSet<ChangesetId> = entries
            .iter()
            .filter(|(id, changeset)| !mapped.contains_key(id) && !known.contains_key(changeset))
            .map(|(_, changeset)| *changeset)
            .collect();
        // A map names only what the permanent store holds, as a ref does.
        let permanent = engine.in_bubble(None);
        let found = join_all(unseen.iter().map(|&id| permanent.known(id))).await;
        let mut unindexed = Vec::new();
        for (id, found) in unseen.into_iter().zip(found) {
            let found = found?;
            if found == Known::Unindexed {
                unindexed.push(id);
            }
            known.insert(id, found);
        }
        // A changeset an entry names has its index entry, as one a head names; one stored
        // without it that the regions now refuse is not known.
        if !unindexed.is_empty() {
            let passed = permanent.index(&unindexed).await?;
            for (id, passed) in unindexed.into_iter().zip(passed) {
                known.insert(id, if passed { Known::Indexed } else { Known::No });
            }
        }

        // Each entry in order: one mapped already, by the map or earlier in the call, must
        // name the same changeset; a new one, a known changeset.
        let mut new: BTreeMap<&SourceId, ChangesetId> = BTreeMap::new();
        for (index, (id, changeset)) in entries.iter().enumerate() {
            if let Some(&was) = mapped.get(id).or_else(|| new.get(id)) {
                if was != *changeset {
                    return Err(Error::Refused(Refusal::MapConflict {
                        index,
                        id: id.clone(),
                        mapped: was,
                        given: *changeset,
                    }));
                }
                continue;
            }
            if known.get(changeset) == Some(&Known::No) && !planted!(engine, EntryBeforeChangeset) {
                return Err(Error::Refused(Refusal::MapUnknown {
                    index,
                    id: id.clone(),
                    changeset: *changeset,
                }));
            }
            new.insert(id, *changeset);
        }
        if new.is_empty() {
            return Ok(());
        }
        let mut writes = vec![Write::Put(key.clone(), declared.value)];
        writes.extend(
            new.iter()
                .map(|(id, changeset)| Write::Put(map_key(source, id), encode_mapped(*changeset))),
        );
        let txn = Txn::new(vec![Cond::VersionEq(key.clone(), declared.version)], writes);
        match engine.meta.txn(txn).await.map_err(Error::meta)? {
            Outcome::Committed { .. } => return Ok(()),
            // Another write of the map came between: read again what it wrote.
            Outcome::Conflict { .. } => {}
        }
    }
    // Every round, another write of the map won: the call is worth sending again.
    Err(Error::meta(MetaError::Internal(format!(
        "the map of {source} was written by others {ROUNDS} times while this write read it"
    ))))
}

/// What a repository holds of its imports, read whole: for a copy of it elsewhere, which
/// declares the same sources and writes the same maps.
impl<E: Env, O: ObjectBackend, M: MetaBackend> Engine<E, O, M> {
    /// The sources declared, in the order of names, each with the hash of the configuration
    /// it was declared with.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if the store fails; [`Error::Damaged`] if a declaration does not
    /// read.
    pub async fn sources(&self) -> Result<Vec<(SourceName, Hash)>, Error> {
        let all = KeyRange::prefix(crate::state::SOURCE_PREFIX);
        let mut range = all.clone();
        let mut sources = Vec::new();
        loop {
            let read = self
                .meta
                .scan(range.clone(), MAX_ENTRIES)
                .await
                .map_err(Error::meta)?;
            let full = read.value.len() == MAX_ENTRIES;
            let mut last = None;
            for (key, entry) in read.value {
                let config = decode_declaration(&key, &entry.value)?;
                let name = key
                    .strip_prefix(crate::state::SOURCE_PREFIX)
                    .and_then(|bytes| std::str::from_utf8(bytes).ok())
                    .and_then(|name| SourceName::new(name).ok());
                match name {
                    Some(name) => sources.push((name, config)),
                    None => return Err(Error::damaged(Damage::MapKey { key })),
                }
                last = Some(key);
            }
            match last {
                Some(last) if full => range = all.after(&last),
                _ => return Ok(sources),
            }
        }
    }

    /// The entries of the map of `source` whose ids come after `after` (from the first if
    /// `None`), in the order of the ids' bytes: at most `limit`, and at most
    /// [`MAX_ENTRIES`]; and whether more follow the last.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] if the store fails; [`Error::Damaged`] if an entry does not read.
    pub async fn map_page(
        &self,
        source: &SourceName,
        after: Option<&SourceId>,
        limit: usize,
    ) -> Result<(Vec<(SourceId, ChangesetId)>, bool), Error> {
        let limit = limit.clamp(1, MAX_ENTRIES);
        let base = map_prefix(source);
        let all = KeyRange::prefix(&base);
        let range = match after {
            Some(id) => all.after(&map_key(source, id)),
            None => all,
        };
        let read = self
            .meta
            .scan(range, limit + 1)
            .await
            .map_err(Error::meta)?;
        let more = read.value.len() > limit;
        let mut entries = Vec::with_capacity(read.value.len().min(limit));
        for (key, entry) in read.value.into_iter().take(limit) {
            let changeset = decode_mapped(&key, &entry.value)?;
            let id = key
                .strip_prefix(base.as_slice())
                .and_then(|bytes| SourceId::new(bytes).ok());
            match id {
                Some(id) => entries.push((id, changeset)),
                None => return Err(Error::damaged(Damage::MapKey { key })),
            }
        }
        Ok((entries, more))
    }
}
