//! Which changesets hold conflicts: a record for each changeset whose tree holds one, or
//! one of whose ancestors' trees did, written when it is made known, before its index
//! entry; none for the others, the most of them.
//!
//! A conflict lives in a workspace alone. A ref takes a changeset with all its ancestors,
//! so a ref refuses one whose tree holds a conflict, and one with such an ancestor, even
//! if its own tree resolved them all: its record names the nearest such ancestor. The
//! records are computed changeset by changeset as a batch checks them, each from its first
//! parent's (whose tree its own derives from) and its changes, and from the records of its
//! other parents for the ancestors.
//!
//! A record also keeps why the other side changed each path, where it is known: the
//! changesets of the other side that touched it, newest first, as the sync that held the
//! conflict answered them (at most [`MAX_CONTEXT_FILES`](crate::MAX_CONTEXT_FILES)
//! conflicts of a sync, each with at most the changesets a conflict names). A changeset
//! whose own change is the conflict at a path takes its why from the call that makes it (a
//! sync, or an amend or a sync that makes it again from a version that had it); one that
//! carries the conflict of its first parent carries its why too. A path whose conflict is
//! resolved, or replaced, leaves its why with it. A record written before why was kept, or
//! with none known, names the paths alone, and reads as no why.
//!
//! | Key | Value |
//! |---|---|
//! | `conflicted/1/`, then the 32 bytes of the changeset's id | `{0: [paths]}`: the paths of the conflicts of its tree, in order, none with why; or `{1: content id}`, a content of those paths as an array, when they take more than a record holds; or `{2: changeset id}`, an ancestor whose tree holds conflicts, when its own holds none; or `{3: [[path, [changeset ids]]]}`: the paths in order, each with why, newest first (empty where it is not known), when one has why; or `{4: content id}`, a content of that array, when it takes more than a record holds |
//!
//! A record is set once: the same changeset made again with another why (an older record,
//! say) keeps the record it has, whose paths are the same.

use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;

use urd_derive::{DeriveError, What};
use urd_env::Env;
use urd_meta::MetaBackend;
use urd_store::{ObjectBackend, ObjectBackendExt, StoreError};
use urd_types::cbor::{self, Value};
use urd_types::hash::Hash;
use urd_types::id::{ChangesetId, ContentId};
use urd_types::path::RepoPath;
use urd_types::tree::Entry;

use crate::engine::Engine;
use crate::error::{Damage, Error};
use crate::land::context::Whys;
use crate::{ConflictAt, OtherChange};

/// What the key of the record of a changeset's conflicts starts with: the 32 bytes of its
/// id follow.
pub(crate) const PREFIX: &[u8] = b"conflicted/1/";

/// The most bytes of paths a record holds itself: more are stored apart, as a content.
const HELD: usize = 32 << 10;

/// Why the other side changed a path: its changesets that touched it, newest first; empty
/// where it is not known.
pub(crate) type Why = Vec<ChangesetId>;

/// What the record of a changeset says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Marker {
    /// Its tree holds conflicts at these paths, in order, each with why the other side
    /// changed it; never empty.
    Paths(BTreeMap<RepoPath, Why>),
    /// Its tree holds none, and this ancestor's does.
    Below(ChangesetId),
}

impl Marker {
    /// What the record of a changeset whose tree holds conflicts at the paths of `held`,
    /// each with its why, says, its parents' records being `parents`, those of the parents
    /// that have one, each with its id: `None` if neither its tree nor an ancestor's holds a
    /// conflict.
    pub(crate) fn of(
        held: BTreeMap<RepoPath, Why>,
        parents: impl IntoIterator<Item = (ChangesetId, Option<Self>)>,
    ) -> Option<Self> {
        if !held.is_empty() {
            return Some(Self::Paths(held));
        }
        parents.into_iter().find_map(|(id, marker)| match marker? {
            Self::Paths(_) => Some(Self::Below(id)),
            below @ Self::Below(_) => Some(below),
        })
    }

    /// The paths of the conflicts of the tree, each with its why: none for
    /// [`Below`](Self::Below).
    pub(crate) fn held(&self) -> BTreeMap<RepoPath, Why> {
        match self {
            Self::Paths(held) => held.clone(),
            Self::Below(_) => BTreeMap::new(),
        }
    }

    /// Whether `self` and `other` name the same paths, whatever their why.
    fn same_paths(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Paths(ours), Self::Paths(theirs)) => ours.keys().eq(theirs.keys()),
            (ours, theirs) => ours == theirs,
        }
    }
}

/// The key of the record of changeset `id`'s conflicts.
pub(crate) fn key(id: ChangesetId) -> Vec<u8> {
    [PREFIX, id.hash().as_bytes()].concat()
}

/// The canonical CBOR of `value`, whose maps have one key and which nests three deep at
/// most, so that it always encodes.
fn encode(value: &Value) -> Vec<u8> {
    cbor::encode(value).unwrap_or_default()
}

/// The bytes of `id`, as a record holds them.
fn id_value(id: ChangesetId) -> Value {
    Value::Bytes(id.hash().as_bytes().to_vec())
}

/// The changeset `value` holds, as [`id_value`] writes it; `None` for another value.
fn id_of(value: Value) -> Option<ChangesetId> {
    match value {
        Value::Bytes(bytes) => <[u8; 32]>::try_from(bytes)
            .ok()
            .map(|bytes| ChangesetId::from_hash(Hash::from_bytes(bytes))),
        _ => None,
    }
}

/// The paths as the value of a record or a content holds them: an array of their texts, or,
/// if one has why, an array of each with its why.
fn held_value(held: &BTreeMap<RepoPath, Why>) -> (u64, Value) {
    let text = |path: &RepoPath| Value::Text(path.as_str().to_owned());
    if held.values().all(Vec::is_empty) {
        return (0, Value::Array(held.keys().map(text).collect()));
    }
    let items = held
        .iter()
        .map(|(path, why)| {
            let ids = why.iter().copied().map(id_value).collect();
            Value::Array(vec![text(path), Value::Array(ids)])
        })
        .collect();
    (3, Value::Array(items))
}

/// The paths of `value`, as [`held_value`] writes them for `field` (`0` for the paths
/// alone, `3` for each with its why): each once, never none; `None` for another value.
fn held_of(field: u64, value: Value) -> Option<BTreeMap<RepoPath, Why>> {
    let Value::Array(items) = value else {
        return None;
    };
    let path = |item: Value| match item {
        Value::Text(text) => RepoPath::new(&text).ok(),
        _ => None,
    };
    let entry = |item: Value| {
        if field == 0 {
            return Some((path(item)?, Vec::new()));
        }
        let Value::Array(pair) = item else {
            return None;
        };
        let [at, Value::Array(ids)] = <[Value; 2]>::try_from(pair).ok()? else {
            return None;
        };
        let why = ids.into_iter().map(id_of).collect::<Option<Why>>()?;
        Some((path(at)?, why))
    };
    let entries = items.into_iter().map(entry).collect::<Option<Vec<_>>>()?;
    let count = entries.len();
    let held: BTreeMap<RepoPath, Why> = entries.into_iter().collect();
    (count == held.len() && !held.is_empty()).then_some(held)
}

/// Writes the record of changeset `id`, which says `marker`: the content of its paths first,
/// if they take more than a record holds. A record there already that names the same paths
/// stays, whatever its why: it is set once.
pub(crate) async fn write<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: ChangesetId,
    marker: &Marker,
) -> Result<(), Error> {
    let value = match marker {
        Marker::Paths(held) => {
            let (field, value) = held_value(held);
            let bytes = encode(&value);
            if bytes.len() <= HELD {
                Value::Map(vec![(field, value)])
            } else {
                let content = engine
                    .objects
                    .put_content(bytes)
                    .await
                    .map_err(Error::objects)?;
                let field = if field == 0 { 1 } else { 4 };
                Value::Map(vec![(
                    field,
                    Value::Bytes(content.hash().as_bytes().to_vec()),
                )])
            }
        }
        Marker::Below(ancestor) => Value::Map(vec![(2, id_value(*ancestor))]),
    };
    match engine.objects.set_record(key(id), encode(&value)).await {
        Ok(_) => Ok(()),
        Err(StoreError::RecordConflict { existing, .. }) => {
            match decode(engine, id, &existing).await {
                Ok(kept) if kept.same_paths(marker) => Ok(()),
                _ => Err(Error::objects(StoreError::RecordConflict {
                    key: key(id),
                    existing,
                })),
            }
        }
        Err(error) => Err(Error::objects(error)),
    }
}

/// What the record of changeset `id` says: `None` if it has none, which says that neither
/// its tree nor an ancestor's holds a conflict.
pub(crate) async fn read<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: ChangesetId,
) -> Result<Option<Marker>, Error> {
    let Some(bytes) = engine
        .objects
        .record(&key(id))
        .await
        .map_err(Error::objects)?
    else {
        return Ok(None);
    };
    decode(engine, id, &bytes).await.map(Some)
}

/// What the record `bytes` of changeset `id` says, the content of its paths read if they
/// are stored apart.
async fn decode<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: ChangesetId,
    bytes: &[u8],
) -> Result<Marker, Error> {
    let damaged = || damaged(id);
    let Ok(Value::Map(mut fields)) = cbor::decode(bytes) else {
        return Err(damaged());
    };
    let (Some((field, value)), true) = (fields.pop(), fields.is_empty()) else {
        return Err(damaged());
    };
    match field {
        0 | 3 => held_of(field, value).map(Marker::Paths).ok_or_else(damaged),
        1 | 4 => {
            let Value::Bytes(hash) = value else {
                return Err(damaged());
            };
            let hash = <[u8; 32]>::try_from(hash).map_err(|_| damaged())?;
            let content = ContentId::from_hash(Hash::from_bytes(hash));
            let bytes = engine
                .objects
                .get_content(content)
                .await
                .map_err(Error::objects)?
                .ok_or_else(damaged)?;
            let value = cbor::decode(&bytes).map_err(|_| damaged())?;
            held_of(field - 1, value)
                .map(Marker::Paths)
                .ok_or_else(damaged)
        }
        2 => id_of(value).map(Marker::Below).ok_or_else(damaged),
        _ => Err(damaged()),
    }
}

/// The changeset that keeps `id` out of a ref, and the paths of the conflicts of its tree:
/// `id` itself if its tree holds conflicts, else the ancestor its record names; `None` if
/// neither its tree nor an ancestor's holds one.
pub(crate) async fn conflicted<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: ChangesetId,
) -> Result<Option<(ChangesetId, Vec<RepoPath>)>, Error> {
    match read(engine, id).await? {
        None => Ok(None),
        Some(Marker::Paths(held)) => Ok(Some((id, held.into_keys().collect()))),
        Some(Marker::Below(ancestor)) => match read(engine, ancestor).await? {
            Some(Marker::Paths(held)) => Ok(Some((ancestor, held.into_keys().collect()))),
            // The ancestor a record names holds conflicts, by the rule of the records.
            _ => Err(damaged(id)),
        },
    }
}

/// Why the other side changed each path whose conflict the tree of `id` holds, as its record
/// keeps it: none if it holds none, or keeps no why.
pub(crate) async fn whys<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: ChangesetId,
) -> Result<BTreeMap<RepoPath, Why>, Error> {
    Ok(match read(engine, id).await? {
        Some(Marker::Paths(mut held)) => {
            held.retain(|_, why| !why.is_empty());
            held
        }
        _ => BTreeMap::new(),
    })
}

/// The conflicts the tree of `id` holds, each path with its conflict object and why the
/// other side changed it, in the order of paths: none if its record names none of its own.
/// See [`RepoApi::conflicts`](crate::RepoApi::conflicts).
pub(crate) async fn conflicts<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: ChangesetId,
) -> Result<Vec<ConflictAt>, Error> {
    let root = engine.tree_at(id).await?;
    let Some(Marker::Paths(held)) = read(engine, id).await? else {
        return Ok(Vec::new());
    };
    let mut whys = Whys::default();
    let mut found = Vec::with_capacity(held.len());
    for (path, why) in held {
        // The record names the conflicts of the tree, by the rule of the records.
        let Some(Entry::Conflict { conflict }) = engine.lookup(root, &path).await? else {
            return Err(damaged(id));
        };
        let why: Vec<OtherChange> = whys.read(engine, &why).await?;
        found.push(ConflictAt {
            path,
            conflict,
            why,
        });
    }
    Ok(found)
}

/// The record of changeset `id`'s conflicts is not as a creation writes it.
pub(crate) fn damaged(id: ChangesetId) -> Error {
    Error::damaged(Damage::Derived(DeriveError::Damaged {
        what: What::Changeset,
        id: id.hash(),
        cause: Arc::new(BadRecord),
    }))
}

/// Why a record of conflicts is damaged.
#[derive(Debug)]
struct BadRecord;

impl fmt::Display for BadRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the record of its conflicts does not decode, or names what is not there")
    }
}

impl StdError for BadRecord {}
