//! The decoders of nodes against the reference, the decoders as they were first written:
//! both must refuse the same bytes, and accept the others as the same node. And against the
//! oracle, the decoder as it was before nodes were read without building their items
//! ([`old`]): the same error for the bytes refused, the same node and the same facts for the
//! others.
//!
//! The bytes come from the builders, with small constants and with the real ones; from
//! those nodes changed by one byte; and from values shaped like nodes, with items right or
//! wrong, encoded with a random envelope.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::OnceLock;

use proptest::collection::vec;
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::TestRunner;

use super::{FILE_CHANGES, Subject, TREE, file_changes, hash, old, tree_entries};
use crate::Hash;
use crate::cbor::{self, Value};
use crate::changeset::{FileChange, FileChangeList, FileChangeMap, FileChangesBuilder, FileKind};
use crate::id::{ChangesetId, ContentId, TreeId};
use crate::object::{ObjectError, ObjectType};
use crate::path::{Name, RepoPath};
use crate::shard::{Decoded, Map, MapKind, NewObject, Node, Params, reference};
use crate::tree::{Entry, Rollup, TreeBuilder, TreeMap, TreeRoot, TreeShard};

/// Both results the same: both refusals, or the same node. Says whether it was accepted.
fn same<T: PartialEq + Debug>(
    new: Result<T, ObjectError>,
    old: Result<T, ObjectError>,
    bytes: &[u8],
) -> bool {
    match (new, old) {
        (Ok(new), Ok(old)) => {
            assert_eq!(new, old, "the decoders give two nodes for {bytes:02x?}");
            true
        }
        (Err(_), Err(_)) => false,
        (new, old) => panic!("the decoders disagree on {bytes:02x?}: {new:?}, and {old:?}"),
    }
}

/// The decoder and the old one, its oracle, give exactly the same: the same error, or the
/// same node with the same facts.
fn same_as_old<M: Map>(
    new: Result<Decoded<M>, ObjectError>,
    old: Result<old::Decoded<M>, ObjectError>,
    bytes: &[u8],
) where
    M::Key: Debug + PartialEq,
    M::Value: Debug + PartialEq,
    M::Pointer: Debug + PartialEq,
{
    let (new, old) = match (new, old) {
        (Ok(new), Ok(old)) => (new, old),
        (Err(new), Err(old)) => {
            assert_eq!(
                new, old,
                "the decoder and the old one refuse {bytes:02x?} differently"
            );
            return;
        }
        (new, old) => panic!(
            "the decoder and the old one disagree on {bytes:02x?}: {:?}, and {:?}",
            new.err(),
            old.err()
        ),
    };
    match (&new.node, &old.node) {
        (Node::Entries(new), Node::Entries(old)) => assert_eq!(new, old, "the entries"),
        (Node::Pointers(new_level, new), Node::Pointers(old_level, old)) => {
            assert_eq!((new_level, new), (old_level, old), "the pointers");
        }
        _ => panic!("the decoder and the old one give nodes of two kinds for {bytes:02x?}"),
    }
    assert_eq!(
        new.entries_size, old.entries_size,
        "the size of the entries"
    );
    assert_eq!(new.closed, old.closed, "whether the node ends at a cut");
    assert_eq!(new.sizes, old.sizes, "the size of each item");
    assert_eq!(new.items, old.items, "where the items are");
    assert_eq!(
        new.tested, old.tested,
        "what the hash test said of each item"
    );
}

/// Decodes `bytes` both ways as an object of type `ty`, with the constants `params`, and
/// checks that they agree. Says whether they were accepted.
///
/// The decoder agrees exactly with the old one, its oracle, too: the same error for bytes
/// refused.
///
/// Of a node accepted, what decoding found besides the node, which the readers and updates
/// use, is also what the reference measures by encoding the node: the size of its entries,
/// whether the cut rule ends it at its last item, the size of each item and where the items
/// are, and what the hash test said of each item.
fn agree(ty: ObjectType, bytes: &[u8], params: Params) -> bool {
    match ty {
        ObjectType::Tree => {
            same_as_old(
                TreeMap::decode_root(bytes, params),
                old::decode_root::<TreeMap>(bytes, params),
                bytes,
            );
            let new = TreeRoot::decode_with(bytes, params);
            let accepted = same(new, reference::tree_root(bytes, params), bytes);
            if accepted {
                let decoded = TreeMap::decode_root(bytes, params).unwrap();
                let flat = decoded.node.level() == 0;
                check_facts(&decoded, bytes, params, flat);
            }
            accepted
        }
        ObjectType::TreeShard => {
            same_as_old(
                TreeMap::decode_shard(bytes, params),
                old::decode_shard::<TreeMap>(bytes, params),
                bytes,
            );
            let new = TreeShard::decode_with(bytes, params);
            let accepted = same(new, reference::tree_shard(bytes, params), bytes);
            if accepted {
                check_facts(
                    &TreeMap::decode_shard(bytes, params).unwrap(),
                    bytes,
                    params,
                    false,
                );
            }
            accepted
        }
        ObjectType::FileChangeList => {
            same_as_old(
                FileChangeMap::decode_root(bytes, params),
                old::decode_root::<FileChangeMap>(bytes, params),
                bytes,
            );
            same_as_old(
                FileChangeMap::decode_shard(bytes, params),
                old::decode_shard::<FileChangeMap>(bytes, params),
                bytes,
            );
            let new = FileChangeList::decode_with(bytes, params);
            let accepted = same(new, reference::file_change_list(bytes, params), bytes);
            if accepted {
                let decoded = FileChangeMap::decode_shard(bytes, params).unwrap();
                check_facts(&decoded, bytes, params, false);
                let root = FileChangeMap::decode_root(bytes, params).unwrap();
                assert_eq!(root.entries_size, decoded.entries_size);
            }
            accepted
        }
        _ => unreachable!("not a node: {ty:?}"),
    }
}

/// Checks what decoding found of a node of `bytes` besides its items against what the
/// reference measures: a flat map is not cut.
fn check_facts<M: Map>(decoded: &Decoded<M>, bytes: &[u8], params: Params, flat: bool) {
    assert_eq!(
        decoded.entries_size,
        reference::entries_size(&decoded.node),
        "the size of the entries"
    );
    let closed = !flat && reference::closed(&decoded.node, params);
    assert_eq!(decoded.closed, closed, "whether the node ends at a cut");
    let encodings = reference::item_encodings(&decoded.node);
    let sizes: Vec<usize> = encodings.iter().map(Vec::len).collect();
    assert_eq!(decoded.sizes, sizes, "the size of each item");
    assert_eq!(
        bytes.get(decoded.items.clone()),
        Some(encodings.concat().as_slice()),
        "where the items are"
    );
    let tested = if flat {
        Vec::new()
    } else {
        reference::tested(&decoded.node, params)
    };
    assert_eq!(
        decoded.tested, tested,
        "what the hash test said of each item"
    );
}

/// The three types of nodes.
const NODES: [ObjectType; 3] = [
    ObjectType::Tree,
    ObjectType::TreeShard,
    ObjectType::FileChangeList,
];

/// Decodes `bytes` both ways as each type of node: they agree on each. Says how many
/// accepted them.
fn agree_on_any(bytes: &[u8], params: Params) -> usize {
    NODES
        .into_iter()
        .filter(|&ty| agree(ty, bytes, params))
        .count()
}

/// Checks that both decoders accept every object built, as the same node.
fn agree_on_built(objects: &[NewObject], params: Params) {
    for object in objects {
        assert!(
            agree(object.ty, &object.bytes, params),
            "a node built is refused"
        );
    }
}

/// The objects of a tree of `entries`, built with `params`, the root last.
fn tree_objects(entries: &[(Name, Entry)], params: Params) -> Vec<NewObject> {
    let mut objects = Vec::new();
    let mut builder = TreeBuilder::with_params(params, |object| objects.push(object));
    for (name, entry) in entries {
        builder.push(name.clone(), *entry).unwrap();
    }
    builder.finish().unwrap();
    objects
}

/// Two parents, which copies may come from.
fn parents() -> [ChangesetId; 2] {
    [
        ChangesetId::from_hash(Hash::from_bytes([1; 32])),
        ChangesetId::from_hash(Hash::from_bytes([2; 32])),
    ]
}

/// The nodes of a list of `changes`, built with `params`, the top one last; none if the
/// changes are inline.
fn change_objects(changes: &[(RepoPath, FileChange)], params: Params) -> Vec<NewObject> {
    let mut objects = Vec::new();
    let mut builder =
        FileChangesBuilder::with_params(params, &parents(), |object| objects.push(object));
    for (path, change) in changes {
        builder.push(path.clone(), change.clone()).unwrap();
    }
    builder.finish().unwrap();
    objects
}

fn path() -> impl Strategy<Value = RepoPath> {
    "[a-d]{1,4}(/[a-d]{1,4}){0,2}".prop_map(|s| RepoPath::new(s).unwrap())
}

/// A change of any shape: of any kind and size, copied from a parent or not, or a deletion.
fn any_file_change() -> impl Strategy<Value = FileChange> {
    let kind = (0..3u64).prop_map(|code| FileKind::from_code(code).unwrap());
    let copy = prop::option::of((path(), any::<bool>()));
    prop_oneof![
        3 => (hash(), any::<u64>(), kind, copy).prop_map(|(h, size, kind, copy)| {
            FileChange::Change {
                content: ContentId::from_hash(h),
                size,
                kind,
                copy_from: copy.map(|(path, second)| (path, parents()[usize::from(second)])),
            }
        }),
        1 => Just(FileChange::Delete),
    ]
}

/// Lists of changes of any shape that obey the rules.
fn any_file_changes(max: usize) -> impl Strategy<Value = Vec<(RepoPath, FileChange)>> {
    prop::collection::btree_map(path(), any_file_change(), 0..max).prop_map(|map| {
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

/// A change of `bytes`: one byte set, put in, or taken out, at `at`.
#[derive(Clone, Debug)]
enum Edit {
    Set(prop::sample::Index, u8),
    Insert(prop::sample::Index, u8),
    Remove(prop::sample::Index),
}

fn edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        4 => (any::<prop::sample::Index>(), any::<u8>()).prop_map(|(at, byte)| Edit::Set(at, byte)),
        1 => (any::<prop::sample::Index>(), any::<u8>()).prop_map(|(at, byte)| Edit::Insert(at, byte)),
        1 => any::<prop::sample::Index>().prop_map(Edit::Remove),
    ]
}

impl Edit {
    fn apply(&self, bytes: &[u8]) -> Vec<u8> {
        let mut bytes = bytes.to_vec();
        match *self {
            Self::Set(at, byte) => {
                let at = at.index(bytes.len());
                bytes[at] = byte;
            }
            Self::Insert(at, byte) => bytes.insert(at.index(bytes.len() + 1), byte),
            Self::Remove(at) => {
                bytes.remove(at.index(bytes.len()));
            }
        }
        bytes
    }
}

// Values shaped like nodes: maps of a list of items and a level, the items made from the
// shapes of entries and pointers, right or with one element wrong.

/// An element in the place of another: of any type, and of the lengths and texts that are
/// nearly right.
fn wrong_element() -> impl Strategy<Value = Value> {
    let texts = ["a", "b", "ab", "", ".", "..", "a/b", "a\0", "b/c", "z"];
    prop_oneof![
        prop::sample::select(texts.to_vec()).prop_map(|s| Value::Text(s.to_owned())),
        (0..6u64).prop_map(Value::Unsigned),
        any::<u64>().prop_map(Value::Unsigned),
        any::<u64>().prop_map(Value::Negative),
        prop::sample::select(vec![0_usize, 31, 32, 33]).prop_map(|len| Value::Bytes(vec![7; len])),
        any::<bool>().prop_map(Value::Bool),
        Just(Value::Map(Vec::new())),
        Just(Value::Array(Vec::new())),
    ]
}

/// A name or a path, from a few, so that items are sometimes in order and sometimes twice.
fn key_text() -> impl Strategy<Value = Value> {
    let keys = ["a", "b", "c", "ab", "a/b", "b/a", "c/d/e"];
    prop::sample::select(keys.to_vec()).prop_map(|s| Value::Text(s.to_owned()))
}

fn small() -> impl Strategy<Value = Value> {
    prop_oneof![
        3 => (0..30u64).prop_map(Value::Unsigned),
        1 => any::<u64>().prop_map(Value::Unsigned),
    ]
}

fn hash_value() -> impl Strategy<Value = Value> {
    any::<u8>().prop_map(|byte| Value::Bytes(vec![byte; 32]))
}

/// The value of a file change, right or nearly.
fn change_value() -> impl Strategy<Value = Value> {
    let copy = (key_text(), hash_value()).prop_map(|(path, id)| Value::Array(vec![path, id]));
    prop_oneof![
        1 => Just(Value::Map(Vec::new())),
        3 => (hash_value(), small(), 0..4u64, prop::option::of(copy)).prop_map(|(id, size, kind, copy)| {
            let mut fields = vec![(0, id), (1, size), (2, Value::Unsigned(kind))];
            fields.extend(copy.map(|copy| (3, copy)));
            Value::Map(fields)
        }),
        1 => (hash_value(), small()).prop_map(|(id, size)| Value::Map(vec![(0, id), (1, size)])),
    ]
}

/// An item of any of the shapes of the two maps.
fn item_shape() -> impl Strategy<Value = Vec<Value>> {
    prop_oneof![
        // A file of a tree.
        (key_text(), 0..3u64, hash_value(), small()).prop_map(|(name, kind, id, size)| vec![
            name,
            Value::Unsigned(kind),
            id,
            size
        ]),
        // A directory.
        (key_text(), hash_value(), small(), small(), small()).prop_map(
            |(name, id, files, dirs, bytes)| vec![name, Value::Unsigned(3), id, files, dirs, bytes]
        ),
        // A pointer of a tree.
        (
            key_text(),
            hash_value(),
            small(),
            small(),
            small(),
            small(),
            small()
        )
            .prop_map(|(name, id, files, dirs, bytes, count, size)| {
                vec![
                    name,
                    Value::Unsigned(4),
                    id,
                    files,
                    dirs,
                    bytes,
                    count,
                    size,
                ]
            }),
        // A file change.
        (key_text(), change_value()).prop_map(|(path, change)| vec![path, change]),
        // A pointer of a list of file changes.
        (key_text(), hash_value(), small(), small())
            .prop_map(|(path, id, count, size)| vec![path, id, count, size]),
    ]
}

/// What is done to an item: nothing, or one element replaced, taken out or added.
#[derive(Clone, Debug)]
enum Flaw {
    None,
    Replace(prop::sample::Index, Value),
    Remove(prop::sample::Index),
    Add(Value),
}

fn flaw() -> impl Strategy<Value = Flaw> {
    prop_oneof![
        6 => Just(Flaw::None),
        2 => (any::<prop::sample::Index>(), wrong_element()).prop_map(|(at, v)| Flaw::Replace(at, v)),
        1 => any::<prop::sample::Index>().prop_map(Flaw::Remove),
        1 => wrong_element().prop_map(Flaw::Add),
    ]
}

fn item_value() -> impl Strategy<Value = Value> {
    prop_oneof![
        12 => (item_shape(), flaw()).prop_map(|(mut items, flaw)| {
            match flaw {
                Flaw::None => {}
                Flaw::Replace(at, value) => {
                    let at = at.index(items.len());
                    items[at] = value;
                }
                Flaw::Remove(at) => {
                    items.remove(at.index(items.len()));
                }
                Flaw::Add(value) => items.push(value),
            }
            Value::Array(items)
        }),
        1 => wrong_element(),
    ]
}

/// A value shaped like a node: a map of a list of items, a level, and rarely a field no node
/// has.
fn node_value() -> impl Strategy<Value = Value> {
    let level = prop_oneof![
        4 => (0..4u64).prop_map(Value::Unsigned),
        1 => prop::sample::select(vec![255_u64, 256, u64::MAX]).prop_map(Value::Unsigned),
        1 => wrong_element(),
    ];
    let items = prop_oneof![
        8 => vec(item_value(), 1..6).prop_map(Value::Array),
        1 => Just(Value::Array(Vec::new())),
        1 => wrong_element(),
    ];
    (
        prop::option::of(items),
        prop::option::of(level),
        prop::option::weighted(0.05, small()),
    )
        .prop_map(|(items, level, other)| {
            let mut fields = Vec::new();
            fields.extend(items.map(|items| (0, items)));
            fields.extend(level.map(|level| (1, level)));
            fields.extend(other.map(|other| (2, other)));
            Value::Map(fields)
        })
}

/// Constants under which a few items of every shape fill a node: what values shaped like
/// nodes are decoded with, besides the real ones.
const FEW: Params = Params {
    limit: 300,
    flat: 300,
    minimum: 60,
    unit: u64::MAX / 100,
    largest_item: 120,
};

/// [`FEW`] with a flat limit below the limit: a flat map past it must make one node.
const FEW_FLAT: Params = Params { flat: 100, ..FEW };

/// The small constants of trees with the flat limit at the limit.
const TREE_LIMIT: Params = Params { flat: 400, ..TREE };

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn every_node_of_a_tree_decodes_the_same_both_ways(entries in tree_entries(400)) {
        agree_on_built(&tree_objects(&entries, TREE), TREE);
        agree_on_built(&tree_objects(&entries, TREE_LIMIT), TREE_LIMIT);
    }

    #[test]
    fn every_node_of_a_list_of_changes_decodes_the_same_both_ways(
        changes in any_file_changes(400),
        plain in file_changes(400),
    ) {
        agree_on_built(&change_objects(&changes, FILE_CHANGES), FILE_CHANGES);
        agree_on_built(&FileChangeMap::build(&plain).objects, FILE_CHANGES);
    }

    #[test]
    fn a_node_changed_by_one_byte_decodes_the_same_both_ways(
        entries in tree_entries(200),
        changes in any_file_changes(200),
        pick in any::<prop::sample::Index>(),
        edits in vec(edit(), 1..4),
    ) {
        let trees = tree_objects(&entries, TREE);
        let lists = change_objects(&changes, FILE_CHANGES);
        let (objects, params) = if pick.index(2) == 0 || lists.is_empty() {
            (trees, TREE)
        } else {
            (lists, FILE_CHANGES)
        };
        let object = pick.get(&objects);
        for edit in &edits {
            let bytes = edit.apply(&object.bytes);
            agree_on_any(&bytes, params);
            agree_on_any(&bytes, FEW);
            agree_on_any(&bytes, FEW_FLAT);
            agree_on_any(&bytes, TREE_LIMIT);
        }
    }

    #[test]
    fn values_shaped_like_nodes_decode_the_same_both_ways(
        value in node_value(),
        tag in prop::sample::select(vec![0x20_u8, 0x21, 0x11]),
        version in prop_oneof![9 => Just(1_u8), 1 => any::<u8>()],
    ) {
        let mut bytes = vec![tag, version];
        bytes.extend(cbor::encode(&value).unwrap());
        let real = [Params::of(MapKind::Tree), Params::of(MapKind::FileChanges)];
        for params in [FEW, FEW_FLAT].into_iter().chain(real) {
            agree_on_any(&bytes, params);
        }
    }

    #[test]
    fn random_bytes_decode_the_same_both_ways(
        tag in prop::sample::select(vec![0x20_u8, 0x21, 0x11, 0x10]),
        payload in vec(any::<u8>(), 0..64),
    ) {
        let mut bytes = vec![tag, 1];
        bytes.extend(payload);
        agree_on_any(&bytes, FEW);
        agree_on_any(&bytes, FEW_FLAT);
        agree_on_any(&bytes, Params::of(MapKind::Tree));
    }
}

#[test]
fn values_shaped_like_nodes_are_sometimes_accepted() {
    // A test of the generator: values shaped like nodes reach acceptance often enough that
    // a decoder accepting too much or too little shows.
    let mut runner = TestRunner::deterministic();
    let mut accepted = 0;
    for _ in 0..4_000 {
        let value = node_value().new_tree(&mut runner).unwrap().current();
        let bytes = cbor::encode(&value).unwrap();
        for tag in [0x20_u8, 0x21, 0x11] {
            let mut object = vec![tag, 1];
            object.extend(&bytes);
            accepted += agree_on_any(&object, FEW);
        }
    }
    assert!(accepted >= 500, "{accepted} accepted");
}

// The real constants.

/// File `i`, or every eighth a directory, with a name of 4 to 40 bytes.
fn entry(i: u32) -> (Name, Entry) {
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

/// Change `i`, of any shape.
fn change(i: u32) -> (RepoPath, FileChange) {
    let path = RepoPath::new(format!("d{}/f{i:06}", i % 7)).unwrap();
    let n = u64::from(i);
    let change = match i % 4 {
        0 => FileChange::Delete,
        1 => FileChange::Change {
            content: ContentId::of(&n.to_le_bytes()),
            size: n,
            kind: FileKind::Symlink,
            copy_from: Some((RepoPath::new("from/here").unwrap(), parents()[0])),
        },
        _ => FileChange::Change {
            content: ContentId::of(&n.to_le_bytes()),
            size: n << 33,
            kind: FileKind::Executable,
            copy_from: None,
        },
    };
    (path, change)
}

/// The objects of trees and lists of changes of several sizes, with the real constants: flat
/// and sharded, one level and several. Built once.
fn real_objects() -> &'static [(NewObject, Params)] {
    static OBJECTS: OnceLock<Vec<(NewObject, Params)>> = OnceLock::new();
    OBJECTS.get_or_init(|| {
        let tree = Params::of(MapKind::Tree);
        let lists = Params::of(MapKind::FileChanges);
        let mut objects = Vec::new();
        for size in [0, 1, 2, 300, 1_400, 1_600, 5_000, 40_000] {
            let entries: BTreeMap<Name, Entry> = (0..size).map(entry).collect();
            let entries: Vec<(Name, Entry)> = entries.into_iter().collect();
            let built = tree_objects(&entries, tree);
            objects.extend(built.into_iter().map(|object| (object, tree)));
        }
        for size in [1, 900, 2_000, 30_000] {
            let changes: BTreeMap<RepoPath, FileChange> = (0..size).map(change).collect();
            let changes: Vec<(RepoPath, FileChange)> = changes.into_iter().collect();
            let built = change_objects(&changes, lists);
            objects.extend(built.into_iter().map(|object| (object, lists)));
        }
        objects
    })
}

#[test]
fn every_node_built_with_the_real_constants_decodes_the_same_both_ways() {
    let objects = real_objects();
    for (object, params) in objects {
        assert!(
            agree(object.ty, &object.bytes, *params),
            "a node built is refused"
        );
    }
    let shards = objects
        .iter()
        .filter(|(object, _)| object.ty == ObjectType::TreeShard)
        .count();
    let lists = objects
        .iter()
        .filter(|(object, _)| object.ty == ObjectType::FileChangeList)
        .count();
    assert!(
        shards > 20 && lists > 20,
        "{shards} shards, {lists} nodes of changes"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn a_node_of_the_real_constants_changed_by_one_byte_decodes_the_same_both_ways(
        pick in any::<prop::sample::Index>(),
        edit in edit(),
    ) {
        let (object, params) = pick.get(real_objects());
        agree_on_any(&edit.apply(&object.bytes), *params);
    }
}
