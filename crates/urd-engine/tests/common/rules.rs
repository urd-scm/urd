//! The rules of the state that hold after any crash or any error, read from outside the
//! engine, straight from its stores.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use urd_derive::{
    ALIAS_PREFIX, ContentError, ContentInfo, DeriveError, GraphRecord, INFO_PREFIX, RootTree,
    alias_key, content_info, decode_alias, derived, info_key,
};
use urd_engine::Oid;
use urd_engine::state::{
    Cause, FORMAT, FORMAT_KEY, INDEX_PREFIX, LOG_PREFIX, Move, WORKSPACE_PREFIX, decode_head,
};
use urd_meta::{APPEND_SUFFIX_LEN, KeyRange, MetaBackend, MetaError};
use urd_store::{ObjectBackend, ObjectBackendExt, StoreError};
use urd_types::Hash;
use urd_types::changeset::Changeset;
use urd_types::id::{ChangesetId, ContentId};
use urd_types::shard::FetchError;

use super::files::{Files, walk};

/// Why the rules could not be checked, or what breaks them.
#[derive(Debug)]
pub enum Problem {
    /// A rule is broken.
    Broken(String),
    /// The store of objects failed while it was read.
    Objects(StoreError),
    /// The metadata store failed while it was read.
    Meta(MetaError),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Broken(what) => f.write_str(what),
            Self::Objects(error) => write!(f, "the store of objects failed: {error}"),
            Self::Meta(error) => write!(f, "the metadata store failed: {error}"),
        }
    }
}

fn broken(what: impl Into<String>) -> Problem {
    Problem::Broken(what.into())
}

impl From<FetchError<StoreError>> for Problem {
    fn from(error: FetchError<StoreError>) -> Self {
        match error {
            FetchError::Fetch(error) => Self::Objects(error),
            FetchError::Read(error) => broken(error.to_string()),
        }
    }
}

impl From<DeriveError> for Problem {
    fn from(error: DeriveError) -> Self {
        match error {
            DeriveError::Store(error) => Self::Objects(error),
            error => broken(error.to_string()),
        }
    }
}

/// The state of the engine, as read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// Each workspace by name: its head and its version.
    pub workspaces: BTreeMap<String, (Option<ChangesetId>, u64)>,
    /// The log of each workspace by name: the revision of each entry, and the entry.
    pub logs: BTreeMap<String, Vec<(u64, Move)>>,
    /// The changesets of the index.
    pub index: BTreeSet<ChangesetId>,
}

/// What a store of objects may keep in the metadata store, besides the engine: its records,
/// and the index of its objects.
const OTHERS: &[&[u8]] = &[b"once/", urd_local::OBJECT_INDEX_PREFIX];

fn id(bytes: &[u8]) -> Option<ChangesetId> {
    let bytes: [u8; 32] = bytes.try_into().ok()?;
    Some(ChangesetId::from_hash(Hash::from_bytes(bytes)))
}

fn text(bytes: &[u8]) -> Result<String, Problem> {
    String::from_utf8(bytes.to_vec()).map_err(|_| broken(bytes.escape_ascii().to_string()))
}

/// Reads the state in `meta`: every value must decode, every key be the engine's (or a
/// store's of objects), and each entry of a log be at the revision of its version.
pub async fn read_state<M: MetaBackend>(meta: &M) -> Result<State, Problem> {
    let all = meta
        .scan(KeyRange::all(), usize::MAX)
        .await
        .map_err(Problem::Meta)?
        .value;
    let mut state = State::default();
    let mut format = false;
    for (key, entry) in all {
        let shown = key.escape_ascii().to_string();
        if key == FORMAT_KEY {
            if entry.value != FORMAT {
                return Err(broken(format!("format {:?}", entry.value)));
            }
            format = true;
        } else if let Some(name) = key.strip_prefix(WORKSPACE_PREFIX) {
            let head = decode_head(&key, &entry.value).map_err(|e| broken(e.to_string()))?;
            state.workspaces.insert(text(name)?, (head, entry.version));
        } else if let Some(rest) = key.strip_prefix(LOG_PREFIX) {
            let split = rest
                .len()
                .checked_sub(APPEND_SUFFIX_LEN + 1)
                .ok_or_else(|| broken(format!("{shown}: a log key too short")))?;
            let (name, suffix) = rest.split_at(split);
            let (slash, revision) = suffix.split_at(1);
            if slash != b"/" {
                return Err(broken(format!("{shown}: not a log key")));
            }
            let revision = u64::from_be_bytes(revision.try_into().unwrap());
            if revision != entry.version {
                return Err(broken(format!(
                    "{shown}: appended at {revision}, of version {}",
                    entry.version
                )));
            }
            let moved = Move::decode(&key, &entry.value).map_err(|e| broken(e.to_string()))?;
            state
                .logs
                .entry(text(name)?)
                .or_default()
                .push((revision, moved));
        } else if let Some(rest) = key.strip_prefix(INDEX_PREFIX) {
            let id = id(rest).ok_or_else(|| broken(format!("{shown}: not an id")))?;
            if !entry.value.is_empty() {
                return Err(broken(format!("{shown}: a value in the index")));
            }
            state.index.insert(id);
        } else if !OTHERS.iter().any(|prefix| key.starts_with(prefix)) {
            return Err(broken(format!("{shown}: a key of no one")));
        }
    }
    if !format {
        return Err(broken("no format"));
    }
    Ok(state)
}

/// Checks the logs of `state`: each a chain that starts with no head and ends at its
/// workspace's head, whose last entry was written by the transaction that wrote the head.
/// Gives every changeset a head or a log names.
pub fn check_logs(state: &State) -> Result<BTreeSet<ChangesetId>, String> {
    let mut named = BTreeSet::new();
    for (name, (head, version)) in &state.workspaces {
        let log = state
            .logs
            .get(name)
            .ok_or_else(|| format!("workspace {name} has no log"))?;
        let mut at = None;
        for (revision, moved) in log {
            if moved.before != at {
                return Err(format!(
                    "the log of {name} breaks at {revision}: from {:?}, after {at:?}",
                    moved.before
                ));
            }
            if moved.cause == Cause::Made && name != "default" {
                return Err(format!("workspace {name} made as the first"));
            }
            at = moved.after;
            named.extend(moved.after);
        }
        if at != *head {
            return Err(format!(
                "the log of {name} ends at {at:?}, its head is {head:?}"
            ));
        }
        let last = log.last().map(|(revision, _)| *revision);
        if last != Some(*version) {
            return Err(format!(
                "the head of {name} is of version {version}, its last move of {last:?}"
            ));
        }
        named.extend(*head);
    }
    if let Some(name) = state
        .logs
        .keys()
        .find(|n| !state.workspaces.contains_key(*n))
    {
        return Err(format!("a log of {name}, which is no workspace"));
    }
    Ok(named)
}

/// Whether changeset `id` is known: stored, with its tree and its graph record.
pub async fn is_known<O: ObjectBackend>(objects: &O, id: ChangesetId) -> Result<bool, Problem> {
    let stored = objects.has(id.hash()).await.map_err(Problem::Objects)?;
    let tree = derived::<RootTree, O>(objects, id).await?;
    let graph = derived::<GraphRecord, O>(objects, id).await?;
    Ok(stored && tree.is_some() && graph.is_some())
}

/// Checks that each of `reached`, and each of their ancestors, is known and indexed in
/// `state`; and that each changeset of the index is known. A changeset of `files` must have
/// a tree that holds them, read whole. Those in `verified` passed once and are not read
/// again: what is known stays known; the others that pass are added to it.
pub async fn check_known<O: ObjectBackend>(
    objects: &O,
    state: &State,
    reached: impl IntoIterator<Item = ChangesetId>,
    files: &BTreeMap<ChangesetId, Files>,
    verified: &mut BTreeSet<ChangesetId>,
) -> Result<(), Problem> {
    let mut next: Vec<_> = reached.into_iter().collect();
    let mut seen = BTreeSet::new();
    while let Some(id) = next.pop() {
        if !seen.insert(id) {
            continue;
        }
        if !state.index.contains(&id) {
            return Err(broken(format!("{id} is reached and not indexed")));
        }
        if verified.contains(&id) {
            continue;
        }
        verify(objects, id, files).await?;
        let changeset = objects
            .get_object::<Changeset>(id)
            .await
            .map_err(Problem::Objects)?
            .ok_or_else(|| broken(format!("{id} is not stored")))?;
        next.extend(changeset.parents);
        verified.insert(id);
    }
    for &id in &state.index {
        if !verified.contains(&id) {
            verify(objects, id, files).await?;
            verified.insert(id);
        }
    }
    Ok(())
}

/// Checks that `id` is known, and that its tree holds `files[id]`, if given.
async fn verify<O: ObjectBackend>(
    objects: &O,
    id: ChangesetId,
    files: &BTreeMap<ChangesetId, Files>,
) -> Result<(), Problem> {
    if !is_known(objects, id).await? {
        return Err(broken(format!("{id} is named and not known")));
    }
    if let Some(expected) = files.get(&id) {
        let Some(RootTree(tree)) = derived::<RootTree, O>(objects, id).await? else {
            return Err(broken(format!("{id} has no tree")));
        };
        let found = walk(objects, tree).await?;
        if found != *expected {
            return Err(broken(format!(
                "the tree of {id} holds {} files, not the {} it was made with",
                found.len(),
                expected.len()
            )));
        }
    }
    Ok(())
}

/// The records of contents, as read: each info by its content, each alias by its git id,
/// with the bytes of its value.
#[derive(Clone, Debug, Default)]
pub struct ContentRecords {
    pub infos: Vec<(ContentId, Vec<u8>)>,
    pub aliases: Vec<(Oid, Vec<u8>)>,
}

/// Where a store of `urd-local` keeps its records in the metadata store.
const RECORDS: &[u8] = b"once/";

/// Every record of contents that a store of `urd-local` keeps in `meta`, under `once/`.
pub async fn content_records_in<M: MetaBackend>(meta: &M) -> Result<ContentRecords, Problem> {
    let scan = |prefix: &[u8]| {
        let prefix = [RECORDS, prefix].concat();
        async move {
            let read = meta
                .scan(KeyRange::prefix(&prefix), usize::MAX)
                .await
                .map_err(Problem::Meta)?;
            Ok::<_, Problem>(
                read.value
                    .into_iter()
                    .map(|(key, entry)| (key[prefix.len()..].to_vec(), entry.value))
                    .collect::<Vec<_>>(),
            )
        }
    };
    let mut records = ContentRecords::default();
    for (rest, value) in scan(INFO_PREFIX).await? {
        let content = id(&rest).ok_or_else(|| broken(format!("an info of {rest:?}")))?;
        records
            .infos
            .push((ContentId::from_hash(content.hash()), value));
    }
    for (rest, value) in scan(ALIAS_PREFIX).await? {
        let sha1: [u8; 20] = rest
            .as_slice()
            .try_into()
            .map_err(|_| broken(format!("an alias of {rest:?}")))?;
        records.aliases.push((Oid::from_sha1(sha1), value));
    }
    Ok(records)
}

/// The records of contents that `objects` holds for the contents `contents`: all it can
/// hold for them, for a store that can't list its records.
pub async fn content_records_of<O: ObjectBackend>(
    objects: &O,
    contents: impl IntoIterator<Item = Vec<u8>>,
) -> Result<ContentRecords, Problem> {
    let mut records = ContentRecords::default();
    for bytes in contents {
        let (content, info) = ContentInfo::of(&bytes);
        let found = objects
            .record(&info_key(content))
            .await
            .map_err(Problem::Objects)?;
        records.infos.extend(found.map(|value| (content, value)));
        if let Some(blob) = info.git {
            let found = objects
                .record(&alias_key(blob))
                .await
                .map_err(Problem::Objects)?;
            records.aliases.extend(found.map(|value| (blob, value)));
        }
    }
    Ok(records)
}

/// Checks the two rules of the records of contents, read straight from `objects`: every info
/// names a stored content and says the truth about it, its size and its git id recomputed
/// from the bytes stored; every alias names a content whose info holds its git id. The
/// infos of `verified` passed once, and are not read again: a content and its info never
/// change; the others that pass are added to it.
pub async fn check_contents<O: ObjectBackend>(
    objects: &O,
    records: &ContentRecords,
    verified: &mut BTreeSet<ContentId>,
) -> Result<(), Problem> {
    for (content, value) in &records.infos {
        if verified.contains(content) {
            continue;
        }
        let info = ContentInfo::decode(&info_key(*content), value)
            .map_err(|error| broken(error.to_string()))?;
        let Some(bytes) = objects
            .get_content(*content)
            .await
            .map_err(Problem::Objects)?
        else {
            return Err(broken(format!(
                "the info of {content} names a content not stored"
            )));
        };
        let (found, actual) = ContentInfo::of(&bytes);
        if found != *content || info != actual {
            return Err(broken(format!(
                "the info of {content} says {info:?}, its bytes {actual:?}"
            )));
        }
        verified.insert(*content);
    }
    for (blob, value) in &records.aliases {
        let named = decode_alias(&alias_key(*blob), value).map_err(|e| broken(e.to_string()))?;
        let info = content_info(objects, named).await.map_err(|e| match e {
            ContentError::Store(error) => Problem::Objects(error),
            error => broken(error.to_string()),
        })?;
        if info.and_then(|info| info.git) != Some(*blob) {
            return Err(broken(format!(
                "the alias of {blob} names {named}, whose info is {info:?}"
            )));
        }
    }
    Ok(())
}

/// Checks every rule of the state of `meta` over `objects`, and gives the state.
pub async fn check_rules<O: ObjectBackend, M: MetaBackend>(
    objects: &O,
    meta: &M,
) -> Result<State, String> {
    let state = read_state(meta).await.map_err(|e| e.to_string())?;
    let named = check_logs(&state)?;
    check_known(
        objects,
        &state,
        named,
        &BTreeMap::new(),
        &mut BTreeSet::new(),
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(state)
}
