//! The rules of the state that hold after any crash or any error, read from outside the
//! engine, straight from its stores.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use urd_derive::{
    ALIAS_PREFIX, ContentError, ContentInfo, DeriveError, GraphRecord, INFO_PREFIX, RootTree,
    StoredRecords, alias_key, content_info, decode_alias, derived, info_key,
};
use urd_engine::state::{
    Cause, FORMAT, FORMAT_KEY, INDEX_PREFIX, KNOWN_COUNT_PREFIX, KNOWN_KEY, KNOWN_ORDER_PREFIX,
    KNOWN_PREFIX, KnownCount, KnownOrder, KnownResolution, LAND_CONFLICTS_PREFIX, LANDED_PREFIX,
    LOG_PREFIX, MAP_PREFIX, Move, NAME_END, OWNER_PREFIX, REF_DIR_PREFIX, REF_LOG_PREFIX,
    REF_PREFIX, RefCause, RefLogEntry, RefusedFile, SOURCE_PREFIX, TAG_DIR_PREFIX, TAG_PREFIX,
    VERSIONS_PREFIX, VersionsEntry, WORKSPACE_PREFIX, decode_declaration, decode_known_count,
    decode_land_conflicts, decode_landed, decode_mapped, decode_ref, decode_tag, decode_workspace,
};
use urd_engine::state::{
    DROPPED_PREFIX, DroppedWorkspace, EXPIRY_PREFIX, TRASH_PREFIX, decode_dropped,
    decode_expiry_key, decode_index, decode_trash_key,
};
use urd_engine::{Moves, Oid, RefName, RefRules, Tag};
use urd_meta::{APPEND_SUFFIX_LEN, Entry, KeyRange, MetaBackend, MetaError};
use urd_store::{BubbleId, Namespace, ObjectBackend, ObjectBackendExt, StoreError};
use urd_types::Hash;
use urd_types::changeset::Changeset;
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::object::Object as _;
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
    /// The owner of each workspace that has one, by name.
    pub owners: BTreeMap<String, String>,
    /// The notes that a workspace is an owner's: the owner and the workspace.
    pub notes: BTreeSet<(String, String)>,
    /// The log of each workspace by name: the revision of each entry, and the entry.
    pub logs: BTreeMap<String, Vec<(u64, Move)>>,
    /// The changesets of the index.
    pub index: BTreeSet<ChangesetId>,
    /// The changesets of the index made in a workspace's bubble, not promoted since: the
    /// bubble its entry names.
    pub index_bubbles: BTreeMap<ChangesetId, BubbleId>,
    /// Each ref by name: its head, its rules and its version.
    pub refs: BTreeMap<String, (ChangesetId, RefRules, u64)>,
    /// The log of each ref by name: the revision of each entry, and the entry.
    pub ref_logs: BTreeMap<String, Vec<(u64, RefLogEntry)>>,
    /// The records of landed changesets: each changeset of a stack, and what it became.
    pub landed: BTreeMap<ChangesetId, ChangesetId>,
    /// The directories of refs.
    pub ref_dirs: BTreeSet<String>,
    /// Each tag by name.
    pub tags: BTreeMap<String, Tag>,
    /// The directories of tags.
    pub tag_dirs: BTreeSet<String>,
    /// The declaration of each source: the hash of its configuration, and its version.
    pub sources: BTreeMap<String, (Hash, u64)>,
    /// The map of each source: each id, and the changeset it became.
    pub map: BTreeMap<(String, Vec<u8>), ChangesetId>,
    /// The files of the refused lands of each workspace that keeps some.
    pub refused: BTreeMap<String, Vec<RefusedFile>>,
    /// The resolutions of each ref that keeps some, by their hashes.
    pub known: BTreeMap<String, BTreeMap<Hash, KnownResolution>>,
    /// The order of the resolutions of each ref, by place.
    pub known_order: BTreeMap<String, BTreeMap<u64, KnownOrder>>,
    /// The count of the resolutions of each ref that has one.
    pub known_counts: BTreeMap<String, KnownCount>,
    /// The versions of each change that has some recorded: the revision of each entry, and
    /// the entry.
    pub versions: BTreeMap<ChangeId, Vec<(u64, VersionsEntry)>>,
    /// The bubble of each workspace that has one, by name.
    pub bubbles: BTreeMap<String, BubbleId>,
    /// The expiry of each workspace that has one, by name.
    pub expires: BTreeMap<String, i64>,
    /// The workspace last dropped under each name.
    pub dropped: BTreeMap<String, DroppedWorkspace>,
    /// The bubbles in the trash: the time of each one's drop, and the name it was dropped
    /// under.
    pub trash: BTreeMap<BubbleId, (i64, String)>,
    /// The keys of expiry: each time, and the workspace's name.
    pub expiries: BTreeSet<(i64, String)>,
}

/// What a store of objects may keep in the metadata store, besides the engine: its records,
/// and the index of its objects.
/// Prefixes of keys whose own tests check them: attestations, and the objects' index.
const OTHERS: &[&[u8]] = &[
    b"once/",
    urd_local::OBJECT_INDEX_PREFIX,
    urd_local::BUBBLE_INDEX_PREFIX,
    urd_local::BUBBLE_TRASH_PREFIX,
    urd_engine::state::ATTESTATION_PREFIX,
    urd_engine::state::ATTESTATION_LOG_PREFIX,
];

fn id(bytes: &[u8]) -> Option<ChangesetId> {
    let bytes: [u8; 32] = bytes.try_into().ok()?;
    Some(ChangesetId::from_hash(Hash::from_bytes(bytes)))
}

fn text(bytes: &[u8]) -> Result<String, Problem> {
    String::from_utf8(bytes.to_vec()).map_err(|_| broken(bytes.escape_ascii().to_string()))
}

/// The name of a ref or a tag in a key, which must be one.
fn name_of(bytes: &[u8]) -> Result<String, Problem> {
    let name = text(bytes)?;
    RefName::new(name.clone()).map_err(|e| broken(format!("{name}: {e}")))?;
    Ok(name)
}

fn empty(shown: &str, value: &[u8]) -> Result<(), Problem> {
    if value.is_empty() {
        Ok(())
    } else {
        Err(broken(format!("{shown}: a value in a directory")))
    }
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
    // The version of the generation of the changesets known, and the latest of the index.
    let (mut generation, mut latest) = (None, None);
    for (key, entry) in all {
        let shown = key.escape_ascii().to_string();
        if key == FORMAT_KEY {
            if entry.value != FORMAT {
                return Err(broken(format!("format {:?}", entry.value)));
            }
            format = true;
        } else if key == KNOWN_KEY {
            empty(&shown, &entry.value)?;
            generation = Some(entry.version);
        } else if let Some(name) = key.strip_prefix(WORKSPACE_PREFIX) {
            let record = decode_workspace(&key, &entry.value).map_err(|e| broken(e.to_string()))?;
            let name = text(name)?;
            if let Some(user) = record.owner {
                state.owners.insert(name.clone(), user);
            }
            if let Some(bubble) = record.bubble {
                state.bubbles.insert(name.clone(), bubble);
            }
            if let Some(expires) = record.expires {
                state.expires.insert(name.clone(), expires);
            }
            state.workspaces.insert(name, (record.head, entry.version));
        } else if let Some(rest) = key.strip_prefix(OWNER_PREFIX) {
            empty(&shown, &entry.value)?;
            let (&len, rest) = rest
                .split_first()
                .ok_or_else(|| broken(format!("{shown}: no owner")))?;
            if rest.len() <= usize::from(len) {
                return Err(broken(format!("{shown}: an owner and no workspace")));
            }
            let (user, name) = rest.split_at(usize::from(len));
            state.notes.insert((text(user)?, text(name)?));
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
            let bubble = decode_index(&key, &entry.value).map_err(|e| broken(e.to_string()))?;
            if let Some(bubble) = bubble {
                state.index_bubbles.insert(id, bubble);
            }
            latest = latest.max(Some(entry.version));
            state.index.insert(id);
        } else if !read_named(&mut state, &key, &entry)?
            && !read_known(&mut state, &key, &entry)?
            && !read_dropped(&mut state, &key, &entry)?
            && !OTHERS.iter().any(|prefix| key.starts_with(prefix))
        {
            return Err(broken(format!("{shown}: a key of no one")));
        }
    }
    if !format {
        return Err(broken("no format"));
    }
    // Each entry of the index is written with the generation: it is at least as late.
    if generation < latest {
        return Err(broken(format!(
            "the generation of the changesets at {generation:?}, an entry of the index at {latest:?}"
        )));
    }
    check_resolutions(&state)?;
    check_bubbles(&state)?;
    Ok(state)
}

/// Reads into `state` the entry `entry` of `key`, if it is a key of the workspaces dropped,
/// of the trash or of expiries: whether it is.
fn read_dropped(state: &mut State, key: &[u8], entry: &Entry) -> Result<bool, Problem> {
    let shown = key.escape_ascii().to_string();
    if let Some(name) = key.strip_prefix(DROPPED_PREFIX) {
        let dropped = decode_dropped(key, &entry.value).map_err(|e| broken(e.to_string()))?;
        state.dropped.insert(text(name)?, dropped);
    } else if key.starts_with(TRASH_PREFIX) {
        let (dropped, bubble) =
            decode_trash_key(key).ok_or_else(|| broken(format!("{shown}: not of the trash")))?;
        let name = text(&entry.value)?;
        if state.trash.insert(bubble, (dropped, name)).is_some() {
            return Err(broken(format!("{shown}: a bubble twice in the trash")));
        }
    } else if key.starts_with(EXPIRY_PREFIX) {
        empty(&shown, &entry.value)?;
        let (expires, name) =
            decode_expiry_key(key).ok_or_else(|| broken(format!("{shown}: not an expiry")))?;
        state.expiries.insert((expires, name.as_str().to_owned()));
    } else {
        return Ok(false);
    }
    Ok(true)
}

/// Checks that no two workspaces share a bubble; that each expiry set has its key, and each
/// key its expiry; that no workspace there is has its bubble in the trash; and that each
/// workspace dropped, whose bubble is not removed, has its bubble in the trash.
fn check_bubbles(state: &State) -> Result<(), Problem> {
    let mut seen = BTreeMap::new();
    for (name, bubble) in &state.bubbles {
        if let Some(other) = seen.insert(*bubble, name) {
            return Err(broken(format!(
                "{name} and {other} share the bubble {bubble}"
            )));
        }
        if state.trash.contains_key(bubble) {
            return Err(broken(format!(
                "the bubble of {name}, there, is in the trash"
            )));
        }
    }
    let expected: BTreeSet<(i64, String)> = state
        .expires
        .iter()
        .map(|(name, expires)| (*expires, name.clone()))
        .collect();
    if expected != state.expiries {
        return Err(broken(format!(
            "the expiries set {expected:?}, their keys {:?}",
            state.expiries
        )));
    }
    for (name, dropped) in &state.dropped {
        if let (Some(bubble), None) = (dropped.record.bubble, dropped.removed)
            && state.trash.get(&bubble) != Some(&(dropped.dropped, name.clone()))
        {
            return Err(broken(format!(
                "{name} was dropped, and its bubble {bubble} is not in the trash"
            )));
        }
    }
    Ok(())
}

/// The byte 0 that ends the name of a ref in `rest`, the rest of a key after its prefix:
/// the name, and what follows the byte.
fn ref_and_rest<'a>(shown: &str, rest: &'a [u8]) -> Result<(String, &'a [u8]), Problem> {
    let end = rest
        .iter()
        .position(|&byte| byte == NAME_END)
        .ok_or_else(|| broken(format!("{shown}: no end to the name of a ref")))?;
    let (name, after) = rest.split_at(end);
    Ok((name_of(name)?, &after[1..]))
}

/// Reads into `state` the entry `entry` of `key`, if it is a key of the records of refused
/// lands or of the resolutions refs keep: whether it is.
fn read_known(state: &mut State, key: &[u8], entry: &Entry) -> Result<bool, Problem> {
    let shown = key.escape_ascii().to_string();
    let decoded = |e: urd_engine::state::StateError| broken(e.to_string());
    if let Some(name) = key.strip_prefix(LAND_CONFLICTS_PREFIX) {
        let files = decode_land_conflicts(key, &entry.value).map_err(decoded)?;
        state.refused.insert(text(name)?, files);
    } else if let Some(rest) = key.strip_prefix(KNOWN_ORDER_PREFIX) {
        let (name, place) = ref_and_rest(&shown, rest)?;
        let place: [u8; 8] = place
            .try_into()
            .map_err(|_| broken(format!("{shown}: not a place")))?;
        let order = KnownOrder::decode(key, &entry.value).map_err(decoded)?;
        state
            .known_order
            .entry(name)
            .or_default()
            .insert(u64::from_be_bytes(place), order);
    } else if let Some(name) = key.strip_prefix(KNOWN_COUNT_PREFIX) {
        let count = decode_known_count(key, &entry.value).map_err(decoded)?;
        state.known_counts.insert(name_of(name)?, count);
    } else if let Some(rest) = key.strip_prefix(KNOWN_PREFIX) {
        let (name, hash) = ref_and_rest(&shown, rest)?;
        let hash: [u8; 32] = hash
            .try_into()
            .map_err(|_| broken(format!("{shown}: not a hash")))?;
        let known = KnownResolution::decode(key, &entry.value).map_err(decoded)?;
        state
            .known
            .entry(name)
            .or_default()
            .insert(Hash::from_bytes(hash), known);
    } else {
        return Ok(false);
    }
    Ok(true)
}

/// Checks that each workspace with records of refused lands is there, and that the
/// resolutions of each ref, their order and their count agree: no resolution half written.
fn check_resolutions(state: &State) -> Result<(), Problem> {
    for name in state.refused.keys() {
        if !state.workspaces.contains_key(name) {
            return Err(broken(format!(
                "records of refused lands of {name}, a workspace not there"
            )));
        }
    }
    let refs: BTreeSet<&String> = state
        .known
        .keys()
        .chain(state.known_order.keys())
        .chain(state.known_counts.keys())
        .collect();
    let none = BTreeMap::new();
    for name in refs {
        let known = state.known.get(name).unwrap_or(&none);
        let order = state.known_order.get(name).cloned().unwrap_or_default();
        let Some(count) = state.known_counts.get(name) else {
            return Err(broken(format!("resolutions of {name} without a count")));
        };
        let bytes: u64 = known.values().map(|one| one.lines.len() as u64).sum();
        if count.count != known.len() as u64 || count.count != order.len() as u64 {
            return Err(broken(format!(
                "{name} counts {} resolutions, keeps {} in {} places",
                count.count,
                known.len(),
                order.len()
            )));
        }
        if count.bytes != bytes {
            return Err(broken(format!(
                "{name} counts {} bytes of resolutions, keeps {bytes}",
                count.bytes
            )));
        }
        for (hash, one) in known {
            let expected = KnownOrder {
                hash: *hash,
                len: one.lines.len() as u64,
            };
            if order.get(&one.place) != Some(&expected) || one.place >= count.next {
                return Err(broken(format!(
                    "a resolution of {name} at place {}, which holds {:?} (next {})",
                    one.place,
                    order.get(&one.place),
                    count.next
                )));
            }
        }
    }
    Ok(())
}

/// Reads into `state` the entry `entry` of `key`, if it is a key of a ref, its log or its
/// directories, of a tag or its directories, of a source or its map: whether it is.
fn read_named(state: &mut State, key: &[u8], entry: &Entry) -> Result<bool, Problem> {
    let shown = key.escape_ascii().to_string();
    let decoded = |e: urd_engine::state::StateError| broken(e.to_string());
    if let Some(name) = key.strip_prefix(REF_PREFIX) {
        let (head, rules) = decode_ref(key, &entry.value).map_err(decoded)?;
        state
            .refs
            .insert(name_of(name)?, (head, rules, entry.version));
    } else if let Some(rest) = key.strip_prefix(REF_LOG_PREFIX) {
        let split = rest
            .len()
            .checked_sub(APPEND_SUFFIX_LEN + 1)
            .ok_or_else(|| broken(format!("{shown}: a ref's log key too short")))?;
        let (name, suffix) = rest.split_at(split);
        let (end, revision) = suffix.split_at(1);
        if end != [NAME_END] {
            return Err(broken(format!(
                "{shown}: no end to the name of a ref's log"
            )));
        }
        let revision = u64::from_be_bytes(revision.try_into().unwrap());
        if revision != entry.version {
            return Err(broken(format!(
                "{shown}: appended at {revision}, of version {}",
                entry.version
            )));
        }
        let moved = RefLogEntry::decode(key, &entry.value).map_err(decoded)?;
        state
            .ref_logs
            .entry(name_of(name)?)
            .or_default()
            .push((revision, moved));
    } else if let Some(rest) = key.strip_prefix(VERSIONS_PREFIX) {
        if rest.len() != ChangeId::LEN + APPEND_SUFFIX_LEN {
            return Err(broken(format!("{shown}: not a key of versions")));
        }
        let (change, revision) = rest.split_at(ChangeId::LEN);
        let change = ChangeId::from_bytes(change.try_into().unwrap());
        let revision = u64::from_be_bytes(revision.try_into().unwrap());
        if revision != entry.version {
            return Err(broken(format!(
                "{shown}: appended at {revision}, of version {}",
                entry.version
            )));
        }
        let versions = VersionsEntry::decode(key, &entry.value).map_err(decoded)?;
        state
            .versions
            .entry(change)
            .or_default()
            .push((revision, versions));
    } else if let Some(rest) = key.strip_prefix(LANDED_PREFIX) {
        let original = id(rest).ok_or_else(|| broken(format!("{shown}: not an id")))?;
        let landed = decode_landed(key, &entry.value).map_err(decoded)?;
        state.landed.insert(original, landed);
    } else if let Some(dir) = key.strip_prefix(REF_DIR_PREFIX) {
        empty(&shown, &entry.value)?;
        state.ref_dirs.insert(text(dir)?);
    } else if let Some(name) = key.strip_prefix(TAG_PREFIX) {
        let tag = decode_tag(key, &entry.value).map_err(decoded)?;
        state.tags.insert(name_of(name)?, tag);
    } else if let Some(dir) = key.strip_prefix(TAG_DIR_PREFIX) {
        empty(&shown, &entry.value)?;
        state.tag_dirs.insert(text(dir)?);
    } else if let Some(source) = key.strip_prefix(SOURCE_PREFIX) {
        let config = decode_declaration(key, &entry.value).map_err(decoded)?;
        state.sources.insert(text(source)?, (config, entry.version));
    } else if let Some(rest) = key.strip_prefix(MAP_PREFIX) {
        let slash = rest
            .iter()
            .position(|&b| b == b'/')
            .ok_or_else(|| broken(format!("{shown}: no source")))?;
        let (source, id) = (&rest[..slash], &rest[slash + 1..]);
        if id.is_empty() || id.len() > urd_engine::SourceId::MAX_LEN {
            return Err(broken(format!("{shown}: not an id")));
        }
        let mapped = decode_mapped(key, &entry.value).map_err(decoded)?;
        state.map.insert((text(source)?, id.to_vec()), mapped);
    } else {
        return Ok(false);
    }
    Ok(true)
}

/// Checks the logs of `state`. Each is a chain of lives of a workspace: a life starts with
/// an entry that names no version before it and has no head before it, each entry after
/// it names the one before and starts at its head, and it ends with a deletion, or at its
/// workspace, whose head is that of its last entry, written by the same transaction. A log
/// whose last life ended has no workspace; every workspace has a log. And every workspace's
/// owner has a note of it, every note a workspace of that owner. Gives every changeset a
/// head or a log names.
pub fn check_logs(state: &State) -> Result<BTreeSet<ChangesetId>, String> {
    let mut named = BTreeSet::new();
    for (name, log) in &state.logs {
        let mut at = None;
        let mut last = None;
        // The version the last entry came from.
        let mut last_previous = None;
        for (revision, moved) in log {
            let first = moved.previous.is_none() && moved.before.is_none();
            if first && last.is_some() {
                return Err(format!(
                    "the log of {name} starts again at {revision}, while its workspace lives"
                ));
            }
            if !first && last.is_none() && moved.previous.is_some() {
                return Err(format!(
                    "the log of {name} names a version before {revision}, of a workspace not \
                     there"
                ));
            }
            if moved.before != at {
                return Err(format!(
                    "the log of {name} breaks at {revision}: from {:?}, after {at:?}",
                    moved.before
                ));
            }
            if moved.previous.is_some() && moved.previous != last {
                return Err(format!(
                    "the log of {name} at {revision} names version {:?} before it, and it \
                     is {last:?}",
                    moved.previous
                ));
            }
            if let Cause::Undone { version } = moved.cause
                && last_previous != Some(version)
            {
                return Err(format!(
                    "the log of {name} at {revision} undoes back to {version}, and the last \
                     move came from {last_previous:?}"
                ));
            }
            if let Cause::Restored { version } | Cause::Undone { version } = moved.cause {
                let restored = log
                    .iter()
                    .find(|(r, _)| *r == version)
                    .ok_or_else(|| format!("the log of {name} restores {version}, not in it"))?;
                if restored.1.after != moved.after {
                    return Err(format!(
                        "the log of {name} restores {version} to {:?}, which was at {:?}",
                        moved.after, restored.1.after
                    ));
                }
            }
            named.extend(moved.after);
            if moved.cause == Cause::Deleted {
                (at, last, last_previous) = (None, None, None);
            } else {
                (at, last, last_previous) = (moved.after, Some(*revision), moved.previous);
            }
        }
        match (state.workspaces.get(name), last) {
            (None, None) => {}
            (None, Some(_)) => return Err(format!("the log of {name} lives, its workspace not")),
            (Some(_), None) => {
                return Err(format!("workspace {name} lives, its log ended"));
            }
            (Some((head, version)), Some(last)) => {
                if at != *head {
                    return Err(format!(
                        "the log of {name} ends at {at:?}, its head is {head:?}"
                    ));
                }
                if last != *version {
                    return Err(format!(
                        "the head of {name} is of version {version}, its last move of {last}"
                    ));
                }
            }
        }
    }
    for (name, (head, _)) in &state.workspaces {
        if !state.logs.contains_key(name) {
            return Err(format!("workspace {name} has no log"));
        }
        named.extend(*head);
    }
    let noted: BTreeSet<_> = state
        .owners
        .iter()
        .map(|(name, owner)| (owner.clone(), name.clone()))
        .collect();
    if noted != state.notes {
        return Err(format!(
            "the owners of the workspaces {noted:?} are not those noted {:?}",
            state.notes
        ));
    }
    Ok(named)
}

/// Checks that no name of `names` is a directory of another, that each directory of a name
/// is in `dirs`, and that each of `dirs` has a name below it.
fn check_dirs<'a>(
    what: &str,
    names: impl Iterator<Item = &'a String> + Clone,
    dirs: &BTreeSet<String>,
) -> Result<(), String> {
    let all: BTreeSet<&String> = names.clone().collect();
    let mut needed = BTreeSet::new();
    for name in names {
        for dir in RefName::new(name.clone()).unwrap().dirs() {
            if all.contains(&dir.to_owned()) {
                return Err(format!("the {what} {dir} is a directory of {name}"));
            }
            if !dirs.contains(dir) {
                return Err(format!(
                    "the directory {dir} of the {what} {name} is not kept"
                ));
            }
            needed.insert(dir.to_owned());
        }
    }
    if let Some(dir) = dirs.difference(&needed).next() {
        return Err(format!("the directory {dir} has no {what} below it"));
    }
    Ok(())
}

/// Whether the entry `moved` of a ref's log follows the entry before it, of `last_revision`,
/// which left the ref at `at`: a move made by its cause, a land of at least one stack whose
/// last changeset is where it moved the ref.
fn fits(moved: &RefLogEntry, at: Option<ChangesetId>, last_revision: Option<u64>) -> bool {
    match moved {
        RefLogEntry::Move(moved) => {
            let cause = if at.is_none() {
                RefCause::Made
            } else {
                RefCause::Moved
            };
            moved.cause == cause
        }
        // A change of the rules moves no head.
        RefLogEntry::Rules(change) => {
            at == Some(change.head) && last_revision == Some(change.previous)
        }
        RefLogEntry::Land(land) => {
            at.is_some()
                && last_revision == Some(land.previous)
                && !land.lands.is_empty()
                && land
                    .lands
                    .iter()
                    .rev()
                    .find_map(|one| one.pairs.last())
                    .is_some_and(|&(_, last)| last == land.after)
        }
    }
}

/// Checks that each changeset that `land`, the entry of `revision` of the log of the ref
/// `name`, landed has the record of what it became: the changesets it became.
fn landed_as_recorded(
    state: &State,
    name: &str,
    revision: u64,
    land: &urd_engine::state::RefLand,
) -> Result<Vec<ChangesetId>, Problem> {
    let mut made = Vec::new();
    for one in &land.lands {
        for (original, landed) in &one.pairs {
            if state.landed.get(original) != Some(landed) {
                return Err(broken(format!(
                    "the ref {name} landed {original} as {landed} at {revision}, and its record \
                     says {:?}",
                    state.landed.get(original)
                )));
            }
            made.push(*landed);
        }
    }
    Ok(made)
}

/// Checks the refs, tags and map of `state`: each log of a ref a chain that starts where the
/// ref was made and ends at its head, its last entry of the version of the ref; a ref that
/// moves only forward moved only to descendants; no name the directory of another; every
/// entry of a map of a declared source. Gives every changeset a ref, a log, a tag or an
/// entry names.
pub async fn check_refs<O: ObjectBackend>(
    objects: &O,
    state: &State,
) -> Result<BTreeSet<ChangesetId>, Problem> {
    let mut named = BTreeSet::new();
    for (name, (head, rules, version)) in &state.refs {
        let (head, version) = (*head, *version);
        let log = state
            .ref_logs
            .get(name)
            .ok_or_else(|| broken(format!("the ref {name} has no log")))?;
        let mut at = None;
        let mut last_revision = None;
        for (revision, moved) in log {
            if moved.before() != at || !fits(moved, at, last_revision) {
                return Err(broken(format!(
                    "the log of the ref {name} breaks at {revision}: {moved:?} after {at:?}"
                )));
            }
            if let RefLogEntry::Land(land) = moved {
                named.extend(landed_as_recorded(state, name, *revision, land)?);
            }
            last_revision = Some(*revision);
            let moved_after = moved.after();
            if let (Some(before), Moves::Forward) = (moved.before(), rules.moves) {
                let forward = urd_graph::stored::is_ancestor(
                    StoredRecords::new(objects),
                    before,
                    moved_after,
                )
                .await
                .map_err(|e| match e {
                    urd_graph::stored::QueryError::Source(e) => Problem::from(e),
                    e => broken(format!("the ancestry of {before}: {e}")),
                })?;
                if !forward {
                    return Err(broken(format!(
                        "the ref {name} moves only forward, and moved from {before} to \
                         {moved_after} at {revision}"
                    )));
                }
            }
            at = Some(moved_after);
            named.insert(moved_after);
        }
        if at != Some(head) {
            return Err(broken(format!(
                "the log of the ref {name} ends at {at:?}, its head is {head}"
            )));
        }
        let last = log.last().map(|(revision, _)| *revision);
        if last != Some(version) {
            return Err(broken(format!(
                "the ref {name} is of version {version}, its last move of {last:?}"
            )));
        }
        named.insert(head);
    }
    let mut paired = BTreeSet::new();
    for log in state.ref_logs.values() {
        for (_, entry) in log {
            if let RefLogEntry::Land(land) = entry {
                for one in &land.lands {
                    for (original, _) in &one.pairs {
                        if !paired.insert(*original) {
                            return Err(broken(format!("{original} landed twice")));
                        }
                    }
                }
            }
        }
    }
    if let Some(original) = state.landed.keys().find(|id| !paired.contains(*id)) {
        return Err(broken(format!(
            "{original} has a record of its landing, and no log names it"
        )));
    }
    if let Some(name) = state.ref_logs.keys().find(|n| !state.refs.contains_key(*n)) {
        return Err(broken(format!("a log of {name}, which is no ref")));
    }
    check_dirs("ref", state.refs.keys(), &state.ref_dirs).map_err(broken)?;
    check_dirs("tag", state.tags.keys(), &state.tag_dirs).map_err(broken)?;
    named.extend(state.tags.values().map(|tag| tag.changeset));
    for ((source, id), &changeset) in &state.map {
        if !state.sources.contains_key(source) {
            return Err(broken(format!(
                "an entry {id:02x?} of {source}, which is not declared"
            )));
        }
        named.insert(changeset);
    }
    Ok(named)
}

/// Checks the versions of each change in `state`: each version made of a known changeset of
/// the change, other than it. Gives the changesets they name.
pub async fn check_versions<O: ObjectBackend>(
    objects: &O,
    state: &State,
) -> Result<BTreeSet<ChangesetId>, String> {
    let mut named = BTreeSet::new();
    for (change, entries) in &state.versions {
        for (revision, entry) in entries {
            for version in &entry.versions {
                for id in [version.changeset, version.from] {
                    // One of a bubble that is not a workspace's now is not read: the
                    // trash keeps it, or a sweep removed it.
                    let Some(changeset) = kept_changeset(objects, state, id)
                        .await
                        .map_err(|e| e.to_string())?
                    else {
                        continue;
                    };
                    let changeset = changeset
                        .ok_or_else(|| format!("version {id} of {change} is not stored"))?;
                    if changeset.change_id != Some(*change) {
                        return Err(format!(
                            "version {id} of {change}, at {revision}, is of change {:?}",
                            changeset.change_id
                        ));
                    }
                    named.insert(id);
                }
            }
        }
    }
    Ok(named)
}

/// The changeset `id`, read where its index entry says it is: in the permanent store, or in
/// the bubble it names, then in the permanent store. `None` for one of a bubble that is no
/// workspace's now, which is not read; `Some(None)` for one not stored where it should be.
async fn kept_changeset<O: ObjectBackend>(
    objects: &O,
    state: &State,
    id: ChangesetId,
) -> Result<Option<Option<Changeset>>, Problem> {
    let in_bubble = match state.index_bubbles.get(&id) {
        None => None,
        Some(bubble) if state.bubbles.values().any(|live| live == bubble) => Some(*bubble),
        Some(_) => return Ok(None),
    };
    if let Some(bubble) = in_bubble {
        let ns = Namespace::Public.in_bubble(bubble);
        if let Some(stored) = objects
            .get_in(&ns, id.hash())
            .await
            .map_err(Problem::Objects)?
        {
            let changeset = Changeset::from_bytes(&stored.bytes)
                .map_err(|e| broken(format!("{id} in its bubble: {e}")))?;
            return Ok(Some(Some(changeset)));
        }
    }
    let changeset = objects
        .get_object::<Changeset>(id)
        .await
        .map_err(Problem::Objects)?;
    Ok(Some(changeset))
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
        let permanent = !state.index_bubbles.contains_key(&id);
        if permanent {
            verify(objects, id, files).await?;
        }
        // One of a bubble no workspace has now is not read: the trash keeps it, or a sweep
        // removed it.
        let Some(changeset) = kept_changeset(objects, state, id).await? else {
            continue;
        };
        let changeset = changeset.ok_or_else(|| broken(format!("{id} is not stored")))?;
        if permanent
            && let Some(parent) = changeset
                .parents
                .iter()
                .find(|parent| state.index_bubbles.contains_key(*parent))
        {
            return Err(broken(format!(
                "{id}, of the permanent store, has a parent in a bubble, {parent}"
            )));
        }
        next.extend(changeset.parents);
        verified.insert(id);
    }
    for &id in &state.index {
        if !verified.contains(&id) && !state.index_bubbles.contains_key(&id) {
            verify(objects, id, files).await?;
            verified.insert(id);
        }
    }
    Ok(())
}

/// Checks that every changeset a ref, a tag or an entry of a map names is the permanent
/// store's: none is in a bubble, which a land promotes out of before the ref moves.
pub fn check_named_permanent(state: &State) -> Result<(), String> {
    let named = state
        .refs
        .iter()
        .map(|(name, (head, _, _))| (format!("the ref {name}"), *head))
        .chain(
            state
                .tags
                .iter()
                .map(|(name, tag)| (format!("the tag {name}"), tag.changeset)),
        )
        .chain(
            state
                .map
                .iter()
                .map(|((source, _), id)| (format!("the map of {source}"), *id)),
        );
    for (what, id) in named {
        if let Some(bubble) = state.index_bubbles.get(&id) {
            return Err(format!("{what} names {id}, kept in the bubble {bubble}"));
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
    check_named_permanent(&state)?;
    let mut named = check_logs(&state)?;
    named.extend(
        check_refs(objects, &state)
            .await
            .map_err(|e| e.to_string())?,
    );
    named.extend(check_versions(objects, &state).await?);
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
