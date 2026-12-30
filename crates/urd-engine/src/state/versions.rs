//! The keys and values of the versions of a change: each changeset the repository made of a
//! change, by an amend, by the rebase of the changesets above one, or by a land, under the
//! change's id (see [`RepoApi::change_versions`](crate::RepoApi::change_versions)).
//!
//! | Key | Value |
//! |---|---|
//! | `changever/`, the 16 bytes of a change id, then 8 bytes ([`versions_prefix`]) | the versions of the change one transaction made ([`VersionsEntry`]) |
//!
//! The 8 bytes after the prefix are the revision of the transaction, as an append writes
//! them: the entries of a change sort in the order of their transactions. A transaction
//! appends one entry per change, listing each version it made of it in its order, as
//! appends of one prefix in one transaction would clash. The first version of a change, the
//! changeset its author made, is recorded nowhere: every entry names the version it came
//! from, so the first entry of a change names it.
//!
//! The versions are also the mutation records of the changesets the repository makes: a
//! version made by an amend says what it was amended from, one made by a rebase or a land
//! what it was rebased from. What a changeset landed as is the record of its land
//! ([`landed_key`](super::landed_key)).

use urd_types::cbor::Value;
use urd_types::id::{ChangeId, ChangesetId};

use super::{Fields, StateError, StateProblem, encode, id_value};
use crate::VersionCause;

/// What the key of an entry of the versions of a change starts with: the 16 bytes of the
/// change id and the revision follow ([`versions_prefix`]).
pub const VERSIONS_PREFIX: &[u8] = b"changever/";

/// The prefix of the entries of the versions of the change `change`: `changever/`, then
/// the 16 bytes of its id. Each entry's key is it, followed by the revision of its
/// transaction in 8 big-endian bytes.
pub fn versions_prefix(change: ChangeId) -> Vec<u8> {
    [VERSIONS_PREFIX, change.as_bytes()].concat()
}

/// One version of a change as an entry records it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RecordedVersion {
    /// The changeset.
    pub changeset: ChangesetId,
    /// Why it was made: never [`VersionCause::Commit`], which no entry records.
    pub cause: VersionCause,
    /// The version it was made from.
    pub from: ChangesetId,
    /// Who made it: the user the engine acted for, if any.
    pub by: Option<String>,
}

/// The versions of a change one transaction made, and when: an entry.
///
/// Its bytes are the map `{0: versions, 1: time}`: the versions, an array, never empty, in
/// the order they were made, each the map `{0: changeset, 1: cause, 2: from, 3: by}`, the
/// changesets 32 bytes each, the cause `1` for [`VersionCause::Amend`], `2` for
/// [`VersionCause::Rebase`] and `3` for [`VersionCause::Land`], and who made it a text, left
/// out when the engine acted for no one; the time, in milliseconds since the Unix epoch.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VersionsEntry {
    /// The versions, in their order.
    pub versions: Vec<RecordedVersion>,
    /// When the transaction made them, in milliseconds since the Unix epoch.
    pub millis: i64,
}

/// The code of `cause` in an entry; `None` for a commit, which no entry records.
const fn cause_code(cause: VersionCause) -> Option<u64> {
    match cause {
        VersionCause::Commit => None,
        VersionCause::Amend => Some(1),
        VersionCause::Rebase => Some(2),
        VersionCause::Land => Some(3),
    }
}

impl VersionsEntry {
    /// The bytes of the entry.
    ///
    /// ```
    /// use urd_engine::VersionCause;
    /// use urd_engine::state::{RecordedVersion, VersionsEntry};
    /// use urd_types::Hash;
    /// use urd_types::id::ChangesetId;
    ///
    /// let id = |n| ChangesetId::from_hash(Hash::from_bytes([n; 32]));
    /// let entry = VersionsEntry {
    ///     versions: vec![RecordedVersion {
    ///         changeset: id(2),
    ///         cause: VersionCause::Amend,
    ///         from: id(1),
    ///         by: Some("ada".to_owned()),
    ///     }],
    ///     millis: 5,
    /// };
    /// let key = b"changever/0123456789abcdef\0\0\0\0\0\0\0\x07";
    /// assert_eq!(VersionsEntry::decode(key, &entry.encode()).unwrap(), entry);
    /// ```
    pub fn encode(&self) -> Vec<u8> {
        let versions = self
            .versions
            .iter()
            .map(|version| {
                let mut fields = vec![(0, id_value(version.changeset))];
                fields.push((1, Value::Unsigned(cause_code(version.cause).unwrap_or(0))));
                fields.push((2, id_value(version.from)));
                if let Some(by) = &version.by {
                    fields.push((3, Value::Text(by.clone())));
                }
                Value::Map(fields)
            })
            .collect();
        encode(&Value::Map(vec![
            (0, Value::Array(versions)),
            (1, Value::int(self.millis)),
        ]))
    }

    /// The entry whose bytes, at `key`, are `bytes`: the reverse of
    /// [`encode`](Self::encode).
    ///
    /// # Errors
    ///
    /// A [`StateError`] naming `key` if `bytes` are not exactly what
    /// [`encode`](Self::encode) writes: no version, a cause that is not one of an entry, an
    /// id that is not 32 bytes.
    pub fn decode(key: &[u8], bytes: &[u8]) -> Result<Self, StateError> {
        let mut fields = Fields::decode(key, bytes)?;
        let values = match fields.take(0) {
            Some(Value::Array(values)) if !values.is_empty() => values,
            Some(Value::Array(_)) => return Err(fields.error(StateProblem::NotCanonical)),
            Some(_) => return Err(fields.error(StateProblem::Malformed(0))),
            None => return Err(fields.error(StateProblem::MissingField(0))),
        };
        let millis = fields.millis(1)?;
        fields.finish()?;
        let mut versions = Vec::with_capacity(values.len());
        for value in values {
            let mut one = Fields::nested(key, value)?;
            let changeset = one.required_id(0)?;
            let cause = match one.unsigned(1)? {
                1 => VersionCause::Amend,
                2 => VersionCause::Rebase,
                3 => VersionCause::Land,
                code => return Err(one.error(StateProblem::UnknownCause(code))),
            };
            let from = one.required_id(2)?;
            let by = one.text(3)?;
            one.finish()?;
            versions.push(RecordedVersion {
                changeset,
                cause,
                from,
                by,
            });
        }
        Ok(Self { versions, millis })
    }
}
