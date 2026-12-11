//! The changes a changeset imported from git keeps outside Urd's tree, read from its
//! `extra`: what the stream writes of them, and what is kept at a changeset whose first
//! parents are not exported.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use urd_derive::Kept;
use urd_engine::RepoApi;
use urd_git::oid::Oid;
use urd_types::cbor::{self, Value};
use urd_types::changeset::Changeset;
use urd_types::id::ChangesetId;

use super::ExportError;
use crate::convert::{MODES, OUTSIDE};

/// A change of an entry kept outside Urd's tree: its path, and the mode and id it is put
/// with, or none for its removal.
pub(crate) type OutsideChange = (Vec<u8>, Option<(String, Oid)>);

/// A change of a mode: its path, and the mode it is put with, or none for its removal.
type ModeChange = (Vec<u8>, Option<String>);

/// The changes of the entries kept outside Urd's tree that `changeset`, of id `id`, makes,
/// in Urd's order of their paths.
pub(crate) fn outside_changes(
    id: ChangesetId,
    changeset: &Changeset,
) -> Result<Vec<OutsideChange>, ExportError> {
    let Some(bytes) = changeset.extra.get(OUTSIDE) else {
        return Ok(Vec::new());
    };
    let damaged = || ExportError::Damaged {
        changeset: id,
        what: format!("the key `{OUTSIDE}` does not read"),
    };
    let Ok(Value::Array(items)) = cbor::decode(bytes) else {
        return Err(damaged());
    };
    items
        .into_iter()
        .map(|item| {
            let Value::Map(fields) = item else {
                return Err(damaged());
            };
            let mut fields = fields.into_iter();
            let Some((0, Value::Bytes(path))) = fields.next() else {
                return Err(damaged());
            };
            match (fields.next(), fields.next(), fields.next()) {
                (None, None, None) => Ok((path, None)),
                (Some((1, Value::Text(mode))), Some((2, Value::Bytes(oid))), None) => {
                    let oid = <[u8; 20]>::try_from(oid).map_err(|_| damaged())?;
                    Ok((path, Some((mode, Oid::from_sha1(oid)))))
                }
                _ => Err(damaged()),
            }
        })
        .collect()
}

/// The changes of the modes that `changeset`, of id `id`, makes.
fn mode_changes(id: ChangesetId, changeset: &Changeset) -> Result<Vec<ModeChange>, ExportError> {
    let Some(bytes) = changeset.extra.get(MODES) else {
        return Ok(Vec::new());
    };
    let damaged = || ExportError::Damaged {
        changeset: id,
        what: format!("the key `{MODES}` does not read"),
    };
    let Ok(Value::Array(items)) = cbor::decode(bytes) else {
        return Err(damaged());
    };
    items
        .into_iter()
        .map(|item| {
            let Value::Map(fields) = item else {
                return Err(damaged());
            };
            let mut fields = fields.into_iter();
            let Some((0, Value::Text(path))) = fields.next() else {
                return Err(damaged());
            };
            match (fields.next(), fields.next()) {
                (None, None) => Ok((path.into_bytes(), None)),
                (Some((1, Value::Text(mode))), None) => Ok((path.into_bytes(), Some(mode))),
                _ => Err(damaged()),
            }
        })
        .collect()
}

/// Urd's order of paths, on their bytes: `/` read as 0.
pub(crate) fn order(a: &[u8], b: &[u8]) -> Ordering {
    let key = |&b: &u8| if b == b'/' { 0 } else { b };
    a.iter().map(key).cmp(b.iter().map(key))
}

/// What is kept outside Urd's tree at `at`: the last change of each path along its first
/// parents, read from `at` down to the root.
pub(crate) async fn kept_at<A: RepoApi>(api: &A, at: ChangesetId) -> Result<Kept, ExportError> {
    let mut outside: BTreeMap<Vec<u8>, Option<(String, Oid)>> = BTreeMap::new();
    let mut modes: BTreeMap<Vec<u8>, Option<String>> = BTreeMap::new();
    let mut next = Some(at);
    while let Some(id) = next {
        let Some(changeset) = api.changesets(&[id]).await?.pop().flatten() else {
            return Err(ExportError::Api(urd_engine::Error::Unknown(id)));
        };
        for (path, change) in outside_changes(id, &changeset)? {
            outside.entry(path).or_insert(change);
        }
        for (path, change) in mode_changes(id, &changeset)? {
            modes.entry(path).or_insert(change);
        }
        next = changeset.parents.first().copied();
    }
    let mut entries: Vec<(Vec<u8>, String, Oid)> = outside
        .into_iter()
        .filter_map(|(path, change)| change.map(|(mode, id)| (path, mode, id)))
        .collect();
    entries.sort_by(|a, b| order(&a.0, &b.0));
    let mut kept_modes: Vec<(Vec<u8>, String)> = modes
        .into_iter()
        .filter_map(|(path, change)| change.map(|mode| (path, mode)))
        .collect();
    kept_modes.sort_by(|a, b| order(&a.0, &b.0));
    let mut fields = Vec::new();
    if !entries.is_empty() {
        let items = entries
            .into_iter()
            .map(|(path, mode, id)| {
                Value::Map(vec![
                    (0, Value::Bytes(path)),
                    (1, Value::Text(mode)),
                    (2, Value::Bytes(id.as_bytes().to_vec())),
                ])
            })
            .collect();
        fields.push((0, Value::Array(items)));
    }
    if !kept_modes.is_empty() {
        let items = kept_modes
            .into_iter()
            .map(|(path, mode)| {
                Value::Map(vec![
                    (0, Value::Text(String::from_utf8_lossy(&path).into_owned())),
                    (1, Value::Text(mode)),
                ])
            })
            .collect();
        fields.push((1, Value::Array(items)));
    }
    cbor::encode(&Value::Map(fields))
        .ok()
        .and_then(|bytes| Kept::from_bytes(&bytes))
        .ok_or_else(|| ExportError::Damaged {
            changeset: at,
            what: "what its first parents keep outside Urd's tree does not apply".to_owned(),
        })
}
