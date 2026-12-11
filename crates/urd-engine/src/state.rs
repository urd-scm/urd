//! The state of a repository in the metadata store: its keys, and the bytes of its values.
//!
//! The engine owns these prefixes of the keys of the metadata store, and no other (a store
//! of objects may keep its records under another, as `urd-local` keeps them under
//! `once/`):
//!
//! | Key | Value |
//! |---|---|
//! | [`FORMAT_KEY`], `engine/format` | [`FORMAT`], the ASCII bytes `1` |
//! | `ws/<name>` ([`workspace_key`]) | the head of the workspace ([`encode_head`]) |
//! | `wslog/<name>/`, then 8 bytes ([`log_prefix`]) | one move of the head ([`Move`]) |
//! | `idx/cs/`, then the 32 bytes of an id ([`index_key`]) | empty ([`INDEX_VALUE`]) |
//! | `ref/<name>` ([`ref_key`]) | the head of the ref and its rules ([`encode_ref`]) |
//! | `reflog/<name>`, the byte 0, then 8 bytes ([`ref_log_prefix`]) | one move of the ref ([`RefMove`]) |
//! | `refdir/<directory>` ([`ref_dir_key`]) | empty ([`DIR_VALUE`]): a ref's name is below it |
//! | `tag/<name>` ([`tag_key`]) | the tag ([`encode_tag`]), read whole, or only as far as its changeset ([`decode_tag_changeset`]) |
//! | `tagdir/<directory>` ([`tag_dir_key`]) | empty ([`DIR_VALUE`]): a tag's name is below it |
//! | `src/<source>` ([`source_key`]) | the declaration of the source ([`encode_declaration`]) |
//! | `map/<source>/`, then the bytes of an id ([`map_key`]) | the changeset the id became ([`encode_mapped`]) |
//!
//! A workspace's name has no `/` (see [`WorkspaceName`]), so the keys of one workspace
//! never start with those of another: `wslog/a/` is not a prefix of `wslog/a.b/`. Nor does
//! a source's name, which follows the same rule. The 8 bytes after the prefix of a log are
//! the revision of the transaction that appended the entry, big-endian, as
//! [`urd_meta::append_key`] writes them: the entries of a log sort in the order of their
//! transactions.
//!
//! A ref's name holds `/`, and one name may start another (`a` and `ab`, or `a` and `a/b`
//! once refs can be removed): the prefix of its log ends with [`NAME_END`], a byte no name
//! holds and that sorts before every byte a name holds, so that `reflog/a\0` starts the
//! keys of no other ref. A ref's own key is read whole, never as a prefix, and needs no
//! end: `ref/<name>` keys sort as their names.
//!
//! No name of a ref is the directory of another (`a` and `a/b`): making a ref puts a key
//! `refdir/<directory>` for each directory of its name, in the transaction that makes it,
//! on the conditions that no ref is named as one of those directories, and that no key
//! `refdir/<name>` says a ref is below its own name. So two refs made at once whose names
//! clash can't both be made: each transaction holds a condition the other's writes break.
//! Tags keep their own keys alike, under `tag/` and `tagdir/`.
//!
//! The declaration of a source is written once, by the first declaration, and its value
//! never changes. Each write of entries of its map puts it again, unchanged, on the
//! condition of its version: so its version is the version of the map, and two writes of
//! one map are one after the other, which keeps an entry from being written twice with two
//! changesets.
//!
//! Values are canonical CBOR (see [`urd_types::cbor`]): maps with small unsigned keys, a
//! field left out when it has no value. Decoding is strict: bytes that are not canonical,
//! a key of a map that is not known, a field of the wrong type and an unknown cause are
//! all refused with a [`StateError`] that names the key of the metadata store.

use std::collections::BTreeMap;
use std::fmt;

use urd_types::Hash;
use urd_types::cbor::{self, DecodeError, Value};
use urd_types::changeset::{Person, Timestamp};
use urd_types::id::ChangesetId;

use crate::{
    Annotation, Moves, RefName, RefRules, SourceId, SourceName, Tag, Tagger, WorkspaceName,
};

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

/// What the key of a ref starts with.
pub const REF_PREFIX: &[u8] = b"ref/";

/// What the key of a directory of refs starts with.
pub const REF_DIR_PREFIX: &[u8] = b"refdir/";

/// What the key of an entry of the log of a ref starts with.
pub const REF_LOG_PREFIX: &[u8] = b"reflog/";

/// What the key of a tag starts with.
pub const TAG_PREFIX: &[u8] = b"tag/";

/// What the key of a directory of tags starts with.
pub const TAG_DIR_PREFIX: &[u8] = b"tagdir/";

/// What the key of the declaration of a source starts with.
pub const SOURCE_PREFIX: &[u8] = b"src/";

/// What the key of an entry of the map of a source starts with.
pub const MAP_PREFIX: &[u8] = b"map/";

/// The byte that ends a ref's name in the prefix of its log: no name holds it, and it
/// sorts before every byte a name holds.
pub const NAME_END: u8 = 0;

/// The value of the key of a directory of refs or of tags: empty.
pub const DIR_VALUE: &[u8] = b"";

/// The key of the ref `name`: `ref/<name>`.
pub fn ref_key(name: &RefName) -> Vec<u8> {
    [REF_PREFIX, name.as_str().as_bytes()].concat()
}

/// The key that says a ref is named below the directory `dir`: `refdir/<dir>`.
pub fn ref_dir_key(dir: &str) -> Vec<u8> {
    [REF_DIR_PREFIX, dir.as_bytes()].concat()
}

/// The prefix of the log of the ref `name`: `reflog/<name>`, then [`NAME_END`]. Each
/// entry's key is it, followed by the revision of its transaction in 8 big-endian bytes.
pub fn ref_log_prefix(name: &RefName) -> Vec<u8> {
    [REF_LOG_PREFIX, name.as_str().as_bytes(), &[NAME_END]].concat()
}

/// The key of the tag `name`: `tag/<name>`.
pub fn tag_key(name: &RefName) -> Vec<u8> {
    [TAG_PREFIX, name.as_str().as_bytes()].concat()
}

/// The key that says a tag is named below the directory `dir`: `tagdir/<dir>`.
pub fn tag_dir_key(dir: &str) -> Vec<u8> {
    [TAG_DIR_PREFIX, dir.as_bytes()].concat()
}

/// The key of the declaration of the source `source`: `src/<source>`.
pub fn source_key(source: &SourceName) -> Vec<u8> {
    [SOURCE_PREFIX, source.as_str().as_bytes()].concat()
}

/// The prefix of the map of the source `source`: `map/<source>/`.
pub fn map_prefix(source: &SourceName) -> Vec<u8> {
    [MAP_PREFIX, source.as_str().as_bytes(), b"/"].concat()
}

/// The key of the entry of `id` in the map of the source `source`: `map/<source>/`, then
/// the bytes of the id.
pub fn map_key(source: &SourceName, id: &SourceId) -> Vec<u8> {
    [&map_prefix(source)[..], id.as_bytes()].concat()
}

/// The bytes of a ref at `head` with `rules`: the map `{0: id, 1: rules}`, the 32 bytes of
/// the id, and the rules a map `{0: how it moves}`: `0` only forward, `1` anywhere. Every
/// rule is written, its default too.
///
/// ```
/// use urd_engine::RefRules;
/// use urd_engine::state::{decode_ref, encode_ref};
/// use urd_types::Hash;
/// use urd_types::id::ChangesetId;
///
/// let head = ChangesetId::from_hash(Hash::from_bytes([1; 32]));
/// let bytes = encode_ref(head, RefRules::default());
/// assert_eq!(bytes[bytes.len() - 4..], [0x01, 0xa1, 0x00, 0x00]);
/// assert_eq!(decode_ref(b"ref/main", &bytes), Ok((head, RefRules::default())));
/// ```
pub fn encode_ref(head: ChangesetId, rules: RefRules) -> Vec<u8> {
    let moves = match rules.moves {
        Moves::Forward => 0,
        Moves::Anywhere => 1,
    };
    let rules = Value::Map(vec![(0, Value::Unsigned(moves))]);
    encode(&Value::Map(vec![(0, id_value(head)), (1, rules)]))
}

/// The head and the rules of a ref, from the bytes of its value at `key`: the reverse of
/// [`encode_ref`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_ref`] writes; a
/// rule this version does not know is [`StateProblem::UnknownRule`].
pub fn decode_ref(key: &[u8], bytes: &[u8]) -> Result<(ChangesetId, RefRules), StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let head = fields.required_id(0)?;
    let rules = match fields.take(1) {
        None => return Err(fields.error(StateProblem::MissingField(1))),
        Some(Value::Map(rules)) => decode_rules(&fields, rules)?,
        Some(_) => return Err(fields.error(StateProblem::Malformed(1))),
    };
    fields.finish()?;
    Ok((head, rules))
}

/// The rules of a ref, from the fields of their map.
fn decode_rules(fields: &Fields<'_>, rules: Vec<(u64, Value)>) -> Result<RefRules, StateError> {
    let mut rules = rules.into_iter();
    let moves = match rules.next() {
        Some((0, Value::Unsigned(0))) => Moves::Forward,
        Some((0, Value::Unsigned(1))) => Moves::Anywhere,
        Some((0, Value::Unsigned(_))) => return Err(fields.error(StateProblem::UnknownRule(0))),
        Some((0, _)) => return Err(fields.error(StateProblem::Malformed(1))),
        _ => return Err(fields.error(StateProblem::MissingRule(0))),
    };
    if let Some((key, _)) = rules.next() {
        return Err(fields.error(StateProblem::UnknownRule(key)));
    }
    Ok(RefRules { moves })
}

/// One move of a ref: an entry of its log.
///
/// Its bytes are the map `{0: before, 1: after, 2: time, 3: cause}`, as a workspace's
/// moves: the heads before and after the move, each the 32 bytes of an id, the one before
/// left out when the move made the ref; the time, in milliseconds since the Unix epoch; and
/// the cause, `0` for [`RefCause::Made`] and `1` for [`RefCause::Moved`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RefMove {
    /// The head before the move: none when the move made the ref.
    pub before: Option<ChangesetId>,
    /// The head after the move.
    pub after: ChangesetId,
    /// When it moved, in milliseconds since the Unix epoch, as the clock of the engine
    /// said. Clocks jump: the times of a log need not grow.
    pub millis: i64,
    /// Why it moved.
    pub cause: RefCause,
}

/// Why a ref moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RefCause {
    /// The ref was made, at the head after: the first entry of its log.
    Made,
    /// The ref was moved from the head before to the head after.
    Moved,
}

impl RefMove {
    /// The bytes of the move.
    pub fn encode(&self) -> Vec<u8> {
        let mut fields = Vec::new();
        if let Some(before) = self.before {
            fields.push((0, id_value(before)));
        }
        fields.push((1, id_value(self.after)));
        fields.push((2, Value::int(self.millis)));
        let cause = match self.cause {
            RefCause::Made => 0,
            RefCause::Moved => 1,
        };
        fields.push((3, Value::Unsigned(cause)));
        encode(&Value::Map(fields))
    }

    /// The move whose bytes are `bytes`, at `key`: the reverse of [`encode`](Self::encode).
    /// A move that made the ref has no head before; one that moved it has.
    ///
    /// # Errors
    ///
    /// A [`StateError`] naming `key` if `bytes` are not exactly what
    /// [`encode`](Self::encode) writes for a move.
    pub fn decode(key: &[u8], bytes: &[u8]) -> Result<Self, StateError> {
        let mut fields = Fields::decode(key, bytes)?;
        let before = fields.id(0)?;
        let after = fields.required_id(1)?;
        let millis = fields.millis(2)?;
        let cause = match fields.unsigned(3)? {
            0 => RefCause::Made,
            1 => RefCause::Moved,
            code => return Err(fields.error(StateProblem::UnknownCause(code))),
        };
        fields.finish()?;
        if (cause == RefCause::Made) != before.is_none() {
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

/// The bytes of a tag: the map `{0: id, 1: annotation}`, the annotation left out when there
/// is none. An annotation is the map `{0: tagger, 1: time, 2: message, 3: extra}`, as a
/// changeset keeps them: a person `{0: name, 1: email}`, a time `[milliseconds, offset in
/// minutes]`, a text, a list of `[text key, bytes]` sorted by key. The tagger's person and
/// time are both there or both left out, with no tagger; a text, a list and a person's name
/// or email are left out when empty.
pub fn encode_tag(tag: &Tag) -> Vec<u8> {
    let mut fields = vec![(0, id_value(tag.changeset))];
    if let Some(annotation) = &tag.annotation {
        fields.push((1, annotation_value(annotation)));
    }
    encode(&Value::Map(fields))
}

fn annotation_value(annotation: &Annotation) -> Value {
    let mut fields = Vec::new();
    if let Some(tagger) = &annotation.tagger {
        fields.push((0, person_value(&tagger.person)));
        fields.push((
            1,
            Value::Array(vec![
                Value::int(tagger.time.millis),
                Value::int(tagger.time.offset_minutes.into()),
            ]),
        ));
    }
    if !annotation.message.is_empty() {
        fields.push((2, Value::Text(annotation.message.clone())));
    }
    if !annotation.extra.is_empty() {
        let extra = annotation
            .extra
            .iter()
            .map(|(key, value)| {
                Value::Array(vec![Value::Text(key.clone()), Value::Bytes(value.clone())])
            })
            .collect();
        fields.push((3, Value::Array(extra)));
    }
    Value::Map(fields)
}

fn person_value(person: &Person) -> Value {
    let mut fields = Vec::new();
    if !person.name.is_empty() {
        fields.push((0, Value::Text(person.name.clone())));
    }
    if !person.email.is_empty() {
        fields.push((1, Value::Text(person.email.clone())));
    }
    Value::Map(fields)
}

/// The tag whose bytes, at `key`, are `bytes`: the reverse of [`encode_tag`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_tag`] writes: an
/// annotation that does not read as one is [`StateProblem::Malformed`], bytes that read but
/// are not the one encoding of what they hold (an empty field written, the keys of `extra`
/// out of order or twice) are [`StateProblem::NotCanonical`].
pub fn decode_tag(key: &[u8], bytes: &[u8]) -> Result<Tag, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let changeset = fields.required_id(0)?;
    let annotation = match fields.take(1) {
        None => None,
        Some(value) => {
            Some(decode_annotation(value).ok_or_else(|| fields.error(StateProblem::Malformed(1)))?)
        }
    };
    fields.finish()?;
    let tag = Tag {
        changeset,
        annotation,
    };
    if encode_tag(&tag) != bytes {
        return Err(fields.error(StateProblem::NotCanonical));
    }
    Ok(tag)
}

/// The head [`encode_tag`] writes before the 32 bytes of the changeset: a map, the key `0`,
/// and a byte string of 32 bytes, its length in the one byte that follows its head. The map's
/// head is `0xa1` for one field, `0xa2` for two.
const TAG_HEAD: [u8; 3] = [0x00, 0x58, 0x20];

/// Where the changeset ends in the bytes of a tag: the map's head, [`TAG_HEAD`], 32 bytes.
const TAG_ID_END: usize = 1 + TAG_HEAD.len() + Hash::LEN;

/// The changeset that the tag whose bytes, at `key`, are `bytes` names, read only as far as
/// it: what a caller that names changesets by their tags needs, without the annotation.
///
/// It checks that the bytes up to the changeset, and the first byte after it, are those
/// [`encode_tag`] writes: the head of a map of one field, the key `0`, a byte string of 32
/// bytes in its shortest form, the 32 bytes; then, for a map of one field, nothing more; for
/// a map of two, the key `1` and the head of a map. Canonical CBOR has one encoding of a
/// value, so a tag's value starts with these bytes and with no others: whatever
/// [`decode_tag`] reads, this reads the same changeset, from the same 32 bytes.
///
/// What it leaves to [`decode_tag`] is the annotation past its first byte: whether it is
/// whole, canonical, of known fields, and the last item of the value. A value damaged there
/// gives its changeset here, and is refused by the full read. That is sound for a name: the
/// changeset is read where the full read reads it, under the same rules, and nothing in an
/// annotation names a changeset. A value damaged before it is never read as a changeset.
///
/// ```
/// use urd_engine::Tag;
/// use urd_engine::state::{decode_tag_changeset, encode_tag};
/// use urd_types::Hash;
/// use urd_types::id::ChangesetId;
///
/// let changeset = ChangesetId::from_hash(Hash::from_bytes([7; 32]));
/// let bytes = encode_tag(&Tag { changeset, annotation: None });
/// assert_eq!(decode_tag_changeset(b"tag/v1", &bytes), Ok(changeset));
/// assert!(decode_tag_changeset(b"tag/v1", &bytes[..20]).is_err());
/// ```
///
/// # Errors
///
/// A [`StateError`] naming `key` if the head is not a tag's: [`StateProblem::NotAMap`] if
/// the value is not a map; [`StateProblem::MissingField`] if it has no field `0` first;
/// [`StateProblem::Malformed`] if that field is not 32 bytes, or a second field is not a
/// map; [`StateProblem::UnknownField`] if the second field is not `1`;
/// [`StateProblem::NotCanonical`] for a map of a head a tag never has; and
/// [`StateProblem::Cbor`] if the value ends too soon, or goes on after its one field. Where
/// [`decode_tag`] names a problem more precisely, this names it in these terms.
pub fn decode_tag_changeset(key: &[u8], bytes: &[u8]) -> Result<ChangesetId, StateError> {
    let error = |problem| StateError {
        key: key.to_vec(),
        problem,
    };
    let cut = || error(StateProblem::Cbor(DecodeError::UnexpectedEnd));
    let fields = match bytes.first() {
        None => return Err(cut()),
        Some(0xa1) => 1,
        Some(0xa2) => 2,
        Some(0xa0) => return Err(error(StateProblem::MissingField(0))),
        Some(head) if head >> 5 == 5 => return Err(error(StateProblem::NotCanonical)),
        Some(_) => return Err(error(StateProblem::NotAMap)),
    };
    let head = bytes.get(1..=TAG_HEAD.len()).ok_or_else(cut)?;
    if head[0] != TAG_HEAD[0] {
        return Err(error(StateProblem::MissingField(0)));
    }
    if head[1..] != TAG_HEAD[1..] {
        return Err(error(StateProblem::Malformed(0)));
    }
    let id = bytes
        .get(1 + TAG_HEAD.len()..TAG_ID_END)
        .and_then(|id| <[u8; Hash::LEN]>::try_from(id).ok())
        .ok_or_else(cut)?;
    let rest = &bytes[TAG_ID_END..];
    match (fields, rest) {
        (1, []) => {}
        (1, _) => return Err(error(StateProblem::Cbor(DecodeError::TrailingBytes))),
        // The annotation, a map: its first byte, of major type 5.
        (_, [0x01, annotation, ..]) if annotation >> 5 == 5 => {}
        (_, [0x01, _, ..]) => return Err(error(StateProblem::Malformed(1))),
        (_, [] | [0x01]) => return Err(cut()),
        (_, [other, ..]) => return Err(error(StateProblem::UnknownField(u64::from(*other)))),
    }
    Ok(ChangesetId::from_hash(Hash::from_bytes(id)))
}

/// The annotation of a tag, if `value` reads as one.
fn decode_annotation(value: Value) -> Option<Annotation> {
    let Value::Map(fields) = value else {
        return None;
    };
    let (mut person, mut time) = (None, None);
    let (mut message, mut extra) = (String::new(), BTreeMap::new());
    for (key, value) in fields {
        match (key, value) {
            (0, Value::Map(fields)) => person = Some(decode_person(fields)?),
            (1, Value::Array(time_fields)) => {
                let [millis, offset] = <[Value; 2]>::try_from(time_fields).ok()?;
                time = Some(Timestamp {
                    millis: signed(&millis)?,
                    offset_minutes: i16::try_from(signed(&offset)?).ok()?,
                });
            }
            (2, Value::Text(text)) => message = text,
            (3, Value::Array(items)) => {
                for item in items {
                    let Value::Array(pair) = item else {
                        return None;
                    };
                    let [Value::Text(key), Value::Bytes(value)] =
                        <[Value; 2]>::try_from(pair).ok()?
                    else {
                        return None;
                    };
                    extra.insert(key, value);
                }
            }
            _ => return None,
        }
    }
    // The tagger's person and time come together, or not at all.
    let tagger = match (person, time) {
        (Some(person), Some(time)) => Some(Tagger { person, time }),
        (None, None) => None,
        _ => return None,
    };
    Some(Annotation {
        tagger,
        message,
        extra,
    })
}

fn decode_person(fields: Vec<(u64, Value)>) -> Option<Person> {
    let mut person = Person {
        name: String::new(),
        email: String::new(),
    };
    for (key, value) in fields {
        match (key, value) {
            (0, Value::Text(name)) => person.name = name,
            (1, Value::Text(email)) => person.email = email,
            _ => return None,
        }
    }
    Some(person)
}

/// The integer `value`, if it is one of 64 bits.
fn signed(value: &Value) -> Option<i64> {
    match *value {
        Value::Unsigned(n) => i64::try_from(n).ok(),
        // `-1 - m`, which fits in an `i64` exactly when `m` does.
        Value::Negative(m) => i64::try_from(m).ok().map(|m| -1 - m),
        _ => None,
    }
}

/// The bytes of the declaration of a source whose configuration hashes to `config`: the map
/// `{0: the 32 bytes of the hash}`.
pub fn encode_declaration(config: Hash) -> Vec<u8> {
    encode(&Value::Map(vec![(
        0,
        Value::Bytes(config.as_bytes().to_vec()),
    )]))
}

/// The hash of the configuration a source was declared with, from the bytes of its
/// declaration at `key`: the reverse of [`encode_declaration`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_declaration`]
/// writes.
pub fn decode_declaration(key: &[u8], bytes: &[u8]) -> Result<Hash, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let config = fields.required_id(0)?;
    fields.finish()?;
    Ok(config.hash())
}

/// The bytes of an entry of a map, the changeset `id` an id became: the map `{0: id}`.
pub fn encode_mapped(id: ChangesetId) -> Vec<u8> {
    encode(&Value::Map(vec![(0, id_value(id))]))
}

/// The changeset of an entry of a map, from the bytes of its value at `key`: the reverse of
/// [`encode_mapped`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_mapped`] writes.
pub fn decode_mapped(key: &[u8], bytes: &[u8]) -> Result<ChangesetId, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let id = fields.required_id(0)?;
    fields.finish()?;
    Ok(id)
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
    /// The rules of a ref lack this rule: every rule is written.
    MissingRule(u64),
    /// The rules of a ref hold a rule this version does not know, or a value of it that
    /// this version does not know: a later version wrote them.
    UnknownRule(u64),
    /// The value reads, but is not the one encoding of what it holds: an empty field
    /// written, keys of a list out of order or twice.
    NotCanonical,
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
            StateProblem::MissingRule(key) => write!(f, "lacks its rule {key}"),
            StateProblem::UnknownRule(key) => {
                write!(f, "has a rule {key}, or a value of it, that is not known")
            }
            StateProblem::NotCanonical => f.write_str("is not the one encoding of what it holds"),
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

    /// The field `n`, which must be there, of the 32 bytes of an id.
    fn required_id(&mut self, n: u64) -> Result<ChangesetId, StateError> {
        self.id(n)?
            .ok_or_else(|| self.error(StateProblem::MissingField(n)))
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
