//! The keys and values of what a server learns from its refs' own histories: the files of a
//! workspace's lands refused for conflicts, and the resolutions each ref keeps (see
//! [`crate::land`]).
//!
//! | Key | Value |
//! |---|---|
//! | `landconflicts/<name>` ([`land_conflicts_key`]) | the files of the workspace's refused lands, oldest first ([`encode_land_conflicts`]) |
//! | `known/<ref>`, the byte 0, then the 32 bytes of a hash ([`known_key`]) | a resolution the ref keeps ([`KnownResolution`]) |
//! | `knownseq/<ref>`, the byte 0, then 8 bytes ([`known_order_key`]) | the hash and the length of the resolution kept at that place ([`KnownOrder`]) |
//! | `knownn/<ref>` ([`known_count_key`]) | how many resolutions the ref keeps, their bytes, and the next place ([`KnownCount`]) |
//!
//! A resolution's hash is that of its file's path and of its conflict's three sides
//! ([`known_hash`]): a path may be longer than a key of the metadata store. Each resolution
//! has a place in the order of the ref's, the 8 bytes after `knownseq/<ref>` and the byte 0,
//! big-endian, given in the order they were kept: the oldest first, so that the first keys
//! of the order are the resolutions to drop first. A resolution, its place and the count are
//! written in one transaction, on the condition of the version of the count: so the
//! resolutions of a ref, their places and their count always agree, whatever stops a write.

use urd_text::Sides;
use urd_types::Hash;
use urd_types::cbor::Value;
use urd_types::hash::Domain;
use urd_types::id::{ContentId, TreeId};
use urd_types::path::RepoPath;

use super::{Fields, NAME_END, StateError, StateProblem, encode};
use crate::{RefName, WorkspaceName};

/// What the key of the files of a workspace's refused lands starts with: the workspace's
/// name follows ([`land_conflicts_key`]).
pub const LAND_CONFLICTS_PREFIX: &[u8] = b"landconflicts/";

/// What the key of a resolution a ref keeps starts with: the ref's name, the byte 0 and the
/// 32 bytes of the resolution's hash follow ([`known_key`]).
pub const KNOWN_PREFIX: &[u8] = b"known/";

/// What the key of a place in the order of a ref's resolutions starts with: the ref's name,
/// the byte 0 and the place in 8 bytes follow ([`known_order_key`]).
pub const KNOWN_ORDER_PREFIX: &[u8] = b"knownseq/";

/// What the key of the count of a ref's resolutions starts with: the ref's name follows
/// ([`known_count_key`]).
pub const KNOWN_COUNT_PREFIX: &[u8] = b"knownn/";

/// The key of the files of the refused lands of the workspace `name`:
/// `landconflicts/<name>`.
pub fn land_conflicts_key(name: &WorkspaceName) -> Vec<u8> {
    [LAND_CONFLICTS_PREFIX, name.as_str().as_bytes()].concat()
}

/// The prefix of the keys of the resolutions `onto` keeps: `known/<ref>`, then the byte 0.
pub fn known_prefix(onto: &RefName) -> Vec<u8> {
    [KNOWN_PREFIX, onto.as_str().as_bytes(), &[NAME_END]].concat()
}

/// The key of the resolution of hash `hash` that `onto` keeps: [`known_prefix`], then the
/// 32 bytes of the hash.
pub fn known_key(onto: &RefName, hash: &Hash) -> Vec<u8> {
    [&known_prefix(onto)[..], hash.as_bytes()].concat()
}

/// The prefix of the order of the resolutions `onto` keeps: `knownseq/<ref>`, then the byte
/// 0.
pub fn known_order_prefix(onto: &RefName) -> Vec<u8> {
    [KNOWN_ORDER_PREFIX, onto.as_str().as_bytes(), &[NAME_END]].concat()
}

/// The key of the place `place` in the order of the resolutions `onto` keeps:
/// [`known_order_prefix`], then the place in 8 big-endian bytes.
pub fn known_order_key(onto: &RefName, place: u64) -> Vec<u8> {
    [&known_order_prefix(onto)[..], &place.to_be_bytes()].concat()
}

/// The key of the count of the resolutions `onto` keeps: `knownn/<ref>`.
pub fn known_count_key(onto: &RefName) -> Vec<u8> {
    [KNOWN_COUNT_PREFIX, onto.as_str().as_bytes()].concat()
}

/// The hash of the conflict `sides` of the file at `path`, by which a ref keeps its
/// resolution: BLAKE3 of the path and of the three sides, each after its length in 8
/// little-endian bytes.
pub fn known_hash(path: &str, sides: Sides<'_>) -> Hash {
    let parts = [path.as_bytes(), sides.base, sides.ours, sides.theirs];
    let mut bytes = Vec::with_capacity(parts.iter().map(|part| part.len() + 8).sum());
    for part in parts {
        bytes.extend_from_slice(&(part.len() as u64).to_le_bytes());
        bytes.extend_from_slice(part);
    }
    Hash::of(Domain::Content, &bytes)
}

/// A file a land left in conflict once the server merged it, and the land was refused: what
/// the server learns from, once the workspace lands that file settled onto the same ref.
///
/// Its value, in the array of [`encode_land_conflicts`], is the map `{0: path, 1: ref, 2:
/// tree, 3: base, 4: ours, 5: theirs}`: the path, a text; the ref the land was onto, a
/// text; the tree of the ref's head the land merged against, whose attributes file gave
/// the rules of the merge; and the three sides' contents, each the 32 bytes of its id, the
/// base left out when the file was not at the stack's base.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RefusedFile {
    /// The file's path.
    pub path: RepoPath,
    /// The ref the land was onto.
    pub onto: RefName,
    /// The tree of the ref's head the land merged against.
    pub against: TreeId,
    /// The file at the stack's base, if it was there.
    pub base: Option<ContentId>,
    /// The file at the stack's head: our side.
    pub ours: ContentId,
    /// The file at the ref's head: their side.
    pub theirs: ContentId,
}

impl RefusedFile {
    fn value(&self) -> Value {
        let bytes = |hash: &Hash| Value::Bytes(hash.as_bytes().to_vec());
        let mut fields = vec![
            (0, Value::Text(self.path.as_str().to_owned())),
            (1, Value::Text(self.onto.as_str().to_owned())),
            (2, bytes(&self.against.hash())),
        ];
        if let Some(base) = self.base {
            fields.push((3, bytes(&base.hash())));
        }
        fields.push((4, bytes(&self.ours.hash())));
        fields.push((5, bytes(&self.theirs.hash())));
        Value::Map(fields)
    }

    /// About as many bytes as it takes in the value of the files of its workspace.
    pub fn size(&self) -> usize {
        self.path.as_str().len() + self.onto.as_str().len() + 4 * Hash::LEN + 16
    }

    fn of(key: &[u8], value: Value) -> Result<Self, StateError> {
        let mut fields = Fields::nested(key, value)?;
        let path = fields
            .text(0)?
            .ok_or_else(|| fields.error(StateProblem::MissingField(0)))?;
        let path = RepoPath::new(path).map_err(|_| fields.error(StateProblem::Malformed(0)))?;
        let onto = fields
            .text(1)?
            .ok_or_else(|| fields.error(StateProblem::MissingField(1)))?;
        let onto = RefName::new(onto).map_err(|_| fields.error(StateProblem::Malformed(1)))?;
        let against = fields
            .hash(2)?
            .ok_or_else(|| fields.error(StateProblem::MissingField(2)))?;
        let base = fields.hash(3)?;
        let ours = fields
            .hash(4)?
            .ok_or_else(|| fields.error(StateProblem::MissingField(4)))?;
        let theirs = fields
            .hash(5)?
            .ok_or_else(|| fields.error(StateProblem::MissingField(5)))?;
        fields.finish()?;
        Ok(Self {
            path,
            onto,
            against: TreeId::from_hash(against),
            base: base.map(ContentId::from_hash),
            ours: ContentId::from_hash(ours),
            theirs: ContentId::from_hash(theirs),
        })
    }
}

/// The bytes of the files of a workspace's refused lands, oldest first: the map `{0:
/// files}`, an array of at least one file, each as [`RefusedFile`] says, each path once.
///
/// ```
/// use urd_engine::RefName;
/// use urd_engine::state::{RefusedFile, decode_land_conflicts, encode_land_conflicts};
/// use urd_types::Hash;
/// use urd_types::id::{ContentId, TreeId};
/// use urd_types::path::RepoPath;
///
/// let file = RefusedFile {
///     path: RepoPath::new("src/lib.rs")?,
///     onto: RefName::new("main")?,
///     against: TreeId::from_hash(Hash::from_bytes([1; 32])),
///     base: None,
///     ours: ContentId::of(b"ours\n"),
///     theirs: ContentId::of(b"theirs\n"),
/// };
/// let bytes = encode_land_conflicts(&[file.clone()]);
/// assert_eq!(decode_land_conflicts(b"landconflicts/w", &bytes), Ok(vec![file]));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn encode_land_conflicts(files: &[RefusedFile]) -> Vec<u8> {
    let files = files.iter().map(RefusedFile::value).collect();
    encode(&Value::Map(vec![(0, Value::Array(files))]))
}

/// The files of a workspace's refused lands, from the bytes at `key`: the reverse of
/// [`encode_land_conflicts`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_land_conflicts`]
/// writes.
pub fn decode_land_conflicts(key: &[u8], bytes: &[u8]) -> Result<Vec<RefusedFile>, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let items = match fields.take(0) {
        Some(Value::Array(items)) if !items.is_empty() => items,
        Some(Value::Array(_)) => return Err(fields.error(StateProblem::NotCanonical)),
        Some(_) => return Err(fields.error(StateProblem::Malformed(0))),
        None => return Err(fields.error(StateProblem::MissingField(0))),
    };
    fields.finish()?;
    let mut files: Vec<RefusedFile> = Vec::with_capacity(items.len());
    for item in items {
        let file = RefusedFile::of(key, item)?;
        if files.iter().any(|kept| kept.path == file.path) {
            return Err(fields.error(StateProblem::NotCanonical));
        }
        files.push(file);
    }
    Ok(files)
}

/// A resolution a ref keeps: its place in the order of the ref's, and the lines that took
/// its conflict's place.
///
/// Its bytes are the map `{0: place, 1: lines}`, the lines a byte string, maybe empty.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct KnownResolution {
    /// Its place in the order of the ref's resolutions.
    pub place: u64,
    /// The lines that settle its conflict.
    pub lines: Vec<u8>,
}

impl KnownResolution {
    /// Its bytes.
    pub fn encode(&self) -> Vec<u8> {
        encode(&Value::Map(vec![
            (0, Value::Unsigned(self.place)),
            (1, Value::Bytes(self.lines.clone())),
        ]))
    }

    /// The resolution whose bytes, at `key`, are `bytes`.
    ///
    /// # Errors
    ///
    /// A [`StateError`] naming `key` if `bytes` are not exactly what
    /// [`encode`](Self::encode) writes.
    pub fn decode(key: &[u8], bytes: &[u8]) -> Result<Self, StateError> {
        let mut fields = Fields::decode(key, bytes)?;
        let place = fields.unsigned(0)?;
        let lines = match fields.take(1) {
            Some(Value::Bytes(lines)) => lines,
            Some(_) => return Err(fields.error(StateProblem::Malformed(1))),
            None => return Err(fields.error(StateProblem::MissingField(1))),
        };
        fields.finish()?;
        Ok(Self { place, lines })
    }
}

/// A place in the order of a ref's resolutions: the hash of the resolution kept there, and
/// the length of its lines.
///
/// Its bytes are the map `{0: hash, 1: length}`, the hash's 32 bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KnownOrder {
    /// The hash of the resolution ([`known_hash`]).
    pub hash: Hash,
    /// The length of its lines, in bytes.
    pub len: u64,
}

impl KnownOrder {
    /// Its bytes.
    pub fn encode(&self) -> Vec<u8> {
        encode(&Value::Map(vec![
            (0, Value::Bytes(self.hash.as_bytes().to_vec())),
            (1, Value::Unsigned(self.len)),
        ]))
    }

    /// The place whose bytes, at `key`, are `bytes`.
    ///
    /// # Errors
    ///
    /// A [`StateError`] naming `key` if `bytes` are not exactly what
    /// [`encode`](Self::encode) writes.
    pub fn decode(key: &[u8], bytes: &[u8]) -> Result<Self, StateError> {
        let mut fields = Fields::decode(key, bytes)?;
        let hash = fields
            .hash(0)?
            .ok_or_else(|| fields.error(StateProblem::MissingField(0)))?;
        let len = fields.unsigned(1)?;
        fields.finish()?;
        Ok(Self { hash, len })
    }
}

/// How many resolutions a ref keeps, the bytes of their lines together, and the place the
/// next one takes.
///
/// Its bytes are the map `{0: next, 1: count, 2: bytes}`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct KnownCount {
    /// The place the next resolution kept takes: past every place taken.
    pub next: u64,
    /// How many resolutions the ref keeps.
    pub count: u64,
    /// The bytes of their lines, together.
    pub bytes: u64,
}

/// The bytes of `count`: see [`KnownCount`].
pub fn encode_known_count(count: &KnownCount) -> Vec<u8> {
    encode(&Value::Map(vec![
        (0, Value::Unsigned(count.next)),
        (1, Value::Unsigned(count.count)),
        (2, Value::Unsigned(count.bytes)),
    ]))
}

/// The count of a ref's resolutions, from the bytes at `key`: the reverse of
/// [`encode_known_count`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_known_count`]
/// writes.
pub fn decode_known_count(key: &[u8], bytes: &[u8]) -> Result<KnownCount, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let next = fields.unsigned(0)?;
    let count = fields.unsigned(1)?;
    let bytes = fields.unsigned(2)?;
    fields.finish()?;
    Ok(KnownCount { next, count, bytes })
}
