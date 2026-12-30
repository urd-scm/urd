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
//! | Key | Value |
//! |---|---|
//! | `conflicted/1/`, then the 32 bytes of the changeset's id | `{0: [paths]}`: the paths of the conflicts of its tree, in order; or `{1: content id}`, a content of those paths as an array, when they take more than a record holds; or `{2: changeset id}`, an ancestor whose tree holds conflicts, when its own holds none |

use std::collections::BTreeSet;
use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;

use urd_derive::{DeriveError, What};
use urd_env::Env;
use urd_meta::MetaBackend;
use urd_store::{ObjectBackend, ObjectBackendExt};
use urd_types::cbor::{self, Value};
use urd_types::hash::Hash;
use urd_types::id::{ChangesetId, ConflictId, ContentId};
use urd_types::path::RepoPath;
use urd_types::tree::Entry;

use crate::engine::Engine;
use crate::error::{Damage, Error};

/// What the key of the record of a changeset's conflicts starts with: the 32 bytes of its
/// id follow.
pub(crate) const PREFIX: &[u8] = b"conflicted/1/";

/// The most bytes of paths a record holds itself: more are stored apart, as a content.
const HELD: usize = 32 << 10;

/// What the record of a changeset says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Marker {
    /// Its tree holds conflicts at these paths, in order; never empty.
    Paths(BTreeSet<RepoPath>),
    /// Its tree holds none, and this ancestor's does.
    Below(ChangesetId),
}

impl Marker {
    /// What the record of a changeset whose tree holds conflicts at `paths` says, its
    /// parents' records being `parents`, those of the parents that have one, each with its
    /// id: `None` if neither its tree nor an ancestor's holds a conflict.
    pub(crate) fn of(
        paths: BTreeSet<RepoPath>,
        parents: impl IntoIterator<Item = (ChangesetId, Option<Self>)>,
    ) -> Option<Self> {
        if !paths.is_empty() {
            return Some(Self::Paths(paths));
        }
        parents.into_iter().find_map(|(id, marker)| match marker? {
            Self::Paths(_) => Some(Self::Below(id)),
            below @ Self::Below(_) => Some(below),
        })
    }

    /// The paths of the conflicts of the tree: none for [`Below`](Self::Below).
    pub(crate) fn paths(&self) -> BTreeSet<RepoPath> {
        match self {
            Self::Paths(paths) => paths.clone(),
            Self::Below(_) => BTreeSet::new(),
        }
    }
}

/// The key of the record of changeset `id`'s conflicts.
pub(crate) fn key(id: ChangesetId) -> Vec<u8> {
    [PREFIX, id.hash().as_bytes()].concat()
}

/// The canonical CBOR of `value`, whose maps have one key and which nests two deep at most,
/// so that it always encodes.
fn encode(value: &Value) -> Vec<u8> {
    cbor::encode(value).unwrap_or_default()
}

/// The paths as the value of a record or a content holds them: an array of their texts.
fn paths_value(paths: &BTreeSet<RepoPath>) -> Value {
    Value::Array(
        paths
            .iter()
            .map(|path| Value::Text(path.as_str().to_owned()))
            .collect(),
    )
}

/// The paths of `value`, as [`paths_value`] writes them; `None` for another value.
fn paths_of(value: Value) -> Option<BTreeSet<RepoPath>> {
    let Value::Array(items) = value else {
        return None;
    };
    let paths = items
        .into_iter()
        .map(|item| match item {
            Value::Text(text) => RepoPath::new(&text).ok(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let count = paths.len();
    let paths: BTreeSet<RepoPath> = paths.into_iter().collect();
    (count == paths.len() && !paths.is_empty()).then_some(paths)
}

/// Writes the record of changeset `id`, which says `marker`: the content of its paths first,
/// if they take more than a record holds.
pub(crate) async fn write<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: ChangesetId,
    marker: &Marker,
) -> Result<(), Error> {
    let value = match marker {
        Marker::Paths(paths) => {
            let bytes = encode(&paths_value(paths));
            if bytes.len() <= HELD {
                Value::Map(vec![(0, paths_value(paths))])
            } else {
                let content = engine
                    .objects
                    .put_content(bytes)
                    .await
                    .map_err(Error::objects)?;
                Value::Map(vec![(1, Value::Bytes(content.hash().as_bytes().to_vec()))])
            }
        }
        Marker::Below(ancestor) => {
            Value::Map(vec![(2, Value::Bytes(ancestor.hash().as_bytes().to_vec()))])
        }
    };
    engine
        .objects
        .set_record(key(id), encode(&value))
        .await
        .map_err(Error::objects)?;
    Ok(())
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
    let damaged = || damaged(id);
    let Ok(Value::Map(mut fields)) = cbor::decode(&bytes) else {
        return Err(damaged());
    };
    let (Some((field, value)), true) = (fields.pop(), fields.is_empty()) else {
        return Err(damaged());
    };
    let hash = |value: Value| match value {
        Value::Bytes(bytes) => <[u8; 32]>::try_from(bytes).ok().map(Hash::from_bytes),
        _ => None,
    };
    match field {
        0 => paths_of(value)
            .map(Marker::Paths)
            .map(Some)
            .ok_or_else(damaged),
        1 => {
            let content = ContentId::from_hash(hash(value).ok_or_else(damaged)?);
            let bytes = engine
                .objects
                .get_content(content)
                .await
                .map_err(Error::objects)?
                .ok_or_else(damaged)?;
            let value = cbor::decode(&bytes).map_err(|_| damaged())?;
            paths_of(value)
                .map(Marker::Paths)
                .map(Some)
                .ok_or_else(damaged)
        }
        2 => Ok(Some(Marker::Below(ChangesetId::from_hash(
            hash(value).ok_or_else(damaged)?,
        )))),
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
        Some(Marker::Paths(paths)) => Ok(Some((id, paths.into_iter().collect()))),
        Some(Marker::Below(ancestor)) => match read(engine, ancestor).await? {
            Some(Marker::Paths(paths)) => Ok(Some((ancestor, paths.into_iter().collect()))),
            // The ancestor a record names holds conflicts, by the rule of the records.
            _ => Err(damaged(id)),
        },
    }
}

/// The conflicts the tree of `id` holds, each path with its conflict object, in the order of
/// paths: none if its record names none of its own. See
/// [`RepoApi::conflicts`](crate::RepoApi::conflicts).
pub(crate) async fn conflicts<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: ChangesetId,
) -> Result<Vec<(RepoPath, ConflictId)>, Error> {
    let root = engine.tree_at(id).await?;
    let Some(Marker::Paths(paths)) = read(engine, id).await? else {
        return Ok(Vec::new());
    };
    let mut found = Vec::with_capacity(paths.len());
    for path in paths {
        match engine.lookup(root, &path).await? {
            Some(Entry::Conflict { conflict }) => found.push((path, conflict)),
            // The record names the conflicts of the tree, by the rule of the records.
            _ => return Err(damaged(id)),
        }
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
