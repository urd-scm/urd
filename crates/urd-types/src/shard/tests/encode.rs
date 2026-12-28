//! The encoders of items and nodes against the reference, the encoding through a generic
//! CBOR [`Value`] as it was first written: the same bytes, byte for byte, so the same ids.
//!
//! Items of every shape are written alone and measured, with names, paths and numbers at the
//! lengths where a head grows. Nodes are written whole, by the types and by the builders,
//! from random maps of every shape, flat and sharded at every level, with small constants
//! and with the real ones; and by updates of stored trees, from random edits. The reference
//! builds each layout from its definition, encoding every item and node through a `Value`.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{self, Future};
use std::num::NonZeroU8;

use proptest::collection::{btree_map, vec};
use proptest::prelude::*;

use super::{FILE_CHANGES, Store, TREE, batch, build_by_definition_with, edited, hash, store_of};
use crate::Hash;
use crate::cbor::{self, Value};
use crate::changeset::{
    FileChange, FileChangeList, FileChangeMap, FileChangePointer, FileChanges, FileChangesBuilder,
    FileKind, file_change_size,
};
use crate::id::{ChangesetId, ContentId, FileChangeListId, PatchId, TreeId, TreeShardId};
use crate::object::{self, Object, ObjectType};
use crate::path::{MAX_NAME_LEN, MAX_PATH_LEN, Name, RepoPath};
use crate::shard::{Fetch, Map, MapKind, NewObject, Params, encode_node, encoded_len, now};
use crate::tree::{
    self, Entry, Rollup, Tree, TreeBuilder, TreeMap, TreePointer, TreeRoot, TreeShard, entry_size,
};

// Items of every shape.

/// The numbers where a head grows by a byte or more, and around them.
const EDGES: [u64; 14] = [
    0,
    1,
    23,
    24,
    255,
    256,
    65_535,
    65_536,
    0xffff_fffe,
    0xffff_ffff,
    0x1_0000_0000,
    u64::MAX - 1,
    u64::MAX,
    1_000,
];

/// A number, often at an edge of a head.
fn number() -> impl Strategy<Value = u64> {
    prop_oneof![
        2 => prop::sample::select(EDGES.to_vec()),
        1 => any::<u64>(),
    ]
}

/// A length of text, often at an edge of a head: 23 bytes fit in the initial byte, 24 to
/// 255 take one more, from 256 two.
fn length(max: usize) -> impl Strategy<Value = usize> + Clone {
    let edges: Vec<usize> = [1, 2, 22, 23, 24, 25, 254, 255, 256, 257, 4_095, 4_096]
        .into_iter()
        .filter(|&len| len <= max)
        .collect();
    prop_oneof![
        2 => prop::sample::select(edges),
        1 => 1..=max,
    ]
}

/// A text of exactly `len` bytes made of `letters`, some of them of two bytes in UTF-8, so
/// that bytes and characters differ.
fn text_of(len: usize, letters: &[u8]) -> String {
    let mut text = String::with_capacity(len);
    let mut letters = letters.iter().cycle();
    while text.len() < len {
        let letter = *letters.next().unwrap();
        if letter == b'^' && text.len() + 2 <= len {
            text.push('é');
        } else if letter == b'^' {
            text.push('e');
        } else {
            text.push(char::from(letter));
        }
    }
    text
}

/// A name of any length, often at an edge.
fn any_name() -> impl Strategy<Value = Name> {
    name_up_to(MAX_NAME_LEN)
}

/// A name of any length up to `max`, often at an edge.
fn name_up_to(max: usize) -> impl Strategy<Value = Name> {
    (
        length(max),
        vec(prop::sample::select(b"ab^z-.".to_vec()), 1..6),
    )
        .prop_map(|(len, letters)| {
            let mut text = text_of(len, &letters);
            if text == "." || text == ".." {
                text = "x".repeat(text.len());
            }
            Name::new(text).unwrap()
        })
}

/// A path of any length up to the longest, often at an edge, of names of any length.
fn any_path() -> impl Strategy<Value = RepoPath> + Clone {
    (
        length(MAX_PATH_LEN),
        1..=MAX_NAME_LEN,
        vec(prop::sample::select(b"ab^z".to_vec()), 1..4),
    )
        .prop_map(|(len, name_len, letters)| {
            // Names of `name_len` bytes joined by `/`, the last one cut to make `len`.
            let name = text_of(name_len, &letters);
            let mut path = String::with_capacity(len);
            while path.len() < len {
                if !path.is_empty() {
                    if path.len() + 2 > len {
                        break;
                    }
                    path.push('/');
                }
                let room = len - path.len();
                let mut cut = room.min(name.len());
                while !name.is_char_boundary(cut) {
                    cut -= 1;
                }
                if cut == 0 {
                    path.push('x');
                } else {
                    path.push_str(&name[..cut]);
                }
            }
            RepoPath::new(path).unwrap()
        })
}

fn kind() -> impl Strategy<Value = FileKind> {
    (0..3u64).prop_map(|code| FileKind::from_code(code).unwrap())
}

/// A tree entry of any shape: a file of each kind, or a directory, with any numbers.
fn any_entry() -> impl Strategy<Value = Entry> {
    prop_oneof![
        3 => (hash(), number(), kind()).prop_map(|(h, size, kind)| Entry::File {
            content: ContentId::from_hash(h),
            size,
            kind,
        }),
        1 => (hash(), number(), number(), number()).prop_map(|(h, files, dirs, bytes)| {
            Entry::Dir {
                tree: TreeId::from_hash(h),
                rollup: Rollup { files, dirs, bytes },
            }
        }),
    ]
}

fn any_tree_pointer() -> impl Strategy<Value = TreePointer> {
    (
        any_name(),
        hash(),
        (number(), number(), number()),
        number(),
        number(),
    )
        .prop_map(
            |(first, h, (files, dirs, bytes), count, entries_size)| TreePointer {
                first,
                shard: TreeShardId::from_hash(h),
                rollup: Rollup { files, dirs, bytes },
                count,
                entries_size,
            },
        )
}

/// A file change of any shape: of each kind, any size, copied from a path of any length or
/// not, or a deletion.
fn any_change() -> impl Strategy<Value = FileChange> {
    change_with(any_path(), hash().prop_map(ChangesetId::from_hash))
}

/// A file change of any shape, copied from a path `path` gives in a changeset `source`
/// gives, or not, or a deletion.
fn change_with(
    path: impl Strategy<Value = RepoPath>,
    source: impl Strategy<Value = ChangesetId>,
) -> impl Strategy<Value = FileChange> {
    prop_oneof![
        4 => (hash(), number(), kind(), prop::option::of((path, source))).prop_map(
            |(h, size, kind, copy_from)| FileChange::Change {
                content: ContentId::from_hash(h),
                size,
                kind,
                copy_from,
            }
        ),
        1 => Just(FileChange::Delete),
    ]
}

fn any_change_pointer() -> impl Strategy<Value = FileChangePointer> {
    (any_path(), hash(), number(), number()).prop_map(|(first, h, count, entries_size)| {
        FileChangePointer {
            first,
            node: FileChangeListId::from_hash(h),
            count,
            entries_size,
        }
    })
}

/// The bytes the reference gives for an item.
fn reference(value: &Value) -> Vec<u8> {
    object::encode_value(value)
}

/// An entry written, its size, and the size the public function gives, against the
/// reference.
fn check_entry<M: Map>(key: &M::Key, value: &M::Value) {
    let expected = reference(&M::entry_value(key, value));
    let mut written = vec![0xee];
    M::write_entry(&mut written, key, value);
    assert_eq!(written[0], 0xee, "an entry is written after what is there");
    assert_eq!(
        &written[1..],
        expected,
        "an entry written as the reference encodes it"
    );
    assert_eq!(
        M::entry_size(key, value),
        expected.len(),
        "the size of an entry"
    );
}

/// A pointer written and its size, against the reference.
fn check_pointer<M: Map>(pointer: &M::Pointer) {
    let expected = reference(&M::pointer_value(pointer));
    let mut written = vec![0xee];
    M::write_pointer(&mut written, pointer);
    assert_eq!(written[0], 0xee, "a pointer is written after what is there");
    assert_eq!(
        &written[1..],
        expected,
        "a pointer written as the reference encodes it"
    );
    assert_eq!(
        M::pointer_size(pointer),
        expected.len(),
        "the size of a pointer"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_048))]

    #[test]
    fn every_tree_entry_is_written_and_measured_as_the_reference(
        name in any_name(),
        entry in any_entry(),
    ) {
        check_entry::<TreeMap>(&name, &entry);
        assert_eq!(entry_size(&name, &entry), encoded_len(&TreeMap::entry_value(&name, &entry)));
    }

    #[test]
    fn every_tree_pointer_is_written_and_measured_as_the_reference(
        pointer in any_tree_pointer(),
    ) {
        check_pointer::<TreeMap>(&pointer);
        assert_eq!(pointer.size(), encoded_len(&TreeMap::pointer_value(&pointer)));
    }

    #[test]
    fn every_file_change_is_written_and_measured_as_the_reference(
        path in any_path(),
        change in any_change(),
    ) {
        check_entry::<FileChangeMap>(&path, &change);
        assert_eq!(
            file_change_size(&path, &change),
            encoded_len(&FileChangeMap::entry_value(&path, &change))
        );
    }

    #[test]
    fn every_file_change_pointer_is_written_and_measured_as_the_reference(
        pointer in any_change_pointer(),
    ) {
        check_pointer::<FileChangeMap>(&pointer);
        assert_eq!(pointer.size(), encoded_len(&FileChangeMap::pointer_value(&pointer)));
    }

    #[test]
    fn a_head_is_as_long_as_the_reference_writes_it(n in number()) {
        assert_eq!(cbor::head_len(n), reference(&Value::Unsigned(n)).len());
    }
}

#[test]
fn the_items_at_the_edges_are_written_and_measured_as_the_reference() {
    // Every length of a name, and the lengths of a path around each edge, with every edge
    // of the numbers in each place.
    let edge = |i: usize| EDGES[i % EDGES.len()];
    for len in 1..=MAX_NAME_LEN {
        let name = Name::new("n".repeat(len)).unwrap();
        for i in 0..EDGES.len() {
            let content = ContentId::from_hash(Hash::from_bytes([u8::try_from(i).unwrap(); 32]));
            for kind in [FileKind::Regular, FileKind::Executable, FileKind::Symlink] {
                let file = Entry::File {
                    content,
                    size: edge(i),
                    kind,
                };
                check_entry::<TreeMap>(&name, &file);
            }
            let dir = Entry::Dir {
                tree: TreeId::from_hash(content.hash()),
                rollup: Rollup {
                    files: edge(i),
                    dirs: edge(i + 1),
                    bytes: edge(i + 2),
                },
            };
            check_entry::<TreeMap>(&name, &dir);
            let pointer = TreePointer {
                first: name.clone(),
                shard: TreeShardId::from_hash(content.hash()),
                rollup: Rollup {
                    files: edge(i),
                    dirs: edge(i + 1),
                    bytes: edge(i + 2),
                },
                count: edge(i + 3),
                entries_size: edge(i + 4),
            };
            check_pointer::<TreeMap>(&pointer);
        }
    }
    for len in [1, 22, 23, 24, 25, 254, 255, 256, 257, 4_095, 4_096] {
        let text: String = (0..len)
            .map(|i| if i % 10 == 9 && i + 1 < len { '/' } else { 'p' })
            .collect();
        let path = RepoPath::new(text).unwrap();
        for i in 0..EDGES.len() {
            let id = Hash::from_bytes([u8::try_from(i).unwrap(); 32]);
            for copy_from in [None, Some((path.clone(), ChangesetId::from_hash(id)))] {
                let change = FileChange::Change {
                    content: ContentId::from_hash(id),
                    size: edge(i),
                    kind: FileKind::Symlink,
                    copy_from,
                };
                check_entry::<FileChangeMap>(&path, &change);
            }
            check_entry::<FileChangeMap>(&path, &FileChange::Delete);
            let pointer = FileChangePointer {
                first: path.clone(),
                node: FileChangeListId::from_hash(id),
                count: edge(i),
                entries_size: edge(i + 1),
            };
            check_pointer::<FileChangeMap>(&pointer);
        }
    }
}

#[test]
fn small_nodes_have_the_bytes_of_the_format() {
    // Written out by hand from the format, so that the reference itself is held to it.
    let empty = TreeRoot::Flat(Tree::default()).to_bytes();
    assert_eq!(
        empty,
        [0x20, 0x01, 0xa0],
        "the empty tree: no list, no level"
    );
    let link = Entry::File {
        content: ContentId::from_hash(Hash::from_bytes([7; 32])),
        size: 24,
        kind: FileKind::Symlink,
    };
    let tree = Tree {
        entries: BTreeMap::from([(Name::new("ab").unwrap(), link)]),
    };
    let mut expected = vec![
        0x20, 0x01, 0xa1, 0x00, 0x81, 0x84, 0x62, b'a', b'b', 0x02, 0x58, 0x20,
    ];
    expected.extend([7; 32]);
    expected.extend([0x18, 24]);
    assert_eq!(TreeRoot::Flat(tree).to_bytes(), expected);
    let pointer = TreePointer {
        first: Name::new("a").unwrap(),
        shard: TreeShardId::from_hash(Hash::from_bytes([9; 32])),
        rollup: Rollup {
            files: 1,
            dirs: 2,
            bytes: 3,
        },
        count: 4,
        entries_size: 300,
    };
    let shard = TreeShard::Pointers {
        level: NonZeroU8::new(1).unwrap(),
        pointers: vec![pointer],
    };
    let mut expected = vec![
        0x21, 0x01, 0xa2, 0x00, 0x81, 0x88, 0x61, b'a', 0x04, 0x58, 0x20,
    ];
    expected.extend([9; 32]);
    expected.extend([0x01, 0x02, 0x03, 0x04, 0x19, 0x01, 0x2c, 0x01, 0x01]);
    assert_eq!(shard.to_bytes(), expected);
}

// Nodes, written whole by the types.

/// The entries of a node: up to a few hundred items of any shape, sorted, each key once.
fn tree_items(max: usize) -> impl Strategy<Value = BTreeMap<Name, Entry>> {
    btree_map(any_name(), any_entry(), 0..max)
}

fn change_items(max: usize) -> impl Strategy<Value = BTreeMap<RepoPath, FileChange>> {
    btree_map(any_path(), any_change(), 1..max)
}

/// The reference's node of type `ty` and level `level` with the items `values`.
fn reference_node(ty: ObjectType, level: u8, values: Vec<Value>) -> Vec<u8> {
    encode_node(ty, level, values)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn every_node_of_a_tree_is_written_as_the_reference(
        entries in tree_items(200),
        pointers in vec(any_tree_pointer(), 1..60),
        level in 1..=u8::MAX,
    ) {
        let values = |entries: &BTreeMap<Name, Entry>| -> Vec<Value> {
            entries.iter().map(|(name, entry)| TreeMap::entry_value(name, entry)).collect()
        };
        let pointer_values: Vec<Value> = pointers.iter().map(TreeMap::pointer_value).collect();
        let level = NonZeroU8::new(level).unwrap();
        assert_eq!(
            TreeRoot::Flat(Tree { entries: entries.clone() }).to_bytes(),
            reference_node(ObjectType::Tree, 0, values(&entries))
        );
        assert_eq!(
            TreeShard::Entries(entries.clone()).to_bytes(),
            reference_node(ObjectType::TreeShard, 0, values(&entries))
        );
        assert_eq!(
            TreeRoot::Sharded { level, pointers: pointers.clone() }.to_bytes(),
            reference_node(ObjectType::Tree, level.get(), pointer_values.clone())
        );
        assert_eq!(
            TreeShard::Pointers { level, pointers }.to_bytes(),
            reference_node(ObjectType::TreeShard, level.get(), pointer_values)
        );
    }

    #[test]
    fn every_node_of_a_list_of_changes_is_written_as_the_reference(
        changes in change_items(40),
        pointers in vec(any_change_pointer(), 1..20),
        level in 1..=u8::MAX,
    ) {
        let values: Vec<Value> = changes
            .iter()
            .map(|(path, change)| FileChangeMap::entry_value(path, change))
            .collect();
        let pointer_values: Vec<Value> =
            pointers.iter().map(FileChangeMap::pointer_value).collect();
        let level = NonZeroU8::new(level).unwrap();
        assert_eq!(
            FileChangeList::Changes(changes.clone()).to_bytes(),
            reference_node(ObjectType::FileChangeList, 0, values.clone())
        );
        assert_eq!(
            FileChangeList::Pointers { level, pointers }.to_bytes(),
            reference_node(ObjectType::FileChangeList, level.get(), pointer_values)
        );
        // The patch id of the same changes inline, in a changeset of no parent, whose copies
        // name their sources by their ids: the hash of their list.
        assert_eq!(
            FileChanges::Inline(changes).patch_id(&[], |_| None).unwrap(),
            PatchId::of(&reference(&Value::Array(values)))
        );
    }
}

// Nodes, written whole by the builders.

/// Constants under which items of every shape fit: a tree entry with a name of 255 bytes
/// takes up to 330 bytes, a pointer 338. Maps of a few dozen entries are sharded, and a few
/// hundred several levels deep. As for real trees, the flat limit is the target.
const WIDE: Params = Params {
    limit: 3_000,
    flat: 1_200,
    minimum: 400,
    unit: u64::MAX / 1_200,
    largest_item: 340,
};

/// Constants for file changes of every shape, under which a list of a few hundred changes
/// with long paths is several levels deep. As for real lists, the flat limit is the limit.
const WIDE_CHANGES: Params = Params {
    limit: 40_000,
    flat: 40_000,
    minimum: 9_000,
    unit: u64::MAX / 12_000,
    largest_item: 8_320,
};

/// Two parents, which copies come from.
/// The item a patch id hashes for the change `change` at `path`, in a changeset whose
/// parents are `parents`: its entry, but for a copy's source, written as its parent's place.
fn patch_value(parents: &[ChangesetId], path: &RepoPath, change: &FileChange) -> Value {
    let mut value = FileChangeMap::entry_value(path, change);
    if let FileChange::Change {
        copy_from: Some((_, source)),
        ..
    } = change
        && let Some(place) = parents.iter().position(|parent| parent == source)
        && let Value::Array(parts) = &mut value
        && let Some(Value::Map(fields)) = parts.get_mut(1)
        && let Some((_, Value::Array(copy))) = fields.iter_mut().find(|(key, _)| *key == 3)
    {
        copy[1] = Value::Unsigned(place as u64);
    }
    value
}

fn parents() -> [ChangesetId; 2] {
    [
        ChangesetId::from_hash(Hash::from_bytes([1; 32])),
        ChangesetId::from_hash(Hash::from_bytes([2; 32])),
    ]
}

/// Lists of changes of any shape at paths `path` gives, copied from paths it gives in one of
/// the two parents, that obey the rules.
fn any_changes(
    max: usize,
    path: impl Strategy<Value = RepoPath> + Clone,
) -> impl Strategy<Value = Vec<(RepoPath, FileChange)>> {
    let source = prop::sample::select(parents().to_vec());
    btree_map(path.clone(), change_with(path, source), 0..max).prop_map(|map| {
        let mut kept: Vec<(RepoPath, FileChange)> = Vec::new();
        for (path, change) in map {
            if let Some((outer, outer_change)) = kept.last()
                && *outer_change != FileChange::Delete
                && outer.is_ancestor_of(&path)
            {
                continue;
            }
            kept.push((path, change));
        }
        kept
    })
}

/// Short paths, so that small constants make several levels.
fn short_path() -> impl Strategy<Value = RepoPath> + Clone {
    "[a-d]{1,4}(/[a-dé]{1,4}){0,2}".prop_map(|s| RepoPath::new(s).unwrap())
}

/// A tree built from `entries` with `params`, by the builder under test: its root and every
/// object it gave, checked to be the reference's, byte for byte.
fn check_tree_build(entries: &[(Name, Entry)], params: Params) -> (Hash, Store) {
    let mut objects = Vec::new();
    let mut builder = TreeBuilder::with_params(params, |object| objects.push(object));
    for (name, entry) in entries {
        builder.push(name.clone(), *entry).unwrap();
    }
    let root = builder.finish().unwrap().hash();
    let (expected_root, expected) = build_by_definition_with::<TreeMap>(params, entries);
    assert_eq!(Some(root), expected_root, "the root of the reference");
    check_objects(&objects, &expected);
    // A whole tree in memory is built the same way, with the real constants.
    if params == Params::of(MapKind::Tree) {
        let tree = Tree {
            entries: entries.iter().cloned().collect(),
        };
        let mut again = Vec::new();
        assert_eq!(tree.build(|object| again.push(object)).hash(), root);
        check_objects(&again, &expected);
    }
    (root, expected)
}

/// Every object made is the reference's of its hash, byte for byte, and each of the
/// reference's is made once.
fn check_objects(objects: &[NewObject], expected: &Store) {
    for object in objects {
        assert_eq!(
            object.hash,
            object.ty.hash(&object.bytes),
            "the hash of the bytes"
        );
        assert_eq!(
            expected.get(&object.hash),
            Some(&object.bytes),
            "an object that is not the reference's"
        );
    }
    assert_eq!(store_of(objects), *expected, "the objects of the reference");
    assert_eq!(objects.len(), expected.len(), "an object given twice");
}

/// A list of changes built from `changes` with `params`, by the builder under test, checked
/// against the reference: every node, the top one, and the patch id.
fn check_change_build(changes: &[(RepoPath, FileChange)], params: Params) {
    let mut objects = Vec::new();
    let mut builder =
        FileChangesBuilder::with_params(params, &parents(), |object| objects.push(object));
    for (path, change) in changes {
        builder.push(path.clone(), change.clone()).unwrap();
    }
    let built = builder.finish().unwrap();
    let (expected_root, expected) = build_by_definition_with::<FileChangeMap>(params, changes);
    check_objects(&objects, &expected);
    match (&built.file_changes, expected_root) {
        (FileChanges::Inline(inline), None) => {
            assert!(
                inline
                    .iter()
                    .eq(changes.iter().map(|(path, change)| (path, change)))
            );
            let values = changes
                .iter()
                .map(|(path, change)| patch_value(&parents(), path, change))
                .collect();
            assert_eq!(
                built.patch_id,
                PatchId::of(&reference(&Value::Array(values))),
                "the patch id of an inline list"
            );
        }
        (FileChanges::Sharded(top), Some(root)) => {
            assert_eq!(top.hash(), root, "the top node of the reference");
            let mut items = vec![0x11];
            for (path, change) in changes {
                items.extend(reference(&patch_value(&parents(), path, change)));
            }
            assert_eq!(
                built.patch_id,
                PatchId::of(&items),
                "the patch id of a sharded list"
            );
        }
        (made, expected) => panic!("built {made:?}, the reference's root is {expected:?}"),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn every_node_built_with_small_constants_is_the_reference(
        entries in btree_map(any_name(), any_entry(), 0..400),
        short in super::tree_entries(400),
        changes in any_changes(400, short_path()),
    ) {
        let entries: Vec<(Name, Entry)> = entries.into_iter().collect();
        check_tree_build(&entries, WIDE);
        check_tree_build(&short, TREE);
        check_change_build(&changes, FILE_CHANGES);
    }

    #[test]
    fn every_node_of_long_paths_built_is_the_reference(
        changes in any_changes(150, any_path()),
    ) {
        check_change_build(&changes, WIDE_CHANGES);
        check_change_build(&changes, Params::of(MapKind::FileChanges));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn every_node_built_with_the_real_constants_is_the_reference(
        entries in btree_map(any_name(), any_entry(), 0..3_000),
    ) {
        let entries: Vec<(Name, Entry)> = entries.into_iter().collect();
        check_tree_build(&entries, Params::of(MapKind::Tree));
    }
}

/// File `i`, or every eighth a directory, with a name of 4 to 40 bytes.
fn numbered(i: u32) -> (Name, Entry) {
    let name = Name::new(format!("{}{i:06}", "n".repeat(i as usize % 35))).unwrap();
    let n = u64::from(i);
    let entry = if i % 8 == 7 {
        Entry::Dir {
            tree: TreeId::of(&n.to_le_bytes()),
            rollup: Rollup {
                files: n,
                dirs: n / 3,
                bytes: n << 20,
            },
        }
    } else {
        Entry::File {
            content: ContentId::of(&n.to_le_bytes()),
            size: n * 1_000,
            kind: FileKind::from_code(n % 3).unwrap(),
        }
    };
    (name, entry)
}

#[test]
fn a_directory_three_levels_deep_is_built_as_the_reference() {
    let entries: BTreeMap<Name, Entry> = (0..50_000).map(numbered).collect();
    let entries: Vec<(Name, Entry)> = entries.into_iter().collect();
    let (root, store) = check_tree_build(&entries, Params::of(MapKind::Tree));
    let level = TreeRoot::from_bytes(&store[&root]).unwrap().level();
    assert!(level >= 2, "a root of level {level}");
}

// Nodes, written by updates of stored trees.

/// A store in memory, always ready.
struct Ready<'a>(&'a Store);

impl Fetch for Ready<'_> {
    type Error = Infallible;

    fn fetch(
        &mut self,
        hash: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Infallible>> + Send {
        future::ready(Ok(self.0.get(&hash).cloned()))
    }
}

/// Updates the tree of `entries`, stored as the reference lays it out with `params`, with
/// `edits`, and checks that the update gives the reference's root of the new entries, and
/// only objects of the reference's, byte for byte.
fn check_update_bytes(entries: &[(Name, Entry)], edits: &[(Name, Option<Entry>)], params: Params) {
    let (root, store) = build_by_definition_with::<TreeMap>(params, entries);
    check_update_of(entries, (root.unwrap(), &store), edits, params);
}

/// [`check_update_bytes`] on the tree `root` of `store`, the reference's of `entries`.
fn check_update_of(
    entries: &[(Name, Entry)],
    (root, store): (Hash, &Store),
    edits: &[(Name, Option<Entry>)],
    params: Params,
) {
    let new = edited(entries, edits);
    let (expected_root, expected) = build_by_definition_with::<TreeMap>(params, &new);
    let expected_root = expected_root.unwrap();
    let mut made = Vec::new();
    let id = now(tree::update_with(
        params,
        TreeId::from_hash(root),
        edits.to_vec(),
        Ready(store),
        |object| made.push(object),
    ))
    .unwrap();
    assert_eq!(id.hash(), expected_root, "the reference's root");
    for object in &made {
        assert_eq!(
            object.hash,
            object.ty.hash(&object.bytes),
            "the hash of the bytes"
        );
        assert_eq!(
            expected.get(&object.hash),
            Some(&object.bytes),
            "an object that is not the reference's"
        );
    }
    if !store.contains_key(&expected_root) {
        assert_eq!(made.last().map(|object| object.hash), Some(expected_root));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn every_node_an_update_makes_is_the_reference(
        entries in super::tree_entries(400),
        batch in batch(),
    ) {
        let edits = batch.edits(&entries);
        check_update_bytes(&entries, &edits, TREE);
    }

    // Old names are one byte short of the longest: a batch puts a name one byte longer than
    // an old one. Puts reach the longest.
    #[test]
    fn every_node_an_update_of_entries_of_every_shape_makes_is_the_reference(
        entries in btree_map(name_up_to(MAX_NAME_LEN - 1), any_entry(), 0..300),
        batch in batch(),
        puts in btree_map(any_name(), any_entry(), 0..6),
    ) {
        let entries: Vec<(Name, Entry)> = entries.into_iter().collect();
        let mut edits: BTreeMap<Name, Option<Entry>> = batch.edits(&entries).into_iter().collect();
        edits.extend(puts.into_iter().map(|(name, entry)| (name, Some(entry))));
        let edits: Vec<_> = edits.into_iter().collect();
        check_update_bytes(&entries, &edits, WIDE);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn every_node_an_update_with_the_real_constants_makes_is_the_reference(
        entries in btree_map(name_up_to(MAX_NAME_LEN - 1), any_entry(), 0..2_500),
        batches in vec(batch(), 1..4),
    ) {
        let entries: Vec<(Name, Entry)> = entries.into_iter().collect();
        for batch in &batches {
            check_update_bytes(&entries, &batch.edits(&entries), Params::of(MapKind::Tree));
        }
    }
}

#[test]
fn updates_of_a_directory_three_levels_deep_make_the_reference_nodes() {
    let entries: BTreeMap<Name, Entry> = (0..50_000).map(numbered).collect();
    let entries: Vec<(Name, Entry)> = entries.into_iter().collect();
    let params = Params::of(MapKind::Tree);
    let (root, store) = build_by_definition_with::<TreeMap>(params, &entries);
    let old = (root.unwrap(), &store);
    // One entry changed, one put, one removed, and a run of each, here and there.
    let (name, _) = &entries[1_234];
    let changed = (name.clone(), Some(numbered(99_999).1));
    check_update_of(&entries, old, std::slice::from_ref(&changed), params);
    let put = (Name::new(format!("{name}+")).unwrap(), Some(numbered(7).1));
    check_update_of(&entries, old, std::slice::from_ref(&put), params);
    let removed = (entries[40_000].0.clone(), None);
    check_update_of(&entries, old, std::slice::from_ref(&removed), params);
    let mut run: Vec<(Name, Option<Entry>)> = entries[20_000..20_300]
        .iter()
        .enumerate()
        .map(|(i, (name, entry))| match i % 3 {
            0 => (name.clone(), None),
            1 => (name.clone(), Some(numbered(u32::try_from(i).unwrap()).1)),
            _ => (Name::new(format!("{name}+")).unwrap(), Some(*entry)),
        })
        .collect();
    run.sort_by(|a, b| a.0.cmp(&b.0));
    check_update_of(&entries, old, &run, params);
}
