//! The decoder of nodes as it was before nodes were read without building their items, kept
//! in the tests as the oracle the decoder must agree with exactly: the same bytes accepted,
//! the same node and the same facts given, the same error for the bytes refused.
//!
//! It reads each item whole into its key and value as it goes, then checks the rules of one
//! node over what it built, the cut rule with the boundary hash computed as it was, by a
//! hasher of BLAKE3 copied for each key. It shares with the decoder under test only what both
//! must follow: the reader of CBOR, the names and paths, and the readers of the values of
//! file changes.

use std::num::NonZeroU8;
use std::ops::Range;
use std::sync::LazyLock;

use crate::cbor::{DecodeError, Reader};
use crate::changeset::{FileChange, FileChangeMap, FileChangePointer, FileKind, check_nesting};
use crate::id::{ConflictId, ContentId, FileChangeListId, TreeId, TreeShardId};
use crate::object::{self, ObjectError, ObjectType};
use crate::path::{MAX_PATH_LEN, Name, RepoPath};
use crate::schema;
use crate::shard::{BOUNDARY_CONTEXT, ENTRY_ESTIMATE, Item, Map, Node, Params, Role, ShardError};
use crate::tree::{Entry, Rollup, TreeMap, TreePointer};

/// A node, decoded alone and checked, with what its bytes showed of it besides its items: as
/// the decoder under test gives it.
pub(crate) struct Decoded<M: Map> {
    pub(crate) node: Node<M>,
    pub(crate) entries_size: u64,
    pub(crate) closed: bool,
    pub(crate) sizes: Vec<usize>,
    pub(crate) items: Range<usize>,
    pub(crate) tested: Vec<Option<bool>>,
}

/// A map, with its items read as they were.
pub(crate) trait Old: Map {
    /// The type of the object a root id names, its name in errors, and whether it may be
    /// flat; then the same of the nodes below it.
    const ROOT: (ObjectType, &'static str, bool);
    const SHARD: (ObjectType, &'static str);

    fn old_read_item(reader: &mut Reader<'_>) -> Result<Item<Self>, ObjectError>;

    /// What the entries of one node must obey besides the rules of sharded maps.
    fn old_check_entries(entries: &[(Self::Key, Self::Value)]) -> Result<(), ObjectError>;
}

/// The object a root id names, decoded as it was.
pub(crate) fn decode_root<M: Old>(bytes: &[u8], params: Params) -> Result<Decoded<M>, ObjectError> {
    let (ty, what, flat_root) = M::ROOT;
    decode::<M>(bytes, ty, what, params, flat_root)
}

/// A node below the root, decoded as it was.
pub(crate) fn decode_shard<M: Old>(
    bytes: &[u8],
    params: Params,
) -> Result<Decoded<M>, ObjectError> {
    let (ty, what) = M::SHARD;
    decode::<M>(bytes, ty, what, params, false)
}

fn decode<M: Old>(
    bytes: &[u8],
    ty: ObjectType,
    what: &'static str,
    params: Params,
    flat_root: bool,
) -> Result<Decoded<M>, ObjectError> {
    let payload = object::payload(bytes, ty)?;
    let envelope = bytes.len() - payload.len();
    let mut reader = Reader::new(payload);
    let mut items = Items::<M>::default();
    let mut level = None;
    let fields = schema::read_map(&mut reader, what)?;
    let mut previous = None;
    for _ in 0..fields {
        let key = schema::read_key(&mut reader, previous)?;
        previous = Some(key);
        match key {
            0 => items.read(&mut reader, payload.len(), what)?,
            1 => level = Some(read_level(&mut reader)?),
            _ => return Err(ObjectError::UnknownField { what, key }),
        }
    }
    if !reader.is_empty() {
        return Err(DecodeError::TrailingBytes.into());
    }

    let Items {
        entries,
        pointers,
        sizes,
        size,
        mixed,
        place,
    } = items;
    let items = place.start + envelope..place.end + envelope;
    let node = match level {
        None if mixed || !pointers.is_empty() => {
            return Err(ShardError::PointerAtLevelZero.into());
        }
        None => Node::Entries(entries),
        Some(_) if mixed || !entries.is_empty() => {
            return Err(ShardError::EntryAboveLevelZero.into());
        }
        Some(level) => Node::Pointers(level, pointers),
    };
    let entries_size = match &node {
        Node::Entries(_) => u64::try_from(size).unwrap_or(u64::MAX),
        Node::Pointers(_, pointers) => pointers.iter().fold(0, |sum: u64, pointer| {
            sum.saturating_add(M::entries_size(pointer))
        }),
    };
    let role = match &node {
        _ if !flat_root => Role::Node,
        Node::Entries(_) => Role::Flat,
        Node::Pointers(..) => Role::Root { entries_size },
    };
    let count = sizes.len();
    match role {
        Role::Root { .. } if count < 2 => return Err(ShardError::TooFewPointers.into()),
        Role::Root { entries_size } if entries_size <= params.flat as u64 => {
            return Err(ShardError::TooSmall { size: entries_size }.into());
        }
        Role::Node if count == 0 => return Err(ShardError::Empty.into()),
        Role::Flat | Role::Root { .. } | Role::Node => {}
    }
    if size > params.limit {
        return Err(ShardError::TooLarge { size }.into());
    }
    let mut tested = Vec::new();
    let checked = role != Role::Flat || size > params.flat;
    let closed = checked && {
        let record = (role != Role::Flat).then_some(&mut tested);
        match node_cut(&node, &sizes, params, record)? {
            Some(index) if index + 1 < count => {
                return Err(ShardError::EarlyCut { index }.into());
            }
            cut => role != Role::Flat && cut.is_some(),
        }
    };
    if let Node::Entries(entries) = &node {
        M::old_check_entries(entries)?;
    }
    Ok(Decoded {
        node,
        entries_size,
        closed,
        sizes,
        items,
        tested,
    })
}

fn node_cut<M: Map>(
    node: &Node<M>,
    sizes: &[usize],
    params: Params,
    mut tested: Option<&mut Vec<Option<bool>>>,
) -> Result<Option<usize>, ShardError> {
    let (level, keys): (u8, Vec<&[u8]>) = match node {
        Node::Entries(entries) => (
            0,
            entries.iter().map(|(key, _)| M::key_bytes(key)).collect(),
        ),
        Node::Pointers(level, pointers) => (
            level.get(),
            pointers
                .iter()
                .map(|pointer| M::key_bytes(M::first(pointer)))
                .collect(),
        ),
    };
    let (mut size, mut count) = (0, 0);
    for (index, (key, &item)) in keys.into_iter().zip(sizes).enumerate() {
        // The rule, as `Cutter::push` applied it.
        if item > params.largest_item {
            return Err(ShardError::ItemTooLarge { size: item });
        }
        let len = key.len();
        if len > MAX_PATH_LEN {
            return Err(ShardError::KeyTooLong { len });
        }
        let threshold = params
            .unit
            .checked_mul((len + ENTRY_ESTIMATE) as u64)
            .ok_or(ShardError::KeyTooLong { len })?;
        size += item;
        count += 1;
        let forced = size > params.limit - params.largest_item;
        let mut test = None;
        let ends = forced
            || (size >= params.minimum && (level == 0 || count >= 2) && {
                let passes = boundary_hash(level, key) < threshold;
                test = Some(passes);
                passes
            });
        if let Some(tested) = &mut tested {
            tested.push(test);
        }
        if ends {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

/// The boundary hash as it was computed: a hasher holding the key derived from the context,
/// copied for each key.
fn boundary_hash(level: u8, key: &[u8]) -> u64 {
    static BOUNDARY: LazyLock<blake3::Hasher> =
        LazyLock::new(|| blake3::Hasher::new_derive_key(BOUNDARY_CONTEXT));
    let mut hasher = BOUNDARY.clone();
    hasher.update(&[level]);
    hasher.update(key);
    let [b0, b1, b2, b3, b4, b5, b6, b7, ..] = *hasher.finalize().as_bytes();
    u64::from_le_bytes([b0, b1, b2, b3, b4, b5, b6, b7])
}

fn read_level(reader: &mut Reader<'_>) -> Result<NonZeroU8, ObjectError> {
    let level = schema::read_unsigned(reader, "node level")?;
    let written = u8::try_from(level).ok().and_then(NonZeroU8::new);
    Ok(written.ok_or(ShardError::Level(level))?)
}

struct Items<M: Map> {
    entries: Vec<(M::Key, M::Value)>,
    pointers: Vec<M::Pointer>,
    sizes: Vec<usize>,
    size: usize,
    mixed: bool,
    place: Range<usize>,
}

impl<M: Map> Default for Items<M> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            pointers: Vec::new(),
            sizes: Vec::new(),
            size: 0,
            mixed: false,
            place: 0..0,
        }
    }
}

impl<M: Old> Items<M> {
    fn read(
        &mut self,
        reader: &mut Reader<'_>,
        len: usize,
        what: &'static str,
    ) -> Result<(), ObjectError> {
        let count = schema::read_array(reader, what)?;
        if count == 0 {
            return Err(ObjectError::NotCanonical);
        }
        let first = len - reader.remaining();
        for _ in 0..count {
            let start = reader.remaining();
            let item = M::old_read_item(reader)?;
            let size = start - reader.remaining();
            self.push(item, size)?;
        }
        self.place = first..len - reader.remaining();
        Ok(())
    }

    fn push(&mut self, item: Item<M>, size: usize) -> Result<(), ObjectError> {
        match item {
            Item::Entry(key, value) => {
                if !self.pointers.is_empty() {
                    self.mixed = true;
                    return Ok(());
                }
                if self.entries.last().is_some_and(|(last, _)| *last >= key) {
                    return Err(ObjectError::NotCanonical);
                }
                self.entries.push((key, value));
            }
            Item::Pointer(pointer) => {
                if !self.entries.is_empty() {
                    self.mixed = true;
                    return Ok(());
                }
                if self
                    .pointers
                    .last()
                    .is_some_and(|last| M::first(last) >= M::first(&pointer))
                {
                    return Err(ObjectError::NotCanonical);
                }
                if M::count(M::totals(&pointer)) == 0 {
                    return Err(ShardError::ZeroCount.into());
                }
                self.pointers.push(pointer);
            }
        }
        self.sizes.push(size);
        self.size += size;
        Ok(())
    }
}

impl Old for TreeMap {
    const ROOT: (ObjectType, &'static str, bool) = (ObjectType::Tree, "tree", true);
    const SHARD: (ObjectType, &'static str) = (ObjectType::TreeShard, "tree shard");

    /// An entry or a pointer of a tree, as its type says, its shape checked as its encoding
    /// writes it.
    fn old_read_item(reader: &mut Reader<'_>) -> Result<Item<Self>, ObjectError> {
        const WHAT: &str = "tree entry";
        const DIR: u64 = 3;
        const POINTER: u64 = 4;
        const CONFLICT: u64 = 5;
        let len = schema::read_array(reader, WHAT)?;
        if len < 2 {
            return Err(ObjectError::Malformed(WHAT));
        }
        let name = Name::new(schema::read_text(reader, "tree entry name")?)?;
        let code = schema::read_unsigned(reader, "tree entry type")?;
        let (shape, what) = match code {
            POINTER => (8, "tree pointer"),
            DIR => (6, WHAT),
            CONFLICT => (3, WHAT),
            _ => (4, WHAT),
        };
        if len != shape {
            return Err(ObjectError::Malformed(what));
        }
        Ok(match code {
            CONFLICT => Item::Entry(
                name,
                Entry::Conflict {
                    conflict: ConflictId::from_hash(schema::read_hash(reader, "tree entry id")?),
                },
            ),
            POINTER => Item::Pointer(TreePointer {
                first: name,
                shard: TreeShardId::from_hash(schema::read_hash(reader, "tree pointer id")?),
                rollup: Rollup {
                    files: schema::read_unsigned(reader, "rollup")?,
                    dirs: schema::read_unsigned(reader, "rollup")?,
                    bytes: schema::read_unsigned(reader, "rollup")?,
                },
                count: schema::read_unsigned(reader, "tree pointer count")?,
                entries_size: schema::read_unsigned(reader, "tree pointer size")?,
            }),
            DIR => Item::Entry(
                name,
                Entry::Dir {
                    tree: TreeId::from_hash(schema::read_hash(reader, "tree entry id")?),
                    rollup: Rollup {
                        files: schema::read_unsigned(reader, "rollup")?,
                        dirs: schema::read_unsigned(reader, "rollup")?,
                        bytes: schema::read_unsigned(reader, "rollup")?,
                    },
                },
            ),
            code => {
                let kind =
                    FileKind::from_code(code).ok_or(ObjectError::Malformed("tree entry type"))?;
                Item::Entry(
                    name,
                    Entry::File {
                        content: ContentId::from_hash(schema::read_hash(reader, "tree entry id")?),
                        size: schema::read_unsigned(reader, "file size")?,
                        kind,
                    },
                )
            }
        })
    }

    fn old_check_entries(_: &[(Name, Entry)]) -> Result<(), ObjectError> {
        Ok(())
    }
}

impl Old for FileChangeMap {
    const ROOT: (ObjectType, &'static str, bool) =
        (ObjectType::FileChangeList, "file change list", false);
    const SHARD: (ObjectType, &'static str) = (ObjectType::FileChangeList, "file change list");

    /// A change, `[path, change]`, or a pointer, `[first path, node id, count, size]`.
    fn old_read_item(reader: &mut Reader<'_>) -> Result<Item<Self>, ObjectError> {
        const WHAT: &str = "file change entry";
        let path = |reader: &mut Reader<'_>, what| -> Result<RepoPath, ObjectError> {
            Ok(RepoPath::new(schema::read_text(reader, what)?)?)
        };
        Ok(match schema::read_array(reader, WHAT)? {
            2 => {
                let key = path(reader, "file change path")?;
                Item::Entry(key, FileChange::read(reader)?)
            }
            4 => Item::Pointer(FileChangePointer {
                first: path(reader, "file change pointer path")?,
                node: FileChangeListId::from_hash(schema::read_hash(
                    reader,
                    "file change pointer id",
                )?),
                count: schema::read_unsigned(reader, "file change pointer count")?,
                entries_size: schema::read_unsigned(reader, "file change pointer size")?,
            }),
            _ => return Err(ObjectError::Malformed(WHAT)),
        })
    }

    /// No changed path holds the next one, unless it is deleted.
    fn old_check_entries(changes: &[(RepoPath, FileChange)]) -> Result<(), ObjectError> {
        let mut previous = None;
        for (path, change) in changes {
            check_nesting(previous, path)?;
            previous = Some((path, *change == FileChange::Delete));
        }
        Ok(())
    }
}
