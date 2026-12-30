//! Changesets: the unit of history.
//!
//! A [`Changeset`] is its parents, its metadata, and the files it changes **relative to its
//! first parent**. It never names a tree: the tree of a changeset is the tree of its first
//! parent with the file changes applied, and is derived. That holds for merges too, whose
//! file changes list every path where the result differs from the first parent.
//!
//! # Rules
//!
//! Checked by [`Changeset::validate`], and when decoding:
//!
//! - parents are distinct;
//! - a copy's source changeset is one of the parents;
//! - no changed path is inside another changed path, unless the outer one is deleted (a file
//!   replaced by a directory: delete `a`, add `a/b`);
//! - inline file changes fit in [`LIMIT`] bytes (see below).
//!
//! What needs the rest of the repository (parents and contents exist, sizes match, the
//! paths are portable) is checked by the engine. The rules on a sharded list of file changes
//! need its nodes: [`check_file_changes`] checks them, and [`FileChangeRules`] checks them on
//! any stream of changes.
//!
//! # Long lists of file changes
//!
//! The file changes of a changeset ([`FileChanges`]) are **inline**, in field 6, when the
//! sizes of their items (the encodings of their `[path, change]`) sum to at most
//! [`LIMIT`]. A longer list is **sharded**: cut into nodes by the rule
//! of [`shard`](crate::shard), with paths as keys. Field 6 is then absent, and field 12 holds
//! the id of the top node, a [`FileChangeList`]. A changeset holds field 6 or field 12, never
//! both ([`ChangesetError::InlineAndSharded`]), and neither when it changes no file.
//!
//! Every node of a sharded list is a [`FileChangeList`] (tag `0x11`, `{0: [items], 1:
//! level}`): the top node and the nodes below it have the same type, since each is the list
//! of the changes below it. At level 0 an item is a change, `[path, change]`, as in field 6;
//! above, a pointer, `[first path, node id, count, size]`, `count` being the number of
//! changes below it and `size` the sum of their sizes ([`file_change_size`]). Nodes are
//! sorted by path, in the order of [`RepoPath`]; the key of the boundary hash is the path's
//! text. Nodes hash in their own domain ([`FileChangeListId`]).
//!
//! A node decodes alone as [`shard`](crate::shard) says, and also refuses two neighbours of
//! which the first is changed, not deleted, and contains the second. The top node of a
//! sharded list is a node of pointers, at least two, which carry more than [`LIMIT`] bytes of
//! changes: a reader checks that, since a node below the top may have one pointer and few
//! changes.
//!
//! **The patch id** is what a changeset does, wherever it sits in history
//! ([`FileChanges::patch_id`]): the hash of its changes, each written as a list writes it,
//! but for the changeset of a copy's source, written as the place of that parent among the
//! parents, so that a clean rebase keeps it. Of an inline list, the list so written: without
//! a copy, its encoding, as it always was. Of a sharded list, the byte `0x11`, the tag of a
//! node, then its changes so written, one after the other: an encoded list starts with a
//! CBOR array head, so the two can't collide.
//!
//! # Encoding
//!
//! A map with these keys; each field is omitted when empty (see [`object`]):
//!
//! | Key | Field          | Value                                            |
//! |----:|----------------|--------------------------------------------------|
//! | 0   | `parents`      | list of 32-byte ids, in order                    |
//! | 1   | `author`       | person: map {0: name, 1: email}                  |
//! | 2   | `author_time`  | timestamp: `[milliseconds, offset in minutes]`   |
//! | 3   | `committer`    | person                                           |
//! | 4   | `commit_time`  | timestamp                                        |
//! | 5   | `message`      | text                                             |
//! | 6   | `file_changes` | list of `[path, change]`, sorted by path         |
//! | 7   | `change_id`    | 16 bytes                                         |
//! | 8   | `provenance`   | map (see [`Provenance`])                         |
//! | 9   | `snapshot`     | `true`                                           |
//! | 10  | `extra`        | list of `[text key, bytes]`, sorted by key       |
//! | 11  | `signature`    | map {0: scheme, 1: bytes}                        |
//! | 12  | `file_changes` | the id of the top node of a sharded list         |
//!
//! A file change is a map {0: content id, 1: size, 2: kind, 3: `[path, changeset id]` of a
//! copy's source}, the empty map for a deletion, or {4: conflict id} for a conflict (see
//! [`conflict`](crate::conflict)), that key alone. Kinds: 0 regular, 1 executable,
//! 2 symlink.
//!
//! [`object`]: crate::object

mod list;
mod patch;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::Hash;
use crate::cbor::{self, Reader, Value};
use crate::id::{
    ChangeId, ChangesetId, ChangesetKind, ConflictId, ContentId, FileChangeListId, PatchId,
};
use crate::object::{self, Object, ObjectError, ObjectType};
use crate::path::RepoPath;
use crate::schema::{self, MapBuilder, MapReader};
use crate::shard::{Fetch, FetchError, LIMIT, ReadError};

pub use list::{
    AsyncFileChangeEntries, BuiltFileChanges, FileChangeEntries, FileChangeList, FileChangePointer,
    FileChangeRules, FileChanges, FileChangesBuilder, check_file_changes, check_file_changes_async,
    file_change_size, file_changes, file_changes_after, file_changes_after_async,
    file_changes_async, lookup_file_change, lookup_file_change_async,
};
#[cfg(test)]
pub(crate) use list::{FileChangeMap, check_file_changes_with, check_nesting};

/// A changeset. See the [module documentation](self).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Changeset {
    /// The parents, in order. The first one is *the* first parent, which the file changes
    /// are relative to. None for the first changeset of a history.
    pub parents: Vec<ChangesetId>,
    /// Who wrote the change.
    pub author: Person,
    /// When it was written.
    pub author_time: Timestamp,
    /// Who made this changeset, if not the author: usually the server, when it rebases or
    /// lands a change.
    pub committer: Option<Person>,
    /// When this changeset was made, if not at the author time.
    pub commit_time: Option<Timestamp>,
    /// The description.
    pub message: String,
    /// The files changed relative to the first parent, by path: inline, or a sharded list.
    pub file_changes: FileChanges,
    /// The logical change this changeset is a version of, kept across rebases.
    pub change_id: Option<ChangeId>,
    /// Which agent, model and session produced the change, if one did.
    pub provenance: Option<Provenance>,
    /// An automatic snapshot of a working copy, never landed.
    pub snapshot: bool,
    /// Namespaced extra data, such as `import.git.sha1`.
    pub extra: BTreeMap<String, Vec<u8>>,
    /// A signature over [`signing_bytes`](Self::signing_bytes).
    pub signature: Option<Signature>,
}

/// A person: an author or committer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Person {
    /// The display name.
    pub name: String,
    /// The email address.
    pub email: String,
}

/// A point in time, with the time zone it was recorded in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Timestamp {
    /// Milliseconds since the Unix epoch, UTC.
    pub millis: i64,
    /// The offset of the local time zone from UTC, in minutes.
    pub offset_minutes: i16,
}

/// What a changeset does to one path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileChange {
    /// The path now holds this file.
    Change {
        /// The file's contents.
        content: ContentId,
        /// The size of the contents in bytes.
        size: u64,
        /// What kind of file it is.
        kind: FileKind,
        /// Where the file was copied or moved from, if known: a path in one of the parents.
        copy_from: Option<(RepoPath, ChangesetId)>,
    },
    /// The path no longer holds a file.
    Delete,
    /// The path holds a conflict: the sides of a merge disagree there, and the conflict
    /// names what each holds. A changeset with one lives in a workspace alone, until it is
    /// resolved; no ref takes it.
    Conflict {
        /// The conflict.
        conflict: ConflictId,
    },
}

/// The kind of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileKind {
    /// A regular file.
    Regular,
    /// A regular file with the executable bit.
    Executable,
    /// A symbolic link; the contents are its target.
    Symlink,
}

impl FileKind {
    /// The number this kind is encoded as.
    pub(crate) const fn code(self) -> u64 {
        match self {
            Self::Regular => 0,
            Self::Executable => 1,
            Self::Symlink => 2,
        }
    }

    /// The kind encoded as `code`.
    pub(crate) const fn from_code(code: u64) -> Option<Self> {
        match code {
            0 => Some(Self::Regular),
            1 => Some(Self::Executable),
            2 => Some(Self::Symlink),
            _ => None,
        }
    }
}

/// Who produced a change, when it was an AI agent.
///
/// Encoded as a map: {0: agent, 1: model, 2: session, 3: on-behalf-of person, 4: transcript
/// content id, 5: extra}.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Provenance {
    /// The agent and its version, such as `my-agent/3.1`.
    pub agent: String,
    /// The model, if known.
    pub model: Option<String>,
    /// An opaque session or run id.
    pub session: Option<String>,
    /// The person the agent worked for, if any.
    pub on_behalf_of: Option<Person>,
    /// A stored transcript or trace of the session.
    pub transcript: Option<ContentId>,
    /// Namespaced extra data.
    pub extra: BTreeMap<String, Vec<u8>>,
}

/// A signature of a changeset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    /// How `bytes` were made.
    pub scheme: SignatureScheme,
    /// The signature itself.
    pub bytes: Vec<u8>,
}

/// A signature scheme.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SignatureScheme {
    /// An SSH signature (`sshsig`), in its binary form.
    SshSig,
}

impl SignatureScheme {
    const fn code(self) -> u64 {
        match self {
            Self::SshSig => 0,
        }
    }

    const fn from_code(code: u64) -> Option<Self> {
        match code {
            0 => Some(Self::SshSig),
            _ => None,
        }
    }
}

/// A rule of changesets that a changeset breaks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChangesetError {
    /// The same parent is listed twice.
    DuplicateParent(ChangesetId),
    /// `path` is changed (not deleted), and so is `descendant`, inside it.
    PathConflict {
        /// The outer path.
        path: RepoPath,
        /// A changed path inside it.
        descendant: RepoPath,
    },
    /// The change at `path` is copied from a changeset that is not a parent.
    CopyFromNotParent {
        /// The path of the copy.
        path: RepoPath,
    },
    /// File changes both inline (field 6) and sharded (field 12).
    InlineAndSharded,
    /// Inline file changes whose items take more than [`LIMIT`] bytes: a list this long is
    /// sharded.
    InlineTooLarge {
        /// The sum of the sizes of the items.
        size: usize,
    },
}

impl fmt::Display for ChangesetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateParent(id) => write!(f, "parent {id} is listed twice"),
            Self::PathConflict { path, descendant } => write!(
                f,
                "`{path}` is changed and so is `{descendant}` inside it; only a deleted path \
                 can contain changes"
            ),
            Self::CopyFromNotParent { path } => {
                write!(
                    f,
                    "`{path}` is copied from a changeset that is not a parent"
                )
            }
            Self::InlineAndSharded => f.write_str("file changes both inline and sharded"),
            Self::InlineTooLarge { size } => write!(
                f,
                "inline file changes of {size} bytes, more than {LIMIT}: a list this long is \
                 sharded"
            ),
        }
    }
}

impl std::error::Error for ChangesetError {}

// The keys of a changeset's fields.
const PARENTS: u64 = 0;
const AUTHOR: u64 = 1;
const AUTHOR_TIME: u64 = 2;
const COMMITTER: u64 = 3;
const COMMIT_TIME: u64 = 4;
const MESSAGE: u64 = 5;
const FILE_CHANGES: u64 = 6;
const CHANGE_ID: u64 = 7;
const PROVENANCE: u64 = 8;
const SNAPSHOT: u64 = 9;
const EXTRA: u64 = 10;
const SIGNATURE: u64 = 11;
const FILE_CHANGE_LIST: u64 = 12;

/// The key of a file change that names a conflict: the only one it has.
const CONFLICT: u64 = 4;

/// What a file change with a conflict's id and other fields is.
const CONFLICT_ALONE: &str = "file change: a conflict's id goes alone";

impl Changeset {
    /// A changeset by `author` at `author_time`, with no parents, no changes, and every
    /// other field empty.
    pub fn new(author: Person, author_time: Timestamp) -> Self {
        Self {
            parents: Vec::new(),
            author,
            author_time,
            committer: None,
            commit_time: None,
            message: String::new(),
            file_changes: FileChanges::default(),
            change_id: None,
            provenance: None,
            snapshot: false,
            extra: BTreeMap::new(),
            signature: None,
        }
    }

    /// Checks the rules of changesets (see the [module documentation](self)). The rules on
    /// sharded file changes need their nodes: see [`check_file_changes`].
    ///
    /// # Errors
    ///
    /// The first rule broken: parents first, then inline paths in order, then the size of
    /// the inline list.
    pub fn validate(&self) -> Result<(), ChangesetError> {
        let mut parents = BTreeSet::new();
        for &parent in &self.parents {
            if !parents.insert(parent) {
                return Err(ChangesetError::DuplicateParent(parent));
            }
        }

        if let FileChanges::Inline(changes) = &self.file_changes {
            let mut rules = FileChangeRules::new(&self.parents);
            let mut size = 0;
            for (path, change) in changes {
                rules.check(path, change)?;
                size += file_change_size(path, change);
            }
            if size > LIMIT {
                return Err(ChangesetError::InlineTooLarge { size });
            }
        }
        Ok(())
    }

    /// What this changeset does, apart from where it sits in history and its metadata: the
    /// hash of its file changes, each copy's source written by its parent's place among the
    /// parents, the nodes of a sharded list read with `read`. See
    /// [`FileChanges::patch_id`].
    ///
    /// A clean rebase keeps it: the same changes onto other parents, each copy from the
    /// parent at the same place. Any change to the files, including one made by a merge,
    /// gives another.
    ///
    /// # Errors
    ///
    /// A [`ReadError`] if the changes are sharded and `read` doesn't give their nodes, or
    /// gives wrong ones.
    pub fn patch_id<R: FnMut(Hash) -> Option<Vec<u8>>>(
        &self,
        read: R,
    ) -> Result<PatchId, ReadError> {
        self.file_changes.patch_id(&self.parents, read)
    }

    /// The patch id, as [`patch_id`](Self::patch_id) gives it, the nodes of a sharded list
    /// read from a store that may wait.
    ///
    /// # Errors
    ///
    /// [`FetchError::Fetch`] if the store fails, [`FetchError::Read`] if a node is missing
    /// or wrong.
    pub async fn patch_id_async<F: Fetch>(
        &self,
        fetch: F,
    ) -> Result<PatchId, FetchError<F::Error>> {
        self.file_changes.patch_id_async(&self.parents, fetch).await
    }

    /// The bytes a signature covers: the encoding of this changeset without its signature.
    pub fn signing_bytes(&self) -> Vec<u8> {
        object::encode(Self::TYPE, &self.value(false))
    }

    fn value(&self, with_signature: bool) -> Value {
        let parents = self.parents.iter().map(|p| schema::hash_value(p.hash()));
        let signature = self.signature.as_ref().filter(|_| with_signature);
        let (inline, sharded) = match &self.file_changes {
            FileChanges::Inline(changes) => (file_changes_value(changes), None),
            FileChanges::Sharded(top) => (Vec::new(), Some(schema::hash_value(top.hash()))),
        };
        MapBuilder::new()
            .list(PARENTS, parents.collect())
            .field(AUTHOR, self.author.value())
            .field(AUTHOR_TIME, self.author_time.value())
            .optional(COMMITTER, self.committer.as_ref().map(Person::value))
            .optional(COMMIT_TIME, self.commit_time.as_ref().map(Timestamp::value))
            .text(MESSAGE, &self.message)
            .list(FILE_CHANGES, inline)
            .optional(
                CHANGE_ID,
                self.change_id
                    .map(|id| Value::Bytes(id.as_bytes().to_vec())),
            )
            .optional(PROVENANCE, self.provenance.as_ref().map(Provenance::value))
            .flag(SNAPSHOT, self.snapshot)
            .list(EXTRA, schema::extra_value(&self.extra))
            .optional(SIGNATURE, signature.map(Signature::value))
            .optional(FILE_CHANGE_LIST, sharded)
            .build()
    }

    fn from_value(value: Value) -> Result<Self, ObjectError> {
        let mut map = MapReader::new(value, "changeset")?;
        let parents = map.list(PARENTS, "changeset parents", |p| {
            schema::hash(p, "changeset parent").map(ChangesetId::from_hash)
        })?;
        let author = Person::from_value(map.required(AUTHOR)?)?;
        let author_time = Timestamp::from_value(map.required(AUTHOR_TIME)?)?;
        let committer = map
            .optional(COMMITTER)?
            .map(Person::from_value)
            .transpose()?;
        let commit_time = map
            .optional(COMMIT_TIME)?
            .map(Timestamp::from_value)
            .transpose()?;
        let message = map.text(MESSAGE, "changeset message")?;
        let inline: BTreeMap<_, _> = map
            .list(FILE_CHANGES, "file changes", file_change_entry)?
            .into_iter()
            .collect();
        let change_id = map
            .optional(CHANGE_ID)?
            .map(|id| schema::fixed_bytes(id, "change id").map(ChangeId::from_bytes))
            .transpose()?;
        let provenance = map
            .optional(PROVENANCE)?
            .map(Provenance::from_value)
            .transpose()?;
        let snapshot = map.flag(SNAPSHOT, "snapshot flag")?;
        let extra = map
            .list(EXTRA, "changeset extra", |e| {
                schema::extra_entry(e, "changeset extra")
            })?
            .into_iter()
            .collect();
        let signature = map
            .optional(SIGNATURE)?
            .map(Signature::from_value)
            .transpose()?;
        let sharded = map
            .optional(FILE_CHANGE_LIST)?
            .map(|top| schema::hash(top, "file change list id").map(FileChangeListId::from_hash))
            .transpose()?;
        map.finish()?;
        let file_changes = match sharded {
            None => FileChanges::Inline(inline),
            Some(top) if inline.is_empty() => FileChanges::Sharded(top),
            Some(_) => return Err(ChangesetError::InlineAndSharded.into()),
        };
        Ok(Self {
            parents,
            author,
            author_time,
            committer,
            commit_time,
            message,
            file_changes,
            change_id,
            provenance,
            snapshot,
            extra,
            signature,
        })
    }
}

impl Object for Changeset {
    const TYPE: ObjectType = ObjectType::Changeset;
    type Kind = ChangesetKind;

    fn to_bytes(&self) -> Vec<u8> {
        object::encode(Self::TYPE, &self.value(true))
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, ObjectError> {
        let changeset = object::decode(bytes, Self::from_value)?;
        changeset.validate()?;
        Ok(changeset)
    }
}

fn file_changes_value(changes: &BTreeMap<RepoPath, FileChange>) -> Vec<Value> {
    changes
        .iter()
        .map(|(path, change)| file_change_value(path, change))
        .collect()
}

/// The encoding of one file change: `[path, change]`.
fn file_change_value(path: &RepoPath, change: &FileChange) -> Value {
    Value::Array(vec![path_value(path), change.value()])
}

/// Writes one file change, `[path, change]`, straight to bytes: what encoding
/// [`file_change_value`] writes.
fn write_file_change(out: &mut Vec<u8>, path: &RepoPath, change: &FileChange) {
    cbor::write_array(out, 2);
    cbor::write_text(out, path.as_str());
    change.write(out);
}

/// The length of one file change written: its size as an item, computed from its parts.
fn file_change_len(path: &RepoPath, change: &FileChange) -> usize {
    cbor::head_len(2) + cbor::text_len(path.as_str().len()) + change.written_len()
}

pub(crate) fn file_change_entry(value: Value) -> Result<(RepoPath, FileChange), ObjectError> {
    let [path, change] = schema::tuple(value, "file change entry")?;
    Ok((
        path_from_value(path, "file change path")?,
        FileChange::from_value(change)?,
    ))
}

fn path_value(path: &RepoPath) -> Value {
    Value::Text(path.as_str().to_owned())
}

fn path_from_value(value: Value, what: &'static str) -> Result<RepoPath, ObjectError> {
    Ok(RepoPath::new(schema::text(value, what)?)?)
}

/// Reads a path straight from its bytes.
fn read_path(reader: &mut Reader<'_>, what: &'static str) -> Result<RepoPath, ObjectError> {
    Ok(RepoPath::new(schema::read_text(reader, what)?)?)
}

impl Person {
    fn value(&self) -> Value {
        MapBuilder::new()
            .text(0, &self.name)
            .text(1, &self.email)
            .build()
    }

    fn from_value(value: Value) -> Result<Self, ObjectError> {
        let mut map = MapReader::new(value, "person")?;
        let name = map.text(0, "person name")?;
        let email = map.text(1, "person email")?;
        map.finish()?;
        Ok(Self { name, email })
    }
}

impl Timestamp {
    fn value(&self) -> Value {
        Value::Array(vec![
            Value::int(self.millis),
            Value::int(self.offset_minutes.into()),
        ])
    }

    fn from_value(value: Value) -> Result<Self, ObjectError> {
        const WHAT: &str = "timestamp";
        let [millis, offset] = schema::tuple(value, WHAT)?;
        Ok(Self {
            millis: schema::signed(&millis, WHAT)?,
            offset_minutes: schema::signed(&offset, WHAT)?
                .try_into()
                .map_err(|_| ObjectError::Malformed(WHAT))?,
        })
    }
}

impl FileChange {
    fn value(&self) -> Value {
        match self {
            Self::Delete => Value::Map(Vec::new()),
            Self::Conflict { conflict } => MapBuilder::new()
                .field(CONFLICT, schema::hash_value(conflict.hash()))
                .build(),
            Self::Change {
                content,
                size,
                kind,
                copy_from,
            } => MapBuilder::new()
                .field(0, schema::hash_value(content.hash()))
                .field(1, Value::Unsigned(*size))
                .field(2, Value::Unsigned(kind.code()))
                .optional(
                    3,
                    copy_from.as_ref().map(|(path, source)| {
                        Value::Array(vec![path_value(path), schema::hash_value(source.hash())])
                    }),
                )
                .build(),
        }
    }

    /// Writes the change straight to bytes, as [`value`](Self::value) encodes: the empty
    /// map for a deletion, field 4 alone for a conflict, else the fields 0 to 2, and 3 for a
    /// copy.
    fn write(&self, out: &mut Vec<u8>) {
        self.write_with(out, |out, source| schema::write_hash(out, &source.hash()));
    }

    /// Writes the change as [`write`](Self::write) does, but for the changeset of a copy's
    /// source, which `source` writes.
    fn write_with(&self, out: &mut Vec<u8>, source: impl FnOnce(&mut Vec<u8>, &ChangesetId)) {
        match self {
            Self::Delete => cbor::write_map(out, 0),
            Self::Conflict { conflict } => {
                cbor::write_map(out, 1);
                cbor::write_unsigned(out, CONFLICT);
                schema::write_hash(out, &conflict.hash());
            }
            Self::Change {
                content,
                size,
                kind,
                copy_from,
            } => {
                cbor::write_map(out, if copy_from.is_some() { 4 } else { 3 });
                cbor::write_unsigned(out, 0);
                schema::write_hash(out, &content.hash());
                cbor::write_unsigned(out, 1);
                cbor::write_unsigned(out, *size);
                cbor::write_unsigned(out, 2);
                cbor::write_unsigned(out, kind.code());
                if let Some((path, changeset)) = copy_from {
                    cbor::write_unsigned(out, 3);
                    cbor::write_array(out, 2);
                    cbor::write_text(out, path.as_str());
                    source(out, changeset);
                }
            }
        }
    }

    /// The length of the change written, computed from its parts.
    fn written_len(&self) -> usize {
        match self {
            Self::Delete => cbor::head_len(0),
            Self::Conflict { .. } => {
                cbor::head_len(1) + cbor::unsigned_len(CONFLICT) + schema::HASH_LEN
            }
            Self::Change {
                size,
                kind,
                copy_from,
                ..
            } => {
                let copy = copy_from.as_ref().map_or(0, |(path, _)| {
                    cbor::unsigned_len(3)
                        + cbor::head_len(2)
                        + cbor::text_len(path.as_str().len())
                        + schema::HASH_LEN
                });
                let fields = if copy_from.is_some() { 4 } else { 3 };
                cbor::head_len(fields)
                    + cbor::unsigned_len(0)
                    + schema::HASH_LEN
                    + cbor::unsigned_len(1)
                    + cbor::unsigned_len(*size)
                    + cbor::unsigned_len(2)
                    + cbor::unsigned_len(kind.code())
                    + copy
            }
        }
    }

    fn from_value(value: Value) -> Result<Self, ObjectError> {
        if value == Value::Map(Vec::new()) {
            return Ok(Self::Delete);
        }
        if let Value::Map(fields) = &value
            && let [(CONFLICT, id)] = fields.as_slice()
        {
            let id = schema::hash(id.clone(), "file change conflict id")?;
            return Ok(Self::Conflict {
                conflict: ConflictId::from_hash(id),
            });
        }
        let mut map = MapReader::new(value, "file change")?;
        let content = schema::hash(map.required(0)?, "file content id")?;
        let size = schema::unsigned(&map.required(1)?, "file size")?;
        let kind = schema::unsigned(&map.required(2)?, "file kind")?;
        let kind = FileKind::from_code(kind).ok_or(ObjectError::Malformed("file kind"))?;
        let copy_from = map
            .optional(3)?
            .map(|value| {
                let [path, source] = schema::tuple(value, "copy source")?;
                Ok::<_, ObjectError>((
                    path_from_value(path, "copy source path")?,
                    ChangesetId::from_hash(schema::hash(source, "copy source changeset")?),
                ))
            })
            .transpose()?;
        // A conflict's id goes alone.
        if map.optional(CONFLICT)?.is_some() {
            return Err(ObjectError::Malformed(CONFLICT_ALONE));
        }
        map.finish()?;
        Ok(Self::Change {
            content: ContentId::from_hash(content),
            size,
            kind,
            copy_from,
        })
    }

    /// Reads a change straight from its bytes, as [`from_value`](Self::from_value) reads it
    /// from a value: the empty map, field 4 alone, or the fields 0 to 2 and maybe 3, in
    /// order, each once, each of its type.
    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, ObjectError> {
        const WHAT: &str = "file change";
        let fields = schema::read_map(reader, WHAT)?;
        if fields == 0 {
            return Ok(Self::Delete);
        }
        let (mut content, mut size, mut kind, mut copy_from) = (None, None, None, None);
        let mut conflict = None;
        let mut previous = None;
        for _ in 0..fields {
            let key = schema::read_key(reader, previous)?;
            previous = Some(key);
            match key {
                0 => content = Some(schema::read_hash(reader, "file content id")?),
                1 => size = Some(schema::read_unsigned(reader, "file size")?),
                2 => {
                    let code = schema::read_unsigned(reader, "file kind")?;
                    kind =
                        Some(FileKind::from_code(code).ok_or(ObjectError::Malformed("file kind"))?);
                }
                3 => {
                    const SOURCE: &str = "copy source";
                    if schema::read_array(reader, SOURCE)? != 2 {
                        return Err(ObjectError::Malformed(SOURCE));
                    }
                    let path = read_path(reader, "copy source path")?;
                    let source = schema::read_hash(reader, "copy source changeset")?;
                    copy_from = Some((path, ChangesetId::from_hash(source)));
                }
                CONFLICT => {
                    let id = schema::read_hash(reader, "file change conflict id")?;
                    conflict = Some(ConflictId::from_hash(id));
                }
                _ => return Err(ObjectError::UnknownField { what: WHAT, key }),
            }
        }
        if let Some(conflict) = conflict {
            // Its key alone: the only field, as the map of one field the value form takes.
            if fields != 1 {
                return Err(ObjectError::Malformed(CONFLICT_ALONE));
            }
            return Ok(Self::Conflict { conflict });
        }
        let missing = |key| ObjectError::MissingField { what: WHAT, key };
        Ok(Self::Change {
            content: ContentId::from_hash(content.ok_or_else(|| missing(0))?),
            size: size.ok_or_else(|| missing(1))?,
            kind: kind.ok_or_else(|| missing(2))?,
            copy_from,
        })
    }
}

impl Provenance {
    fn value(&self) -> Value {
        MapBuilder::new()
            .text(0, &self.agent)
            .optional(1, self.model.clone().map(Value::Text))
            .optional(2, self.session.clone().map(Value::Text))
            .optional(3, self.on_behalf_of.as_ref().map(Person::value))
            .optional(4, self.transcript.map(|id| schema::hash_value(id.hash())))
            .list(5, schema::extra_value(&self.extra))
            .build()
    }

    fn from_value(value: Value) -> Result<Self, ObjectError> {
        let mut map = MapReader::new(value, "provenance")?;
        let agent = map.text(0, "provenance agent")?;
        let model = map
            .optional(1)?
            .map(|v| schema::text(v, "provenance model"))
            .transpose()?;
        let session = map
            .optional(2)?
            .map(|v| schema::text(v, "provenance session"))
            .transpose()?;
        let on_behalf_of = map.optional(3)?.map(Person::from_value).transpose()?;
        let transcript = map
            .optional(4)?
            .map(|v| schema::hash(v, "provenance transcript").map(ContentId::from_hash))
            .transpose()?;
        let extra = map
            .list(5, "provenance extra", |e| {
                schema::extra_entry(e, "provenance extra")
            })?
            .into_iter()
            .collect();
        map.finish()?;
        Ok(Self {
            agent,
            model,
            session,
            on_behalf_of,
            transcript,
            extra,
        })
    }
}

impl Signature {
    fn value(&self) -> Value {
        MapBuilder::new()
            .field(0, Value::Unsigned(self.scheme.code()))
            .bytes(1, &self.bytes)
            .build()
    }

    fn from_value(value: Value) -> Result<Self, ObjectError> {
        let mut map = MapReader::new(value, "signature")?;
        let scheme = schema::unsigned(&map.required(0)?, "signature scheme")?;
        let scheme =
            SignatureScheme::from_code(scheme).ok_or(ObjectError::Malformed("signature scheme"))?;
        let bytes = map.bytes(1, "signature bytes")?;
        map.finish()?;
        Ok(Self { scheme, bytes })
    }
}
