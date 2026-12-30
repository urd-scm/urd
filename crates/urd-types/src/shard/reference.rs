//! The decoders of nodes as they were first written, kept in the tests as the reference the
//! decoders must agree with: the same bytes accepted, the same nodes given.
//!
//! They read in three passes: the bytes to a generic CBOR [`Value`], the value to the node,
//! then the node encoded again, to check that the bytes were its only encoding. Then the
//! rules of one node, with each item's size measured by encoding it. Nothing here is shared
//! with the decoders under test but what both must follow: the CBOR subset, the paths and
//! names, the cut rule ([`Cutter`]) and the encoding of items.

use std::num::NonZeroU8;

use super::{
    Cutter, ENTRY_ESTIMATE, Map, Node, Params, Role, ShardError, boundary_hash, encoded_len,
};
use crate::cbor::Value;
use crate::changeset::{
    FileChange, FileChangeList, FileChangeMap, FileChangePointer, check_nesting, file_change_entry,
};
use crate::id::{ConflictId, ContentId, FileChangeListId, TreeId, TreeShardId};
use crate::object::{self, ObjectError};
use crate::path::{Name, RepoPath};
use crate::schema::{self, MapReader};
use crate::tree::{Entry, Rollup, Tree, TreeMap, TreePointer, TreeRoot, TreeShard};

/// The object a tree id names, decoded and checked with the constants `params`.
pub(crate) fn tree_root(bytes: &[u8], params: Params) -> Result<TreeRoot, ObjectError> {
    let root = object::decode(bytes, |value| {
        // Unsorted or repeated names read fine here, and fail the re-encoding check.
        Ok(match node_from_value::<TreeMap>(value, "tree")? {
            Node::Entries(entries) => TreeRoot::Flat(Tree {
                entries: entries.into_iter().collect(),
            }),
            Node::Pointers(level, pointers) => TreeRoot::Sharded { level, pointers },
        })
    })?;
    match &root {
        TreeRoot::Flat(tree) => {
            let items = entry_items::<TreeMap>(&tree.entries);
            check_node(params, Role::Flat, 0, &items)?;
        }
        TreeRoot::Sharded { level, pointers } => {
            check_pointers::<TreeMap>(pointers)?;
            let items = pointer_items::<TreeMap>(pointers);
            let entries_size = super::entries_size::<TreeMap>(pointers);
            let role = Role::Root { entries_size };
            check_node(params, role, level.get(), &items)?;
        }
    }
    Ok(root)
}

/// A shard of a tree, decoded and checked with the constants `params`.
pub(crate) fn tree_shard(bytes: &[u8], params: Params) -> Result<TreeShard, ObjectError> {
    let shard = object::decode(bytes, |value| {
        Ok(match node_from_value::<TreeMap>(value, "tree shard")? {
            Node::Entries(entries) => TreeShard::Entries(entries.into_iter().collect()),
            Node::Pointers(level, pointers) => TreeShard::Pointers { level, pointers },
        })
    })?;
    match &shard {
        TreeShard::Entries(entries) => {
            let items = entry_items::<TreeMap>(entries);
            check_node(params, Role::Node, 0, &items)?;
        }
        TreeShard::Pointers { level, pointers } => {
            check_pointers::<TreeMap>(pointers)?;
            let items = pointer_items::<TreeMap>(pointers);
            check_node(params, Role::Node, level.get(), &items)?;
        }
    }
    Ok(shard)
}

/// A node of a list of file changes, decoded and checked with the constants `params`.
pub(crate) fn file_change_list(
    bytes: &[u8],
    params: Params,
) -> Result<FileChangeList, ObjectError> {
    let list = object::decode(bytes, |value| {
        // Unsorted or repeated paths read fine here, and fail the re-encoding check.
        Ok(
            match node_from_value::<FileChangeMap>(value, "file change list")? {
                Node::Entries(changes) => FileChangeList::Changes(changes.into_iter().collect()),
                Node::Pointers(level, pointers) => FileChangeList::Pointers { level, pointers },
            },
        )
    })?;
    match &list {
        FileChangeList::Changes(changes) => {
            let items = entry_items::<FileChangeMap>(changes);
            check_node(params, Role::Node, 0, &items)?;
            let mut previous = None;
            for (path, change) in changes {
                check_nesting(previous, path)?;
                previous = Some((path, *change == FileChange::Delete));
            }
        }
        FileChangeList::Pointers { level, pointers } => {
            check_pointers::<FileChangeMap>(pointers)?;
            let items = pointer_items::<FileChangeMap>(pointers);
            check_node(params, Role::Node, level.get(), &items)?;
        }
    }
    Ok(list)
}

/// The sum of the sizes of the entries in and below a node: of its entries, each measured
/// by encoding it, or as its pointers carry it.
pub(crate) fn entries_size<M: Map>(node: &Node<M>) -> u64 {
    match node {
        Node::Entries(entries) => entries.iter().fold(0, |sum, (key, value)| {
            sum.saturating_add(encoded_len(&M::entry_value(key, value)) as u64)
        }),
        Node::Pointers(_, pointers) => super::entries_size::<M>(pointers),
    }
}

/// Whether the cut rule ends a node, decoded alone, at its last item: what a node that is
/// not the last of its level must show.
pub(crate) fn closed<M: Map>(node: &Node<M>, params: Params) -> bool {
    let (level, items) = node_items(node);
    matches!(first_cut(params, level, &items), Ok(cut) if cut == items.len().checked_sub(1))
}

/// The encoding of each item of a node, in order.
pub(crate) fn item_encodings<M: Map>(node: &Node<M>) -> Vec<Vec<u8>> {
    match node {
        Node::Entries(entries) => entries
            .iter()
            .map(|(key, value)| object::encode_value(&M::entry_value(key, value)))
            .collect(),
        Node::Pointers(_, pointers) => pointers
            .iter()
            .map(|pointer| object::encode_value(&M::pointer_value(pointer)))
            .collect(),
    }
}

/// What the hash test of the cut rule says of each item of a node, from the first up to the
/// one where the rule ends it: `None` where the rule ends the node, or goes on, without it.
/// From the definition of the rule, with the boundary hash.
pub(crate) fn tested<M: Map>(node: &Node<M>, params: Params) -> Vec<Option<bool>> {
    let (level, items) = node_items(node);
    let mut tested = Vec::new();
    let (mut size, mut count) = (0, 0);
    for (key, item_size) in items {
        size += item_size;
        count += 1;
        let forced = size > params.limit - params.largest_item;
        let test = (!forced && size >= params.minimum && (level == 0 || count >= 2)).then(|| {
            let threshold = params.unit * (key.len() + ENTRY_ESTIMATE) as u64;
            boundary_hash(level, key) < threshold
        });
        tested.push(test);
        if forced || test == Some(true) {
            break;
        }
    }
    tested
}

/// The level of a node, and the keys and sizes of its items, each measured by encoding it.
fn node_items<M: Map>(node: &Node<M>) -> (u8, Vec<(&[u8], usize)>) {
    match node {
        Node::Entries(entries) => (
            0,
            entry_items::<M>(entries.iter().map(|(key, value)| (key, value))),
        ),
        Node::Pointers(level, pointers) => (level.get(), pointer_items::<M>(pointers)),
    }
}

/// How the reference reads the items of a map from values.
trait FromValue: Map {
    /// Decodes an entry.
    fn entry_from_value(value: Value) -> Result<(Self::Key, Self::Value), ObjectError>;
    /// Decodes a pointer.
    fn pointer_from_value(value: Value) -> Result<Self::Pointer, ObjectError>;
    /// Whether an item has the shape of a pointer rather than of an entry.
    fn looks_like_pointer(value: &Value) -> bool;
}

/// The entry type of a directory; file kinds use their own codes, 0 to 2.
const DIR: u64 = 3;

/// The entry type of a pointer to a shard.
const POINTER: u64 = 4;

/// The entry type of a conflict.
const CONFLICT: u64 = 5;

impl FromValue for TreeMap {
    fn entry_from_value(value: Value) -> Result<(Name, Entry), ObjectError> {
        const WHAT: &str = "tree entry";
        let mut items = schema::array(value, WHAT)?.into_iter();
        let (Some(name), Some(code)) = (items.next(), items.next()) else {
            return Err(ObjectError::Malformed(WHAT));
        };
        let name = Name::new(schema::text(name, "tree entry name")?)?;
        let code = schema::unsigned(&code, "tree entry type")?;
        let rest: Vec<Value> = items.collect();

        let entry = if code == CONFLICT {
            let [conflict] = rest.try_into().map_err(|_| ObjectError::Malformed(WHAT))?;
            Entry::Conflict {
                conflict: ConflictId::from_hash(schema::hash(conflict, "tree entry id")?),
            }
        } else if code == DIR {
            let [tree, files, dirs, bytes] =
                rest.try_into().map_err(|_| ObjectError::Malformed(WHAT))?;
            Entry::Dir {
                tree: TreeId::from_hash(schema::hash(tree, "tree entry id")?),
                rollup: Rollup {
                    files: schema::unsigned(&files, "rollup")?,
                    dirs: schema::unsigned(&dirs, "rollup")?,
                    bytes: schema::unsigned(&bytes, "rollup")?,
                },
            }
        } else {
            let kind = crate::changeset::FileKind::from_code(code)
                .ok_or(ObjectError::Malformed("tree entry type"))?;
            let [content, size] = rest.try_into().map_err(|_| ObjectError::Malformed(WHAT))?;
            Entry::File {
                content: ContentId::from_hash(schema::hash(content, "tree entry id")?),
                size: schema::unsigned(&size, "file size")?,
                kind,
            }
        };
        Ok((name, entry))
    }

    fn pointer_from_value(value: Value) -> Result<TreePointer, ObjectError> {
        const WHAT: &str = "tree pointer";
        let [first, code, shard, files, dirs, bytes, count, size] = schema::tuple(value, WHAT)?;
        if code != Value::Unsigned(POINTER) {
            return Err(ObjectError::Malformed(WHAT));
        }
        Ok(TreePointer {
            first: Name::new(schema::text(first, "tree pointer name")?)?,
            shard: TreeShardId::from_hash(schema::hash(shard, "tree pointer id")?),
            rollup: Rollup {
                files: schema::unsigned(&files, "rollup")?,
                dirs: schema::unsigned(&dirs, "rollup")?,
                bytes: schema::unsigned(&bytes, "rollup")?,
            },
            count: schema::unsigned(&count, "tree pointer count")?,
            entries_size: schema::unsigned(&size, "tree pointer size")?,
        })
    }

    fn looks_like_pointer(value: &Value) -> bool {
        matches!(value, Value::Array(items) if items.get(1) == Some(&Value::Unsigned(POINTER)))
    }
}

impl FromValue for FileChangeMap {
    fn entry_from_value(value: Value) -> Result<(RepoPath, FileChange), ObjectError> {
        file_change_entry(value)
    }

    fn pointer_from_value(value: Value) -> Result<FileChangePointer, ObjectError> {
        const WHAT: &str = "file change pointer";
        let [first, node, count, size] = schema::tuple(value, WHAT)?;
        Ok(FileChangePointer {
            first: RepoPath::new(schema::text(first, "file change pointer path")?)?,
            node: FileChangeListId::from_hash(schema::hash(node, "file change pointer id")?),
            count: schema::unsigned(&count, "file change pointer count")?,
            entries_size: schema::unsigned(&size, "file change pointer size")?,
        })
    }

    fn looks_like_pointer(value: &Value) -> bool {
        // A change is `[path, change]`, a pointer `[first path, node id, count, size]`.
        matches!(value, Value::Array(items) if items.len() == 4)
    }
}

/// The fields of the node `value` names, and its items as entries or pointers, as its level
/// says. An item that reads as the other kind is refused as such; one that reads as neither
/// is malformed.
fn node_from_value<M: FromValue>(value: Value, what: &'static str) -> Result<Node<M>, ObjectError> {
    let mut map = MapReader::new(value, what)?;
    let items = map.list(0, what, Ok)?;
    let level = match map.optional(1)? {
        None => None,
        Some(level) => {
            let level = schema::unsigned(&level, "node level")?;
            let written = u8::try_from(level).ok().and_then(NonZeroU8::new);
            Some(written.ok_or(ShardError::Level(level))?)
        }
    };
    map.finish()?;
    let looks_like_pointer = <M as FromValue>::looks_like_pointer;
    let entry = <M as FromValue>::entry_from_value;
    let pointer = <M as FromValue>::pointer_from_value;
    match level {
        None => items
            .into_iter()
            .map(|item| {
                if looks_like_pointer(&item) && pointer(item.clone()).is_ok() {
                    return Err(ShardError::PointerAtLevelZero.into());
                }
                entry(item)
            })
            .collect::<Result<_, _>>()
            .map(Node::Entries),
        Some(level) => items
            .into_iter()
            .map(|item| {
                if !looks_like_pointer(&item) && entry(item.clone()).is_ok() {
                    return Err(ShardError::EntryAboveLevelZero.into());
                }
                pointer(item)
            })
            .collect::<Result<_, _>>()
            .map(|pointers| Node::Pointers(level, pointers)),
    }
}

/// The rules of one node that need only the keys and sizes of its items, and for a root the
/// size of the entries below it.
fn check_node(
    params: Params,
    role: Role,
    level: u8,
    items: &[(&[u8], usize)],
) -> Result<(), ShardError> {
    match role {
        Role::Root { .. } if items.len() < 2 => return Err(ShardError::TooFewPointers),
        Role::Root { entries_size } if entries_size <= params.flat as u64 => {
            return Err(ShardError::TooSmall { size: entries_size });
        }
        Role::Node if items.is_empty() => return Err(ShardError::Empty),
        Role::Flat | Role::Root { .. } | Role::Node => {}
    }
    let size = items.iter().map(|&(_, size)| size).sum();
    if size > params.limit {
        return Err(ShardError::TooLarge { size });
    }
    // A flat map past the flat limit must be one node of the rule, as a shard is.
    if (role != Role::Flat || size > params.flat)
        && let Some(index) = first_cut(params, level, items)?
        && index + 1 < items.len()
    {
        return Err(ShardError::EarlyCut { index });
    }
    Ok(())
}

/// The position of the first item at which the cut rule ends a node that starts with
/// `items`, if any.
fn first_cut(
    params: Params,
    level: u8,
    items: &[(&[u8], usize)],
) -> Result<Option<usize>, ShardError> {
    let mut cutter = Cutter::with_params(params, level);
    for (index, &(key, size)) in items.iter().enumerate() {
        if cutter.push(key, size)? {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

/// The keys and sizes of entries, each measured by encoding it.
fn entry_items<'a, M: Map + 'a>(
    entries: impl IntoIterator<Item = (&'a M::Key, &'a M::Value)>,
) -> Vec<(&'a [u8], usize)> {
    entries
        .into_iter()
        .map(|(key, value)| (M::key_bytes(key), encoded_len(&M::entry_value(key, value))))
        .collect()
}

/// The keys and sizes of pointers, each measured by encoding it.
fn pointer_items<M: Map>(pointers: &[M::Pointer]) -> Vec<(&[u8], usize)> {
    pointers
        .iter()
        .map(|pointer| {
            let key = M::key_bytes(M::first(pointer));
            (key, encoded_len(&M::pointer_value(pointer)))
        })
        .collect()
}

/// What pointers must be alone: sorted by first key, each key once, each counting at least
/// one entry.
fn check_pointers<M: Map>(pointers: &[M::Pointer]) -> Result<(), ObjectError> {
    if !pointers.is_sorted_by(|a, b| M::first(a) < M::first(b)) {
        return Err(ObjectError::NotCanonical);
    }
    if pointers
        .iter()
        .any(|pointer| M::count(M::totals(pointer)) == 0)
    {
        return Err(ShardError::ZeroCount.into());
    }
    Ok(())
}
