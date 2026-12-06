//! The state of a repository in the metadata store: its keys, and the bytes of its values.
//!
//! The engine owns four prefixes of the keys of the metadata store, and no other (a store
//! of objects may keep its records under another, as `urd-local` keeps them under
//! `once/`):
//!
//! | Key | Value |
//! |---|---|
//! | [`FORMAT_KEY`], `engine/format` | [`FORMAT`], the ASCII bytes `1` |
//! | `ws/<name>` ([`workspace_key`]) | the head of the workspace ([`encode_head`]) |
//! | `wslog/<name>/`, then 8 bytes ([`log_prefix`]) | one move of the head ([`Move`]) |
//! | `idx/cs/`, then the 32 bytes of an id ([`index_key`]) | empty ([`INDEX_VALUE`]) |
//!
//! A workspace's name has no `/` (see [`WorkspaceName`]), so the keys of one workspace
//! never start with those of another: `wslog/a/` is not a prefix of `wslog/a.b/`. The 8
//! bytes after the prefix of a log are the revision of the transaction that appended the
//! entry, big-endian, as [`urd_meta::append_key`] writes them: the entries of a log sort
//! in the order of their transactions.
//!
//! Values are canonical CBOR (see [`urd_types::cbor`]): maps with small unsigned keys, a
//! field left out when it has no value. Decoding is strict: bytes that are not canonical,
//! a key of a map that is not known, a field of the wrong type and an unknown cause are
//! all refused with a [`StateError`] that names the key of the metadata store.

use std::fmt;

use urd_types::Hash;
use urd_types::cbor::{self, DecodeError, Value};
use urd_types::id::ChangesetId;

use crate::WorkspaceName;

/// The key of the format of the engine's state.
pub const FORMAT_KEY: &[u8] = b"engine/format";

/// The value of [`FORMAT_KEY`] that this version writes and reads: the ASCII bytes `1`.
pub const FORMAT: &[u8] = b"1";

/// What the key of a workspace starts with.
pub const WORKSPACE_PREFIX: &[u8] = b"ws/";

/// What the key of an entry of the log of a workspace starts with.
pub const LOG_PREFIX: &[u8] = b"wslog/";

/// What the key of an entry of the index of changesets starts with.
pub const INDEX_PREFIX: &[u8] = b"idx/cs/";

/// The value of an entry of the index of changesets: empty. The metadata store takes an
/// empty value as a value.
pub const INDEX_VALUE: &[u8] = b"";

/// The key of the workspace `name`: `ws/<name>`.
pub fn workspace_key(name: &WorkspaceName) -> Vec<u8> {
    [WORKSPACE_PREFIX, name.as_str().as_bytes()].concat()
}

/// The prefix of the log of the workspace `name`: `wslog/<name>/`. Each entry's key is it,
/// followed by the revision of its transaction in 8 big-endian bytes.
pub fn log_prefix(name: &WorkspaceName) -> Vec<u8> {
    [LOG_PREFIX, name.as_str().as_bytes(), b"/"].concat()
}

/// The key of the entry of changeset `id` in the index of changesets: `idx/cs/`, then the
/// 32 bytes of the id.
pub fn index_key(id: ChangesetId) -> Vec<u8> {
    [INDEX_PREFIX, id.hash().as_bytes()].concat()
}

/// The bytes of a workspace whose head is `head`: the map `{0: id}`, with the 32 bytes of
/// the id, or the empty map when there is no head.
///
/// ```
/// use urd_engine::state::encode_head;
///
/// assert_eq!(encode_head(None), [0xa0]);
/// ```
pub fn encode_head(head: Option<ChangesetId>) -> Vec<u8> {
    let mut fields = Vec::new();
    if let Some(head) = head {
        fields.push((0, id_value(head)));
    }
    encode(&Value::Map(fields))
}

/// The head of a workspace, from the bytes of its value: the reverse of [`encode_head`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_head`] writes.
pub fn decode_head(key: &[u8], bytes: &[u8]) -> Result<Option<ChangesetId>, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let head = fields.id(0)?;
    fields.finish()?;
    Ok(head)
}

/// One move of the head of a workspace: an entry of its log.
///
/// Its bytes are the map `{0: before, 1: after, 2: time, 3: cause}`: the heads before and
/// after the move, each the 32 bytes of an id and left out when there was none; the time of
/// the move, in milliseconds since the Unix epoch (an integer, negative before it); and the
/// cause, `0` for [`Cause::Made`] and `1` for [`Cause::Created`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Move {
    /// The head before the move.
    pub before: Option<ChangesetId>,
    /// The head after the move.
    pub after: Option<ChangesetId>,
    /// When it moved, in milliseconds since the Unix epoch, as the clock of the engine
    /// said. Clocks jump: the times of a log need not grow.
    pub millis: i64,
    /// Why it moved.
    pub cause: Cause,
}

/// Why the head of a workspace moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cause {
    /// The workspace was made, with no head: the first entry of the log of the workspace a
    /// repository starts with. Neither head is there.
    Made,
    /// Changesets were created on it: the head after is the last of them.
    Created,
}

impl Cause {
    const fn code(self) -> u64 {
        match self {
            Self::Made => 0,
            Self::Created => 1,
        }
    }
}

impl Move {
    /// The bytes of the move.
    pub fn encode(&self) -> Vec<u8> {
        let mut fields = Vec::new();
        if let Some(before) = self.before {
            fields.push((0, id_value(before)));
        }
        if let Some(after) = self.after {
            fields.push((1, id_value(after)));
        }
        fields.push((2, Value::int(self.millis)));
        fields.push((3, Value::Unsigned(self.cause.code())));
        encode(&Value::Map(fields))
    }

    /// The move whose bytes are `bytes`, at `key`: the reverse of [`encode`](Self::encode).
    ///
    /// A move made by the start of a repository has no head, before or after; a move of
    /// created changesets has a head after.
    ///
    /// # Errors
    ///
    /// A [`StateError`] naming `key` if `bytes` are not exactly what
    /// [`encode`](Self::encode) writes for a move.
    pub fn decode(key: &[u8], bytes: &[u8]) -> Result<Self, StateError> {
        let mut fields = Fields::decode(key, bytes)?;
        let before = fields.id(0)?;
        let after = fields.id(1)?;
        let millis = fields.millis(2)?;
        let cause = match fields.unsigned(3)? {
            0 => Cause::Made,
            1 => Cause::Created,
            code => return Err(fields.error(StateProblem::UnknownCause(code))),
        };
        fields.finish()?;
        let consistent = match cause {
            Cause::Made => before.is_none() && after.is_none(),
            Cause::Created => after.is_some(),
        };
        if !consistent {
            return Err(fields.error(StateProblem::Inconsistent));
        }
        Ok(Self {
            before,
            after,
            millis,
            cause,
        })
    }
}

/// A value of the state that does not decode: its key, and what is wrong with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateError {
    /// The key of the metadata store whose value is wrong.
    pub key: Vec<u8>,
    /// What is wrong.
    pub problem: StateProblem,
}

/// What is wrong with a value of the state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateProblem {
    /// The bytes are not canonical CBOR.
    Cbor(DecodeError),
    /// The value is not a map.
    NotAMap,
    /// The map has a key that this version does not know.
    UnknownField(u64),
    /// A field that must be there is not.
    MissingField(u64),
    /// A field is not of its type: an id that is not 32 bytes, a time that is not an
    /// integer of 64 bits, a cause that is not an unsigned integer.
    Malformed(u64),
    /// A cause that this version does not know.
    UnknownCause(u64),
    /// A move whose heads do not fit its cause.
    Inconsistent,
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the value of \"{}\" ", self.key.escape_ascii())?;
        match self.problem {
            StateProblem::Cbor(error) => write!(f, "is not canonical CBOR: {error}"),
            StateProblem::NotAMap => f.write_str("is not a map"),
            StateProblem::UnknownField(key) => write!(f, "has an unknown field, {key}"),
            StateProblem::MissingField(key) => write!(f, "lacks its field {key}"),
            StateProblem::Malformed(key) => write!(f, "has a field {key} of the wrong type"),
            StateProblem::UnknownCause(code) => write!(f, "has an unknown cause, {code}"),
            StateProblem::Inconsistent => f.write_str("has heads that do not fit its cause"),
        }
    }
}

impl std::error::Error for StateError {}

fn id_value(id: ChangesetId) -> Value {
    Value::Bytes(id.hash().as_bytes().to_vec())
}

fn encode(value: &Value) -> Vec<u8> {
    match cbor::encode(value) {
        Ok(bytes) => bytes,
        // The values above are maps of a few fields in increasing order, one level deep.
        Err(error) => unreachable!("a value of the state does not encode: {error}"),
    }
}

/// The fields of a map being decoded, taken one at a time in increasing order.
struct Fields<'a> {
    key: &'a [u8],
    fields: std::iter::Peekable<std::vec::IntoIter<(u64, Value)>>,
}

impl<'a> Fields<'a> {
    fn decode(key: &'a [u8], bytes: &[u8]) -> Result<Self, StateError> {
        let error = |problem| StateError {
            key: key.to_vec(),
            problem,
        };
        match cbor::decode(bytes) {
            Ok(Value::Map(fields)) => Ok(Self {
                key,
                fields: fields.into_iter().peekable(),
            }),
            Ok(_) => Err(error(StateProblem::NotAMap)),
            Err(cbor) => Err(error(StateProblem::Cbor(cbor))),
        }
    }

    fn error(&self, problem: StateProblem) -> StateError {
        StateError {
            key: self.key.to_vec(),
            problem,
        }
    }

    /// The field `n`, if the map has it. Keys are strictly increasing in canonical CBOR, so
    /// a key below `n` that was not taken is unknown, and is found by [`finish`].
    fn take(&mut self, n: u64) -> Option<Value> {
        let (key, _) = self.fields.peek()?;
        if *key != n {
            return None;
        }
        self.fields.next().map(|(_, value)| value)
    }

    fn id(&mut self, n: u64) -> Result<Option<ChangesetId>, StateError> {
        match self.take(n) {
            None => Ok(None),
            Some(Value::Bytes(bytes)) => match <[u8; Hash::LEN]>::try_from(bytes) {
                Ok(bytes) => Ok(Some(ChangesetId::from_hash(Hash::from_bytes(bytes)))),
                Err(_) => Err(self.error(StateProblem::Malformed(n))),
            },
            Some(_) => Err(self.error(StateProblem::Malformed(n))),
        }
    }

    fn millis(&mut self, n: u64) -> Result<i64, StateError> {
        let millis = match self.take(n) {
            None => return Err(self.error(StateProblem::MissingField(n))),
            Some(Value::Unsigned(n)) => i64::try_from(n).ok(),
            // `-1 - m`, which fits in an `i64` exactly when `m` does.
            Some(Value::Negative(m)) => i64::try_from(m).ok().map(|m| -1 - m),
            Some(_) => None,
        };
        millis.ok_or_else(|| self.error(StateProblem::Malformed(n)))
    }

    fn unsigned(&mut self, n: u64) -> Result<u64, StateError> {
        match self.take(n) {
            None => Err(self.error(StateProblem::MissingField(n))),
            Some(Value::Unsigned(value)) => Ok(value),
            Some(_) => Err(self.error(StateProblem::Malformed(n))),
        }
    }

    /// Fails if a field was not taken: a key this version does not know, or one out of
    /// place.
    fn finish(&mut self) -> Result<(), StateError> {
        match self.fields.next() {
            None => Ok(()),
            Some((key, _)) => Err(self.error(StateProblem::UnknownField(key))),
        }
    }
}
