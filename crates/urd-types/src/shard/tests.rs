//! Properties of the layout, with small constants: maps of a few hundred entries are then
//! several levels deep. The public functions always use the real constants; these tests reach
//! the private parameter.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::{self, Future};
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::mpsc;
use std::time::Duration;

use proptest::collection::btree_map;
use proptest::prelude::*;

use super::{
    AsyncWalk, Change, Cutter, ENTRY_ESTIMATE, EntryOf, Fetch, LIMIT, Map, MapKind, NewObject,
    Node, Params, Start, Walk, boundary_hash, encode_node, encoded_len, first_cut, lookup, now,
};
use crate::Hash;
use crate::cbor::Value;
use crate::changeset::{
    FileChange, FileChangeMap, FileChanges, FileChangesBuilder, FileKind, check_file_changes_with,
};
use crate::id::{ConflictId, ContentId, TreeId};
use crate::object::{self, ObjectType};
use crate::path::{MAX_NAME_LEN, Name, RepoPath};
use crate::tree::{self, Entry, Rollup, Tree, TreeBuilder, TreeMap};

mod checked;
mod decode;
mod encode;
mod flat;
mod old;

/// Small constants for trees: the largest generated entry is 72 bytes, the largest pointer
/// 90. A pointer alone may reach the minimum, so that the rule that a node above level 0 holds
/// two pointers before a natural cut matters.
///
/// As with the real constants of trees, the flat limit is the target, far below the limit: a
/// map past it is flat only when the rule makes one node of it. (`flat` runs the main
/// properties at other flat limits too, the limit among them.)
const TREE: Params = Params {
    limit: 400,
    flat: 150,
    minimum: 60,
    unit: u64::MAX / 150,
    largest_item: 100,
};

/// Small constants for file changes: the largest generated change takes 64 bytes, the
/// largest pointer 68. As for trees, a pointer alone may reach the minimum. As with the real
/// constants of file changes, the flat limit is the limit.
const FILE_CHANGES: Params = Params {
    limit: 600,
    flat: 600,
    minimum: 45,
    unit: u64::MAX / 200,
    largest_item: 150,
};

/// How long one comparison of the tests may take: past it, the process ends (see [`Watch`]).
const COMPARISON_LIMIT: Duration = Duration::from_secs(60);

/// A watch on a comparison, held while it runs: if it is not dropped within
/// [`COMPARISON_LIMIT`], it ends the process, so that a comparison that never ends fails the
/// run then, rather than hold it.
struct Watch {
    _done: mpsc::Sender<()>,
}

impl Watch {
    #[allow(
        clippy::disallowed_methods,
        reason = "the watch runs beside the comparison, which never yields when it loops"
    )]
    fn new() -> Self {
        let (done, watched) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            if watched.recv_timeout(COMPARISON_LIMIT) == Err(mpsc::RecvTimeoutError::Timeout) {
                eprintln!("a comparison took longer than {COMPARISON_LIMIT:?}");
                std::process::exit(101);
            }
        });
        Self { _done: done }
    }
}

// A map under test, as the tests see it.

/// What a build gives: the root, unless the map is flat and has none of its own (inline
/// file changes), and every object it stored.
struct Built {
    root: Option<Hash>,
    objects: Vec<NewObject>,
}

/// One of the two maps, with what the tests need beyond `Map`.
trait Subject: Map {
    const PARAMS: Params;

    /// Builds with the builder under test.
    fn build(entries: &[(Self::Key, Self::Value)]) -> Built;

    /// Whether a flat map is stored as a root object.
    const FLAT_STORED: bool;

    /// Checks the whole layout with the check over the builder.
    fn check(root: Hash, store: &Store) -> bool;

    /// The same entry with another value of the same size.
    fn same_size_edit(value: &Self::Value) -> Self::Value;
}

impl Subject for TreeMap {
    const PARAMS: Params = TREE;
    const FLAT_STORED: bool = true;

    fn build(entries: &[(Name, Entry)]) -> Built {
        let mut objects = Vec::new();
        let mut builder = TreeBuilder::with_params(TREE, |object| objects.push(object));
        for (name, entry) in entries {
            builder.push(name.clone(), *entry).unwrap();
        }
        let root = builder.finish().unwrap();
        Built {
            root: Some(root.hash()),
            objects,
        }
    }

    fn check(root: Hash, store: &Store) -> bool {
        tree::check_layout_with(TREE, TreeId::from_hash(root), reader(store)).is_ok()
    }

    fn same_size_edit(value: &Entry) -> Entry {
        match *value {
            Entry::File {
                content,
                size,
                kind,
            } => Entry::File {
                content: ContentId::of(content.hash().as_bytes()),
                size,
                kind,
            },
            Entry::Dir { tree, rollup } => Entry::Dir {
                tree: TreeId::of(tree.hash().as_bytes()),
                rollup,
            },
            Entry::Conflict { conflict } => Entry::Conflict {
                conflict: ConflictId::of(conflict.hash().as_bytes()),
            },
        }
    }
}

impl Subject for FileChangeMap {
    const PARAMS: Params = FILE_CHANGES;
    const FLAT_STORED: bool = false;

    fn build(entries: &[(RepoPath, FileChange)]) -> Built {
        let mut objects = Vec::new();
        let mut builder =
            FileChangesBuilder::with_params(FILE_CHANGES, &[], |object| objects.push(object));
        for (path, change) in entries {
            builder.push(path.clone(), change.clone()).unwrap();
        }
        let root = match builder.finish().unwrap().file_changes {
            FileChanges::Inline(_) => None,
            FileChanges::Sharded(top) => Some(top.hash()),
        };
        Built { root, objects }
    }

    fn check(root: Hash, store: &Store) -> bool {
        let top = crate::id::FileChangeListId::from_hash(root);
        check_file_changes_with(FILE_CHANGES, &[], top, reader(store)).is_ok()
    }

    fn same_size_edit(value: &FileChange) -> FileChange {
        match value {
            FileChange::Change {
                content,
                size,
                kind,
                copy_from,
            } => FileChange::Change {
                content: ContentId::of(content.hash().as_bytes()),
                size: *size,
                kind: *kind,
                copy_from: copy_from.clone(),
            },
            FileChange::Delete => FileChange::Delete,
            FileChange::Conflict { conflict } => FileChange::Conflict {
                conflict: ConflictId::of(conflict.hash().as_bytes()),
            },
        }
    }
}

type Store = BTreeMap<Hash, Vec<u8>>;

fn store_of(objects: &[NewObject]) -> Store {
    objects
        .iter()
        .map(|object| (object.hash, object.bytes.clone()))
        .collect()
}

fn reader(store: &Store) -> impl FnMut(Hash) -> Option<Vec<u8>> + '_ {
    |hash| store.get(&hash).cloned()
}

fn entry_size<M: Map>(key: &M::Key, value: &M::Value) -> usize {
    encoded_len(&M::entry_value(key, value))
}

/// Whether a map is flat, by definition: its entries fit in the flat limit, or the cut rule
/// makes one node of them at level 0.
fn is_flat<M: Map>(params: Params, entries: &[(M::Key, M::Value)]) -> bool {
    let size: usize = entries
        .iter()
        .map(|(key, value)| entry_size::<M>(key, value))
        .sum();
    size <= params.flat || {
        let items: Vec<(Vec<u8>, usize)> = entries
            .iter()
            .map(|(key, value)| (M::key_bytes(key).to_vec(), entry_size::<M>(key, value)))
            .collect();
        cut_by_definition(params, 0, &items).len() <= 1
    }
}

// The layout written out from its definition: each level cut with a plain loop over a
// `Vec`, the boundary hash computed with `blake3` itself.

/// The lengths of the nodes of one level.
fn cut_by_definition(params: Params, level: u8, items: &[(Vec<u8>, usize)]) -> Vec<usize> {
    let mut lengths = Vec::new();
    let (mut size, mut count) = (0, 0);
    for (key, item_size) in items {
        size += item_size;
        count += 1;
        let mut hasher = blake3::Hasher::new_derive_key("urd v1 shard boundary");
        hasher.update(&[level]);
        hasher.update(key);
        let hash = u64::from_le_bytes(hasher.finalize().as_bytes()[..8].try_into().unwrap());
        let threshold = params.unit * (key.len() as u64 + 40);
        let forced = size > params.limit - params.largest_item;
        let natural = size >= params.minimum && (level == 0 || count >= 2) && hash < threshold;
        if forced || natural {
            lengths.push(count);
            (size, count) = (0, 0);
        }
    }
    if count > 0 {
        lengths.push(count);
    }
    lengths
}

/// The objects of the layout of `entries` and its root, by definition.
fn build_by_definition<M: Subject>(entries: &[(M::Key, M::Value)]) -> (Option<Hash>, Store) {
    build_by_definition_with::<M>(M::PARAMS, entries)
}

/// The objects of the layout of `entries` and its root, by definition, with the constants
/// `params`.
fn build_by_definition_with<M: Subject>(
    params: Params,
    entries: &[(M::Key, M::Value)],
) -> (Option<Hash>, Store) {
    let mut store = Store::new();
    let mut put = |ty: ObjectType, bytes: Vec<u8>| {
        let hash = ty.hash(&bytes);
        store.insert(hash, bytes);
        hash
    };
    let values: Vec<Value> = entries
        .iter()
        .map(|(key, value)| M::entry_value(key, value))
        .collect();
    if is_flat::<M>(params, entries) {
        if M::FLAT_STORED {
            return (
                Some(put(M::ROOT_TYPE, encode_node(M::ROOT_TYPE, 0, values))),
                store,
            );
        }
        return (None, store);
    }
    // Each item: its key, its encoding, the totals below it, and the size of the entries
    // below it, which is its own size for an entry.
    let mut items: Vec<(M::Key, Value, M::Totals, u64)> = entries
        .iter()
        .zip(values)
        .map(|((key, value), encoded)| {
            let size = object::encode_value(&encoded).len() as u64;
            (key.clone(), encoded, M::entry_totals(value), size)
        })
        .collect();
    for level in 0..=u8::MAX {
        let sized: Vec<(Vec<u8>, usize)> = items
            .iter()
            .map(|(key, value, _, _)| (M::key_bytes(key).to_vec(), encoded_len(value)))
            .collect();
        let lengths = cut_by_definition(params, level, &sized);
        if level > 0 && lengths.len() == 1 {
            let values = items.into_iter().map(|(_, value, _, _)| value).collect();
            return (
                Some(put(M::ROOT_TYPE, encode_node(M::ROOT_TYPE, level, values))),
                store,
            );
        }
        let mut pointers = Vec::new();
        let mut rest = items.into_iter();
        for length in lengths {
            let node: Vec<_> = rest.by_ref().take(length).collect();
            let first = node[0].0.clone();
            let totals = node
                .iter()
                .fold(M::Totals::default(), |sum, (_, _, totals, _)| {
                    M::add(sum, *totals)
                });
            let mut size = 0u64;
            for (_, _, _, below) in &node {
                size += below;
            }
            let values = node.into_iter().map(|(_, value, _, _)| value).collect();
            let hash = put(M::SHARD_TYPE, encode_node(M::SHARD_TYPE, level, values));
            let pointer = M::pointer(first.clone(), hash, totals, size);
            pointers.push((first, M::pointer_value(&pointer), totals, size));
        }
        items = pointers;
    }
    panic!("more than 255 levels");
}

// The layout as stored, read level by level.

/// A node as stored: its hash, and the encodings of its items.
struct StoredNode {
    hash: Hash,
    items: Vec<Vec<u8>>,
}

/// The nodes of each level, from the root down to level 0, each level in order. Every node is
/// decoded alone with `decode`, which checks all a node shows alone.
fn levels<M: Subject>(root: Hash, store: &Store) -> Vec<Vec<StoredNode>> {
    let mut levels = Vec::new();
    let mut current = vec![(root, M::decode_root(&store[&root], M::PARAMS).unwrap().node)];
    loop {
        let mut below = Vec::new();
        let mut stored = Vec::new();
        for (hash, node) in current {
            let items = match &node {
                Node::Entries(entries) => entries
                    .iter()
                    .map(|(key, value)| object::encode_value(&M::entry_value(key, value)))
                    .collect(),
                Node::Pointers(_, pointers) => pointers
                    .iter()
                    .map(|pointer| object::encode_value(&M::pointer_value(pointer)))
                    .collect(),
            };
            if let Node::Pointers(_, pointers) = &node {
                for pointer in pointers {
                    let child = M::id(pointer);
                    below.push((
                        child,
                        M::decode_shard(&store[&child], M::PARAMS).unwrap().node,
                    ));
                }
            }
            stored.push(StoredNode { hash, items });
        }
        levels.push(stored);
        if below.is_empty() {
            return levels;
        }
        current = below;
    }
}

/// The totals of everything below a node, summed from its entries, and the sum of the sizes
/// of these entries, measured on their encodings.
fn totals_below<M: Subject>(hash: Hash, store: &Store, root: bool) -> (M::Totals, u64) {
    let node = if root {
        M::decode_root(&store[&hash], M::PARAMS).unwrap().node
    } else {
        M::decode_shard(&store[&hash], M::PARAMS).unwrap().node
    };
    match node {
        Node::Entries(entries) => {
            let totals = entries
                .iter()
                .fold(M::Totals::default(), |sum, (_, value)| {
                    M::add(sum, M::entry_totals(value))
                });
            let size = entries
                .iter()
                .map(|(key, value)| object::encode_value(&M::entry_value(key, value)).len() as u64)
                .sum();
            (totals, size)
        }
        Node::Pointers(_, pointers) => {
            let (mut totals, mut size) = (M::Totals::default(), 0);
            for pointer in &pointers {
                let (node_totals, node_size) = totals_below::<M>(M::id(pointer), store, false);
                assert!(
                    M::totals(pointer) == node_totals,
                    "a pointer's totals are what is below"
                );
                assert_eq!(
                    M::entries_size(pointer),
                    node_size,
                    "a pointer's size is the size of the entries below"
                );
                totals = M::add(totals, node_totals);
                size += node_size;
            }
            (totals, size)
        }
    }
}

/// Checks everything the rule promises of the layout of `entries`.
fn check_layout<M: Subject>(entries: &[(M::Key, M::Value)]) {
    let params = M::PARAMS;
    let built = M::build(entries);
    let store = store_of(&built.objects);
    assert_eq!(store.len(), built.objects.len(), "no object is given twice");

    // The builder is the definition.
    let (expected_root, expected) = build_by_definition::<M>(entries);
    assert_eq!(built.root, expected_root);
    assert_eq!(store, expected);

    // Flat exactly when the entries fit.
    let flat = is_flat::<M>(params, entries);
    let Some(root) = built.root else {
        assert!(flat, "only a flat map has no root");
        return;
    };
    let levels = levels::<M>(root, &store);
    assert_eq!(flat, levels.len() == 1);

    for (depth, level) in levels.iter().enumerate() {
        let number = u8::try_from(levels.len() - 1 - depth).unwrap();
        for (i, node) in level.iter().enumerate() {
            // No node holds more than the limit.
            let size: usize = node.items.iter().map(Vec::len).sum();
            assert!(size <= params.limit);
            if flat {
                continue;
            }
            // Every node ends at a cut, but the last of its level, and none goes on past one.
            let decoded = if depth == 0 {
                M::decode_root(&store[&node.hash], params).unwrap().node
            } else {
                M::decode_shard(&store[&node.hash], params).unwrap().node
            };
            let keys: Vec<&[u8]> = match &decoded {
                Node::Entries(entries) => {
                    entries.iter().map(|(key, _)| M::key_bytes(key)).collect()
                }
                Node::Pointers(_, pointers) => pointers
                    .iter()
                    .map(|pointer| M::key_bytes(M::first(pointer)))
                    .collect(),
            };
            let sizes = node.items.iter().map(Vec::len);
            let items: Vec<(&[u8], usize)> = keys.into_iter().zip(sizes).collect();
            let cut = first_cut(params, number, items.iter().copied()).unwrap();
            if i + 1 < level.len() {
                assert_eq!(cut, Some(items.len() - 1), "a node not last is closed");
            } else {
                assert!(cut.is_none() || cut == Some(items.len() - 1));
            }
        }
    }
    if !flat {
        // At least two nodes at level 0, and two pointers in the root.
        assert!(levels.last().unwrap().len() >= 2);
        assert!(levels[0][0].items.len() >= 2);
        // Pointers carry the totals and the size below them.
        let (all, size) = totals_below::<M>(root, &store, true);
        let sum = entries
            .iter()
            .fold(M::Totals::default(), |sum, (_, value)| {
                M::add(sum, M::entry_totals(value))
            });
        assert!(all == sum);
        let entries_size: usize = entries
            .iter()
            .map(|(key, value)| entry_size::<M>(key, value))
            .sum();
        assert_eq!(size, entries_size as u64);
    }

    // Read back whole, entry by entry, and checked.
    let read: Vec<(M::Key, M::Value)> = Walk::<M, _>::new(params, root, reader(&store))
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(read.len(), entries.len());
    for ((key, _), (expected, _)) in read.iter().zip(entries) {
        assert!(key == expected);
    }
    for (key, value) in entries.iter().step_by(7) {
        let found = lookup::<M, _>(params, root, M::key_bytes(key), reader(&store)).unwrap();
        let found = found.map(|found| M::entry_value(key, &found));
        assert_eq!(found, Some(M::entry_value(key, value)));
    }
    assert!(M::check(root, &store));
}

/// The node hashes of each level of a stored map, from the root down.
fn hashes<M: Subject>(built: &Built) -> Option<Vec<Vec<Hash>>> {
    let store = store_of(&built.objects);
    let levels = levels::<M>(built.root?, &store);
    Some(
        levels
            .iter()
            .map(|level| level.iter().map(|node| node.hash).collect())
            .collect(),
    )
}

/// Checks locality between the layouts of two maps that differ by one entry, present in
/// `larger` only: at each level, the nodes before the first changed item are the same, and
/// after the first cut both make at or past the end of the changed items, so are all
/// nodes.
fn check_locality<M: Subject>(smaller: &[(M::Key, M::Value)], larger: &[(M::Key, M::Value)]) {
    let a = M::build(smaller);
    let b = M::build(larger);
    let (Some(root_a), Some(root_b)) = (a.root, b.root) else {
        return;
    };
    let levels_a = levels::<M>(root_a, &store_of(&a.objects));
    let levels_b = levels::<M>(root_b, &store_of(&b.objects));
    if levels_a.len() == 1 || levels_b.len() == 1 {
        return;
    }
    // Compare levels from level 0 up, as far as both go.
    for (level_a, level_b) in levels_a.iter().rev().zip(levels_b.iter().rev()) {
        check_level_locality(level_a, level_b);
    }
}

/// Locality on one level: see [`check_locality`].
fn check_level_locality(a: &[StoredNode], b: &[StoredNode]) {
    let items_a: Vec<&Vec<u8>> = a.iter().flat_map(|node| &node.items).collect();
    let items_b: Vec<&Vec<u8>> = b.iter().flat_map(|node| &node.items).collect();
    let common = items_a.len().min(items_b.len());
    let prefix = (0..common)
        .take_while(|&i| items_a[i] == items_b[i])
        .count();
    let suffix = (0..common - prefix)
        .take_while(|&i| items_a[items_a.len() - 1 - i] == items_b[items_b.len() - 1 - i])
        .count();

    // Nodes wholly before the first changed item, and ended by a cut, are the same. (The
    // last node of a level ends where the level does, not at a cut.)
    let mut end = 0;
    for (i, (node_a, node_b)) in a.iter().zip(b).enumerate() {
        end += node_a.items.len();
        if end > prefix || i + 1 == a.len() || i + 1 == b.len() {
            break;
        }
        assert_eq!(node_a.hash, node_b.hash, "a node before the change changed");
    }

    // The ends of the nodes, as positions counted from the end of the level.
    let ends_from_last = |nodes: &[StoredNode], total: usize| -> Vec<usize> {
        let mut ends = Vec::new();
        let mut position = 0;
        for node in nodes {
            position += node.items.len();
            ends.push(total - position);
        }
        ends
    };
    let ends_a = ends_from_last(a, items_a.len());
    let ends_b = ends_from_last(b, items_b.len());
    // The first cut both make with only common items after it: from there on, the same
    // items are cut the same way.
    let Some(&rejoin) = ends_b
        .iter()
        .filter(|&&left| left <= suffix && ends_a.contains(&left))
        .max()
    else {
        return;
    };
    let after = |nodes: &[StoredNode], ends: &[usize]| -> Vec<Hash> {
        nodes
            .iter()
            .zip(ends)
            .filter(|&(_, &left)| left < rejoin)
            .map(|(node, _)| node.hash)
            .collect()
    };
    assert_eq!(
        after(a, &ends_a),
        after(b, &ends_b),
        "the layouts don't join again after a common cut"
    );
}

/// Checks that changing one value without changing its size changes one node per level.
fn check_same_size_edit<M: Subject>(entries: &[(M::Key, M::Value)], at: prop::sample::Index) {
    if entries.is_empty() {
        return;
    }
    let i = at.index(entries.len());
    let mut edited = entries.to_vec();
    edited[i].1 = M::same_size_edit(&edited[i].1);
    let (key, value) = &entries[i];
    if M::entry_value(key, value) == M::entry_value(key, &edited[i].1) {
        // A deletion has no other value.
        return;
    }
    assert_eq!(
        entry_size::<M>(&entries[i].0, &entries[i].1),
        entry_size::<M>(&edited[i].0, &edited[i].1)
    );
    let (Some(before), Some(after)) = (
        hashes::<M>(&M::build(entries)),
        hashes::<M>(&M::build(&edited)),
    ) else {
        return;
    };
    assert_eq!(before.len(), after.len());
    for (level_before, level_after) in before.iter().zip(&after) {
        assert_eq!(level_before.len(), level_after.len());
        let changed = level_before
            .iter()
            .zip(level_after)
            .filter(|(a, b)| a != b)
            .count();
        assert_eq!(changed, 1, "exactly one node per level changes");
    }
}

// Generated maps.

fn hash() -> impl Strategy<Value = Hash> {
    any::<[u8; 32]>().prop_map(Hash::from_bytes)
}

fn tree_entry() -> impl Strategy<Value = Entry> {
    prop_oneof![
        4 => (hash(), 0..100_000u64, 0..3u64).prop_map(|(h, size, kind)| Entry::File {
            content: ContentId::from_hash(h),
            size,
            kind: FileKind::from_code(kind).unwrap(),
        }),
        1 => (hash(), any::<(u64, u64, u64)>()).prop_map(|(h, (files, dirs, bytes))| Entry::Dir {
            tree: TreeId::from_hash(h),
            rollup: Rollup { files, dirs, bytes },
        }),
        1 => hash().prop_map(|h| Entry::Conflict {
            conflict: ConflictId::from_hash(h),
        }),
    ]
}

fn tree_entries(max: usize) -> impl Strategy<Value = Vec<(Name, Entry)>> {
    let name = "[a-z]{1,8}".prop_map(|s| Name::new(s).unwrap());
    btree_map(name, tree_entry(), 0..max).prop_map(|map| map.into_iter().collect())
}

fn file_change() -> impl Strategy<Value = FileChange> {
    prop_oneof![
        3 => (hash(), 0..100_000u64).prop_map(|(h, size)| FileChange::Change {
            content: ContentId::from_hash(h),
            size,
            kind: FileKind::Regular,
            copy_from: None,
        }),
        1 => Just(FileChange::Delete),
        1 => hash().prop_map(|h| FileChange::Conflict {
            conflict: ConflictId::from_hash(h),
        }),
    ]
}

/// Lists of changes that obey the rules: a change nested in a path that is not deleted is
/// dropped.
fn file_changes(max: usize) -> impl Strategy<Value = Vec<(RepoPath, FileChange)>> {
    let path = "[a-d]{1,4}(/[a-d]{1,4}){0,2}".prop_map(|s| RepoPath::new(s).unwrap());
    btree_map(path, file_change(), 0..max).prop_map(|map| {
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

/// The map with one more entry, unless its key is already there.
fn with_one_more<K: Ord + Clone, V: Clone>(
    entries: &[(K, V)],
    extra: (K, V),
) -> Option<Vec<(K, V)>> {
    let mut larger: BTreeMap<K, V> = entries.iter().cloned().collect();
    if larger.insert(extra.0, extra.1).is_some() {
        return None;
    }
    Some(larger.into_iter().collect())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn trees_are_laid_out_as_the_rule_says(entries in tree_entries(400)) {
        check_layout::<TreeMap>(&entries);
    }

    #[test]
    fn file_change_lists_are_laid_out_as_the_rule_says(changes in file_changes(400)) {
        check_layout::<FileChangeMap>(&changes);
    }

    #[test]
    fn a_tree_edit_of_the_same_size_changes_one_node_per_level(
        entries in tree_entries(400),
        at in any::<prop::sample::Index>(),
    ) {
        check_same_size_edit::<TreeMap>(&entries, at);
    }

    #[test]
    fn a_file_change_edit_of_the_same_size_changes_one_node_per_level(
        changes in file_changes(400),
        at in any::<prop::sample::Index>(),
    ) {
        check_same_size_edit::<FileChangeMap>(&changes, at);
    }

    #[test]
    fn one_more_tree_entry_changes_the_layout_only_near_it(
        entries in tree_entries(400),
        name in "[a-z]{1,8}",
        entry in tree_entry(),
    ) {
        let extra = (Name::new(name).unwrap(), entry);
        if let Some(larger) = with_one_more(&entries, extra) {
            check_locality::<TreeMap>(&entries, &larger);
        }
    }

    #[test]
    fn one_more_file_change_changes_the_layout_only_near_it(
        changes in file_changes(400),
        index in any::<prop::sample::Index>(),
    ) {
        // Leaving one change out keeps the rules: it only removes a neighbour.
        if !changes.is_empty() {
            let i = index.index(changes.len());
            let mut smaller = changes.clone();
            smaller.remove(i);
            check_locality::<FileChangeMap>(&smaller, &changes);
        }
    }
}

#[test]
fn the_small_constants_bound_the_generated_items() {
    // The largest generated tree entry and pointer, and file change.
    let name = Name::new("zzzzzzzz").unwrap();
    let dir = Entry::Dir {
        tree: TreeId::from_hash(Hash::from_bytes([0xff; 32])),
        rollup: Rollup {
            files: u64::MAX,
            dirs: u64::MAX,
            bytes: u64::MAX,
        },
    };
    assert_eq!(entry_size::<TreeMap>(&name, &dir), 72);
    let pointer = tree::TreePointer {
        first: name,
        shard: crate::id::TreeShardId::from_hash(Hash::from_bytes([0xff; 32])),
        rollup: Rollup {
            files: u64::MAX,
            dirs: u64::MAX,
            bytes: u64::MAX,
        },
        count: u64::MAX,
        entries_size: u64::MAX,
    };
    assert_eq!(pointer.size(), 90);
    assert!(pointer.size() <= TREE.largest_item);
    let path = RepoPath::new("dddd/dddd/dddd").unwrap();
    let change = FileChange::Change {
        content: ContentId::from_hash(Hash::from_bytes([0xff; 32])),
        size: u64::MAX,
        kind: FileKind::Regular,
        copy_from: None,
    };
    assert_eq!(entry_size::<FileChangeMap>(&path, &change), 64);
    let pointer = crate::changeset::FileChangePointer {
        first: path,
        node: crate::id::FileChangeListId::from_hash(Hash::from_bytes([0xff; 32])),
        count: u64::MAX,
        entries_size: u64::MAX,
    };
    assert_eq!(pointer.size(), 68);
    assert!(pointer.size() <= FILE_CHANGES.largest_item);
    // Several levels with a few hundred entries.
    let entries: Vec<(Name, Entry)> = (0..300)
        .map(|i| {
            let name = Name::new(format!("e{i:03}")).unwrap();
            let entry = Entry::File {
                content: ContentId::of(&[1]),
                size: 1,
                kind: FileKind::Regular,
            };
            (name, entry)
        })
        .collect();
    let built = TreeMap::build(&entries);
    let depth = hashes::<TreeMap>(&built).unwrap().len();
    assert!(depth >= 3, "{depth} levels");
}

#[test]
fn a_hash_equal_to_its_threshold_fails_the_hash_test() {
    // The test is strict: a hash below the threshold passes it, one equal to it does not. No
    // key is known whose hash is its threshold with the real constants, so the unit here is
    // made for one: the first key whose hash its estimated size divides.
    let estimate = |key: &[u8]| (key.len() + ENTRY_ESTIMATE) as u64;
    let key = (0u32..10_000)
        .map(|i| format!("k{i}").into_bytes())
        .find(|key| boundary_hash(0, key).is_multiple_of(estimate(key)))
        .unwrap();
    let unit = boundary_hash(0, &key) / estimate(&key);
    let push = |unit| {
        let params = Params { unit, ..TREE };
        Cutter::with_params(params, 0).push(&key, TREE.minimum)
    };
    // The hash is the threshold: no cut. With one unit more, it is below: a cut.
    assert_eq!(push(unit), Ok(false));
    assert_eq!(push(unit + 1), Ok(true));
}

#[test]
fn the_check_of_the_constants_refuses_each_promise_broken() {
    let tree = Params::of(MapKind::Tree);
    let longest = MapKind::Tree.max_key_len();
    // The constants of both kinds keep every promise.
    assert!(tree.is_sound(longest));
    assert!(Params::of(MapKind::FileChanges).is_sound(MapKind::FileChanges.max_key_len()));
    // Each promise at its edge, kept.
    let edges = [
        // A flat map of the limit.
        Params {
            flat: LIMIT,
            ..tree
        },
        // Two of the largest items, and one more, fill the limit.
        Params {
            largest_item: LIMIT / 3,
            ..tree
        },
        // The minimum is where a cut is forced.
        Params {
            minimum: LIMIT - tree.largest_item,
            ..tree
        },
        Params { minimum: 1, ..tree },
    ];
    for params in edges {
        assert!(params.is_sound(longest), "{params:?}");
    }
    assert!(tree.is_sound(MAX_NAME_LEN));
    // Each promise broken alone.
    let broken = [
        Params {
            flat: LIMIT + 1,
            ..tree
        },
        Params {
            largest_item: LIMIT / 3 + 1,
            ..tree
        },
        Params {
            minimum: LIMIT - tree.largest_item + 1,
            ..tree
        },
        Params { minimum: 0, ..tree },
    ];
    for params in broken {
        assert!(!params.is_sound(longest), "{params:?}");
    }
    // A key whose threshold does not fit in a `u64`, and a name longer than a key.
    assert!(!tree.is_sound(longest + 1));
    assert!(!tree.is_sound(MAX_NAME_LEN - 1));
}

// Updates of stored trees, against a fresh build of the new entries.

/// A store that is always ready, and keeps the hashes it was asked for.
struct Counting<'a> {
    store: &'a Store,
    asked: Vec<Hash>,
}

impl Fetch for Counting<'_> {
    type Error = Infallible;

    fn fetch(
        &mut self,
        hash: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Infallible>> + Send {
        self.asked.push(hash);
        future::ready(Ok(self.store.get(&hash).cloned()))
    }
}

/// The entries with the edits applied, as a fresh build takes them.
fn edited(entries: &[(Name, Entry)], edits: &[(Name, Option<Entry>)]) -> Vec<(Name, Entry)> {
    let mut map: BTreeMap<Name, Entry> = entries.iter().cloned().collect();
    for (name, entry) in edits {
        match entry {
            Some(entry) => map.insert(name.clone(), *entry),
            None => map.remove(name),
        };
    }
    map.into_iter().collect()
}

/// For each node of a stored tree but its root: its range of keys, from its first key (none
/// for the first node of its level) to the first key of the next node of its level (none for
/// the last).
fn ranges(root: Hash, store: &Store) -> BTreeMap<Hash, (Option<Name>, Option<Name>)> {
    ranges_with(TREE, root, store)
}

/// [`ranges`], with the constants `params`.
fn ranges_with(
    params: Params,
    root: Hash,
    store: &Store,
) -> BTreeMap<Hash, (Option<Name>, Option<Name>)> {
    let mut ranges = BTreeMap::new();
    let mut level: Vec<TreePointerOf> =
        match TreeMap::decode_root(&store[&root], params).unwrap().node {
            Node::Entries(_) => return ranges,
            Node::Pointers(_, pointers) => pointers,
        };
    while !level.is_empty() {
        let mut below = Vec::new();
        for (i, pointer) in level.iter().enumerate() {
            let lower = (i > 0).then(|| pointer.first.clone());
            let upper = level.get(i + 1).map(|next| next.first.clone());
            ranges.insert(pointer.shard.hash(), (lower, upper));
            if let Node::Pointers(_, pointers) =
                TreeMap::decode_shard(&store[&pointer.shard.hash()], params)
                    .unwrap()
                    .node
            {
                below.extend(pointers);
            }
        }
        level = below;
    }
    ranges
}

type TreePointerOf = tree::TreePointer;

/// Updates the tree `root` of `store`, whose entries are `entries`, with `edits`, and checks
/// the law. Returns the store with what reached the sink, and the new root and entries.
fn check_update(
    root: Hash,
    store: &Store,
    entries: &[(Name, Entry)],
    edits: &[(Name, Option<Entry>)],
) -> (Store, Hash, Vec<(Name, Entry)>) {
    check_update_with(TREE, root, store, entries, edits)
}

/// Builds a tree with the builder and the constants `params`.
fn build_tree(params: Params, entries: &[(Name, Entry)]) -> Built {
    let mut objects = Vec::new();
    let mut builder = TreeBuilder::with_params(params, |object| objects.push(object));
    for (name, entry) in entries {
        builder.push(name.clone(), *entry).unwrap();
    }
    let root = builder.finish().unwrap();
    Built {
        root: Some(root.hash()),
        objects,
    }
}

/// [`check_update`], with the constants `params`.
fn check_update_with(
    params: Params,
    root: Hash,
    store: &Store,
    entries: &[(Name, Entry)],
    edits: &[(Name, Option<Entry>)],
) -> (Store, Hash, Vec<(Name, Entry)>) {
    let new = edited(entries, edits);
    let fresh = build_tree(params, &new);
    let fresh_root = fresh.root.unwrap();
    let fresh_store = store_of(&fresh.objects);

    let mut fetch = Counting {
        store,
        asked: Vec::new(),
    };
    let mut sink = Vec::new();
    let id = now(tree::update_with(
        params,
        TreeId::from_hash(root),
        edits.to_vec(),
        &mut fetch,
        |object| sink.push(object),
    ))
    .unwrap();

    // The id of a fresh build.
    assert_eq!(id.hash(), fresh_root, "another id than a fresh build's");
    // Only objects of the fresh build reach the sink, each once, none of the old layout, the
    // root last. (The store may hold objects of earlier layouts: an update can't know.)
    let ranges = ranges_with(params, root, store);
    let old_layout: BTreeSet<Hash> = ranges.keys().copied().chain([root]).collect();
    for object in &sink {
        assert_eq!(
            fresh_store.get(&object.hash),
            Some(&object.bytes),
            "an object not in the new layout"
        );
        assert!(
            !old_layout.contains(&object.hash),
            "an old object given again"
        );
    }
    assert_eq!(store_of(&sink).len(), sink.len(), "an object given twice");
    if !old_layout.contains(&fresh_root) {
        assert_eq!(sink.last().map(|object| object.hash), Some(fresh_root));
    }
    // The old objects and the new ones hold the whole new layout.
    let mut all = store.clone();
    all.extend(store_of(&sink));
    for hash in fresh_store.keys() {
        assert!(
            all.contains_key(hash),
            "an object of the new layout is nowhere"
        );
    }
    assert!(tree::check_layout_with(params, TreeId::from_hash(fresh_root), reader(&all)).is_ok());
    // No object is read twice. With no edit, only the root is read. A node of the old layout
    // kept whole in the new one is read only if an edit falls in its range, unless the new
    // tree is flat: then the update may read it all.
    let asked: BTreeSet<Hash> = fetch.asked.iter().copied().collect();
    let flat = is_flat::<TreeMap>(params, &new);
    if !flat {
        assert_eq!(asked.len(), fetch.asked.len(), "an object read twice");
    }
    if edits.is_empty() {
        assert_eq!(fetch.asked, [root]);
    }
    if !flat {
        for (hash, (lower, upper)) in ranges {
            if asked.contains(&hash) && fresh_store.contains_key(&hash) {
                let edited = edits.iter().any(|(name, _)| {
                    lower.as_ref().is_none_or(|lower| name >= lower)
                        && upper.as_ref().is_none_or(|upper| name < upper)
                });
                assert!(
                    edited,
                    "a node kept whole and read, though no edit falls in it"
                );
            }
        }
    }
    (all, fresh_root, new)
}

/// What an edit of an old entry does.
#[derive(Clone, Debug)]
enum Op {
    Remove,
    /// Another entry of the same size.
    SameSize,
    /// This entry, of any size.
    Put(Entry),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        2 => Just(Op::Remove),
        1 => Just(Op::SameSize),
        2 => tree_entry().prop_map(Op::Put),
    ]
}

/// Edits to make of a tree, chosen before its entries are known.
#[derive(Clone, Debug)]
struct Batch {
    /// Old entries at spread positions.
    spread: Vec<(prop::sample::Index, Op)>,
    /// Old entries side by side: from a position, a number of them, each with its edit.
    cluster: Option<(prop::sample::Index, Vec<Op>)>,
    /// One edit of every old entry.
    every: Option<Op>,
    /// New names, or old ones, with any entry.
    puts: BTreeMap<Name, Entry>,
    /// Names right after an old name, before the next: the end of a node's range.
    after: Vec<(prop::sample::Index, Entry)>,
}

fn batch() -> impl Strategy<Value = Batch> {
    let name = "[a-z]{1,8}".prop_map(|s| Name::new(s).unwrap());
    (
        prop::collection::vec((any::<prop::sample::Index>(), op()), 0..8),
        prop::option::weighted(
            0.5,
            (
                any::<prop::sample::Index>(),
                prop::collection::vec(op(), 1..60),
            ),
        ),
        prop::option::weighted(0.05, op()),
        btree_map(name, tree_entry(), 0..8),
        prop::collection::vec((any::<prop::sample::Index>(), tree_entry()), 0..4),
    )
        .prop_map(|(spread, cluster, every, puts, after)| Batch {
            spread,
            cluster,
            every,
            puts,
            after,
        })
}

impl Batch {
    /// The edits this batch makes of `entries`, sorted.
    fn edits(&self, entries: &[(Name, Entry)]) -> Vec<(Name, Option<Entry>)> {
        let mut edits: BTreeMap<Name, Option<Entry>> = self
            .puts
            .iter()
            .map(|(name, entry)| (name.clone(), Some(*entry)))
            .collect();
        if entries.is_empty() {
            return edits.into_iter().collect();
        }
        for (at, entry) in &self.after {
            let (name, _) = &entries[at.index(entries.len())];
            let after = Name::new(format!("{name}0")).unwrap();
            edits.insert(after, Some(*entry));
        }
        let mut apply = |i: usize, op: &Op| {
            let (name, entry) = &entries[i];
            let edit = match op {
                Op::Remove => None,
                Op::SameSize => Some(TreeMap::same_size_edit(entry)),
                Op::Put(entry) => Some(*entry),
            };
            edits.insert(name.clone(), edit);
        };
        for (at, op) in &self.spread {
            apply(at.index(entries.len()), op);
        }
        if let Some((at, ops)) = &self.cluster {
            let start = at.index(entries.len());
            for (i, op) in (start..entries.len()).zip(ops) {
                apply(i, op);
            }
        }
        if let Some(op) = &self.every {
            for i in 0..entries.len() {
                apply(i, op);
            }
        }
        edits.into_iter().collect()
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn an_update_gives_the_layout_of_a_fresh_build(
        entries in tree_entries(400),
        batch in batch(),
    ) {
        let built = TreeMap::build(&entries);
        let store = store_of(&built.objects);
        let edits = batch.edits(&entries);
        check_update(built.root.unwrap(), &store, &entries, &edits);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn twenty_updates_in_a_row_each_give_a_fresh_build(
        entries in tree_entries(400),
        batches in prop::collection::vec(batch(), 20),
    ) {
        let built = TreeMap::build(&entries);
        let (mut store, mut root, mut entries) =
            (store_of(&built.objects), built.root.unwrap(), entries);
        for batch in &batches {
            let edits = batch.edits(&entries);
            (store, root, entries) = check_update(root, &store, &entries, &edits);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    /// Every entry outside the range of one node of pointers removed, for each: the node is
    /// kept whole, alone on its level, and the root is that node, or the first one below it
    /// with more than one pointer. (A node of entries left alone is a flat map.) Then the
    /// same with the first entry after the node kept too: a node closed, kept with nothing
    /// before it, has more than one node on every level below it, though the entry after it
    /// makes one node alone on each.
    #[test]
    fn a_node_left_alone_gives_a_fresh_build(entries in tree_entries(400)) {
        let built = TreeMap::build(&entries);
        let root = built.root.unwrap();
        let store = store_of(&built.objects);
        for (hash, (lower, upper)) in ranges(root, &store) {
            if let Node::Entries(_) = TreeMap::decode_shard(&store[&hash], TREE).unwrap().node {
                continue;
            }
            let outside = |name: &Name| {
                lower.as_ref().is_some_and(|lower| name < lower)
                    || upper.as_ref().is_some_and(|upper| name >= upper)
            };
            let alone: Vec<_> = entries
                .iter()
                .filter(|(name, _)| outside(name))
                .map(|(name, _)| (name.clone(), None))
                .collect();
            check_update(root, &store, &entries, &alone);
            let with_next: Vec<_> = alone
                .iter()
                .filter(|(name, _)| Some(name) != upper.as_ref())
                .cloned()
                .collect();
            if with_next.len() < alone.len() {
                check_update(root, &store, &entries, &with_next);
            }
        }
    }
}

/// An update that leaves one node of entries past the flat limit gives a flat tree, also when
/// it offered a node above level 0 whole and had to go down into it: the level of that node
/// holds nothing after it, and the node of entries is alone, as in a fresh build.
#[test]
fn an_update_to_one_node_past_the_flat_limit_is_flat_after_a_node_refused_above_level_0() {
    let entry = Entry::File {
        content: ContentId::of(&[1]),
        size: 1,
        kind: FileKind::Regular,
    };
    let entries: Vec<(Name, Entry)> = (0..41)
        .map(|i| (Name::new(format!("e{i:03}")).unwrap(), entry))
        .collect();
    let built = TreeMap::build(&entries);
    let (root, store) = (built.root.unwrap(), store_of(&built.objects));
    // Three levels. The last node of level 1 holds one pointer, to the last node of level 0,
    // which holds the last three entries.
    let levels = levels::<TreeMap>(root, &store);
    assert_eq!(levels.len(), 3);
    assert_eq!(levels[1].last().unwrap().items.len(), 1);
    assert_eq!(levels[2].last().unwrap().items.len(), 3);

    // Every entry removed but the last four. No edit falls in the last node of level 1, which
    // the update offers whole, after the entry before it: the builder holds that entry, open,
    // and refuses the node. The four entries make one node.
    let edits: Vec<(Name, Option<Entry>)> = entries[..37]
        .iter()
        .map(|(name, _)| (name.clone(), None))
        .collect();
    let (store, root, new) = check_update(root, &store, &entries, &edits);
    let size: usize = new
        .iter()
        .map(|(name, entry)| entry_size::<TreeMap>(name, entry))
        .sum();
    assert!(size > TREE.flat, "{size} bytes of entries");
    assert!(is_flat::<TreeMap>(TREE, &new));
    let decoded = TreeMap::decode_root(&store[&root], TREE).unwrap();
    assert_eq!(decoded.node.level(), 0);
}

// Comparisons of stored directories, against a comparison of their lists of entries.

/// What comparing two lists of entries gives: one item per name whose entry differs.
fn compare_lists(before: &[(Name, Entry)], after: &[(Name, Entry)]) -> Vec<(Name, Change<Entry>)> {
    let before: BTreeMap<&Name, &Entry> =
        before.iter().map(|(name, entry)| (name, entry)).collect();
    let after: BTreeMap<&Name, &Entry> = after.iter().map(|(name, entry)| (name, entry)).collect();
    let names: BTreeSet<&Name> = before.keys().chain(after.keys()).copied().collect();
    names
        .into_iter()
        .filter_map(|name| {
            let change = match (before.get(name), after.get(name)) {
                (Some(&&a), Some(&&b)) if a == b => return None,
                (Some(&&a), Some(&&b)) => Change::Changed {
                    before: a,
                    after: b,
                },
                (Some(&&a), None) => Change::Removed(a),
                (None, Some(&&b)) => Change::Added(b),
                (None, None) => return None,
            };
            Some((name.clone(), change))
        })
        .collect()
}

/// The nodes of a stored tree, its root included.
fn nodes(root: Hash, store: &Store) -> BTreeSet<Hash> {
    ranges(root, store).into_keys().chain([root]).collect()
}

/// Compares the trees `before` and `after` of `store` with the small constants, and returns
/// the items and the hashes read, in order.
fn run_diff(
    before: Option<Hash>,
    after: Option<Hash>,
    store: &Store,
) -> (Vec<(Name, Change<Entry>)>, Vec<Hash>) {
    let mut fetch = Counting {
        store,
        asked: Vec::new(),
    };
    let _watch = Watch::new();
    let mut diff = tree::diff_with(
        TREE,
        before.map(TreeId::from_hash),
        after.map(TreeId::from_hash),
        &mut fetch,
    );
    let mut items = Vec::new();
    while let Some(item) = now(diff.next()) {
        items.push(item.unwrap());
    }
    (items, fetch.asked)
}

/// A directory as the tests of comparisons see it: its root, if stored, and its entries.
type Side<'a> = (Option<Hash>, &'a [(Name, Entry)]);

/// Checks the laws of a comparison of two stored directories, both ways: the items are what
/// comparing the two lists gives, and the objects read are exactly the nodes of each layout
/// that the other does not hold, each once.
fn check_diff((root_a, a): Side<'_>, (root_b, b): Side<'_>, store: &Store) {
    let layout = |root: Option<Hash>| match root {
        Some(root) => nodes(root, store),
        None => BTreeSet::new(),
    };
    let (nodes_a, nodes_b) = (layout(root_a), layout(root_b));
    for ((before, nodes_before, entries_before), (after, nodes_after, entries_after)) in [
        ((root_a, &nodes_a, a), (root_b, &nodes_b, b)),
        ((root_b, &nodes_b, b), (root_a, &nodes_a, a)),
    ] {
        let (items, read) = run_diff(before, after, store);
        assert_eq!(items, compare_lists(entries_before, entries_after));
        let distinct: BTreeSet<Hash> = read.iter().copied().collect();
        assert_eq!(distinct.len(), read.len(), "an object read twice");
        let expected: BTreeSet<Hash> = if before == after {
            BTreeSet::new()
        } else {
            nodes_before
                .symmetric_difference(nodes_after)
                .copied()
                .collect()
        };
        assert_eq!(
            distinct, expected,
            "not exactly the nodes one layout holds and the other does not"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn a_diff_of_two_versions_of_a_directory_is_the_diff_of_their_lists(
        entries in tree_entries(400),
        batch in batch(),
    ) {
        let edits = batch.edits(&entries);
        let new = edited(&entries, &edits);
        let (old, built) = (TreeMap::build(&entries), TreeMap::build(&new));
        let mut store = store_of(&old.objects);
        store.extend(store_of(&built.objects));
        check_diff((old.root, &entries), (built.root, &new), &store);
        // Against nothing, either way.
        check_diff((None, &[]), (built.root, &new), &store);
    }

    #[test]
    fn a_diff_of_two_unrelated_directories_is_the_diff_of_their_lists(
        a in tree_entries(400),
        b in tree_entries(400),
    ) {
        let (built_a, built_b) = (TreeMap::build(&a), TreeMap::build(&b));
        let mut store = store_of(&built_a.objects);
        store.extend(store_of(&built_b.objects));
        check_diff((built_a.root, &a), (built_b.root, &b), &store);
    }
}

#[test]
fn an_update_refuses_an_entry_the_rule_does_not_bound_before_reading() {
    // With the real constants, no name gives an entry past the bound.
    let built = TreeMap::build(&[]);
    let store = store_of(&built.objects);
    let long = Name::new("x".repeat(200)).unwrap();
    let entry = Entry::File {
        content: ContentId::of(&[1]),
        size: 1,
        kind: FileKind::Regular,
    };
    let size = entry_size::<TreeMap>(&long, &entry);
    assert!(size > TREE.largest_item);
    let mut fetch = Counting {
        store: &store,
        asked: Vec::new(),
    };
    let result = now(tree::update_with(
        TREE,
        TreeId::from_hash(built.root.unwrap()),
        vec![(long.clone(), Some(entry))],
        &mut fetch,
        |_| panic!("nothing reaches the sink"),
    ));
    assert_eq!(
        result,
        Err(super::UpdateError::Item {
            key: long.to_string(),
            error: super::ShardError::ItemTooLarge { size },
        })
    );
    assert_eq!(fetch.asked, Vec::<Hash>::new());
}
// Comparisons of stored trees to any depth, against a comparison of their sets of files.

/// A tree as its set of files.
type Files = BTreeMap<RepoPath, tree::File>;

/// What comparing two maps gives: one item per key whose value differs or is on one side
/// only.
fn compare_maps<K: Ord + Clone, V: Copy + Eq>(
    before: &BTreeMap<K, V>,
    after: &BTreeMap<K, V>,
) -> Vec<(K, Change<V>)> {
    let keys: BTreeSet<&K> = before.keys().chain(after.keys()).collect();
    keys.into_iter()
        .filter_map(|key| {
            let change = match (before.get(key), after.get(key)) {
                (Some(a), Some(b)) if a == b => return None,
                (Some(&a), Some(&b)) => Change::Changed {
                    before: a,
                    after: b,
                },
                (Some(&a), None) => Change::Removed(a),
                (None, Some(&b)) => Change::Added(b),
                (None, None) => return None,
            };
            Some((key.clone(), change))
        })
        .collect()
}

/// Puts `file` at `path`, as a tree holds it: a file at a directory above `path` goes, and
/// so does a directory at `path`.
fn put_file(files: &mut Files, path: RepoPath, file: tree::File) {
    let mut above = path.parent();
    while let Some(directory) = above {
        files.remove(&directory);
        above = directory.parent();
    }
    let below: Vec<RepoPath> = files
        .range((Excluded(&path), Unbounded))
        .map(|(below, _)| below)
        .take_while(|below| path.is_ancestor_of(below))
        .cloned()
        .collect();
    for below in below {
        files.remove(&below);
    }
    files.insert(path, file);
}

/// A directory of a stored tree: its id, its totals, and its entries.
struct StoredDir {
    id: TreeId,
    rollup: Rollup,
    entries: BTreeMap<Name, StoredEntry>,
}

enum StoredEntry {
    File(tree::File),
    Dir(StoredDir),
}

impl StoredEntry {
    fn entry(&self) -> Entry {
        match self {
            Self::File(file) => Entry::File {
                content: file.content,
                size: file.size,
                kind: file.kind,
            },
            Self::Dir(dir) => Entry::Dir {
                tree: dir.id,
                rollup: dir.rollup,
            },
        }
    }
}

/// Builds the tree of `files` with the small constants, into `store`.
fn store_files(files: &Files, store: &mut Store) -> StoredDir {
    let mut below: BTreeMap<Name, Files> = BTreeMap::new();
    let mut entries = BTreeMap::new();
    for (path, file) in files {
        match path.as_str().split_once('/') {
            None => {
                let name = Name::new(path.as_str()).unwrap();
                entries.insert(name, StoredEntry::File(*file));
            }
            Some((first, rest)) => {
                let files = below.entry(Name::new(first).unwrap()).or_default();
                files.insert(RepoPath::new(rest).unwrap(), *file);
            }
        }
    }
    for (name, files) in below {
        entries.insert(name, StoredEntry::Dir(store_files(&files, store)));
    }
    let tree = Tree {
        entries: entries
            .iter()
            .map(|(name, entry)| (name.clone(), entry.entry()))
            .collect(),
    };
    let mut builder = TreeBuilder::with_params(TREE, |object: NewObject| {
        store.insert(object.hash, object.bytes);
    });
    for (name, entry) in &tree.entries {
        builder.push(name.clone(), *entry).unwrap();
    }
    StoredDir {
        id: builder.finish().unwrap(),
        rollup: tree.rollup(),
        entries,
    }
}

/// What comparing the trees `before` and `after` reads, as a multiset: for each directory
/// whose two trees differ, or that one side alone has, the nodes of each layout that the
/// other does not hold.
fn expected_reads(
    before: Option<&StoredDir>,
    after: Option<&StoredDir>,
    store: &Store,
    reads: &mut Vec<Hash>,
) {
    if before.map(|dir| dir.id) == after.map(|dir| dir.id) {
        return;
    }
    let layout = |dir: Option<&StoredDir>| match dir {
        Some(dir) => nodes(dir.id.hash(), store),
        None => BTreeSet::new(),
    };
    reads.extend(layout(before).symmetric_difference(&layout(after)));
    let names: BTreeSet<&Name> = before
        .iter()
        .chain(after.iter())
        .flat_map(|dir| dir.entries.keys())
        .collect();
    for name in names {
        expected_reads(
            StoredDir::below(before, name),
            StoredDir::below(after, name),
            store,
            reads,
        );
    }
}

impl StoredDir {
    /// The directory at `name` in `dir`, if there is one.
    fn below<'a>(dir: Option<&'a Self>, name: &Name) -> Option<&'a Self> {
        match dir?.entries.get(name)? {
            StoredEntry::Dir(below) => Some(below),
            StoredEntry::File(_) => None,
        }
    }
}

/// Compares the trees `before` and `after` of `store` file by file with the small constants,
/// skipping the directory of the item at `skip`, and returns the items and the hashes read.
fn run_diff_files(
    before: Option<TreeId>,
    after: Option<TreeId>,
    store: &Store,
    skip: Option<usize>,
) -> (Vec<(RepoPath, Change<tree::File>)>, Vec<Hash>) {
    let mut fetch = Counting {
        store,
        asked: Vec::new(),
    };
    let _watch = Watch::new();
    let mut diff = tree::diff_files_with(TREE, before, after, &mut fetch);
    let mut items = Vec::new();
    while let Some(item) = now(diff.next()) {
        items.push(item.unwrap());
        if skip == Some(items.len() - 1) {
            diff.skip_directory();
        }
    }
    (items, fetch.asked)
}

/// Checks the laws of comparisons of the trees of `a` and `b`, both ways and each against
/// nothing: the items are what comparing the two sets of files gives, the comparison reads
/// what comparing each directory whose trees differ reads, and skipping the directory of the
/// item at `skip` gives the items after that directory.
fn check_diff_files(a: &Files, b: &Files, skip: prop::sample::Index) {
    let mut store = Store::new();
    let (tree_a, tree_b) = (store_files(a, &mut store), store_files(b, &mut store));
    let none = Files::new();
    for ((before, files_before), (after, files_after)) in [
        ((Some(&tree_a), a), (Some(&tree_b), b)),
        ((Some(&tree_b), b), (Some(&tree_a), a)),
        ((None, &none), (Some(&tree_b), b)),
        ((Some(&tree_a), a), (None, &none)),
    ] {
        let (ids_before, ids_after) = (before.map(|dir| dir.id), after.map(|dir| dir.id));
        let expected = compare_maps(files_before, files_after);
        let (items, mut read) = run_diff_files(ids_before, ids_after, &store, None);
        assert_eq!(items, expected);
        let mut reads = Vec::new();
        expected_reads(before, after, &store, &mut reads);
        read.sort();
        reads.sort();
        assert_eq!(read, reads, "not what comparing each directory reads");

        if expected.is_empty() {
            continue;
        }
        let i = skip.index(expected.len());
        let (path, _) = &expected[i];
        let rest = expected[i + 1..]
            .iter()
            .filter(|(below, _)| {
                path.parent()
                    .is_some_and(|directory| !directory.is_ancestor_of(below))
            })
            .cloned();
        let skipped: Vec<_> = expected[..=i].iter().cloned().chain(rest).collect();
        let (items, _) = run_diff_files(ids_before, ids_after, &store, Some(i));
        assert_eq!(items, skipped, "skipping the directory of {path}");
    }
}

fn file() -> impl Strategy<Value = tree::File> {
    (0..4u8, 0..3u64, 0..3u64).prop_map(|(content, size, kind)| tree::File {
        content: ContentId::of(&[content]),
        size,
        kind: FileKind::from_code(kind).unwrap(),
    })
}

/// Paths of up to four components, from 21 names: `a`, `ab`, `a.b`, and so on, so that a path
/// below `a` sorts before `a.b`, though `/` comes after `.`.
fn repo_path() -> impl Strategy<Value = RepoPath> {
    "[a-c](\\.?[a-c])?(/[a-c](\\.?[a-c])?){0,3}".prop_map(|path| RepoPath::new(path).unwrap())
}

fn files(max: usize) -> impl Strategy<Value = Files> {
    prop::collection::vec((repo_path(), file()), 0..max).prop_map(|puts| {
        let mut files = Files::new();
        for (path, file) in puts {
            put_file(&mut files, path, file);
        }
        files
    })
}

/// An edit of a set of files, chosen before the files are known.
#[derive(Clone, Debug)]
enum FileOp {
    Remove(prop::sample::Index),
    Change(prop::sample::Index, tree::File),
    /// A file becomes a directory, with a file in it.
    Below(prop::sample::Index, tree::File),
    /// A directory becomes a file.
    Over(prop::sample::Index, tree::File),
    Put(RepoPath, tree::File),
    /// Every file changes.
    Every,
}

fn file_op() -> impl Strategy<Value = FileOp> {
    let index = any::<prop::sample::Index>;
    prop_oneof![
        3 => index().prop_map(FileOp::Remove),
        3 => (index(), file()).prop_map(|(i, file)| FileOp::Change(i, file)),
        2 => (index(), file()).prop_map(|(i, file)| FileOp::Below(i, file)),
        2 => (index(), file()).prop_map(|(i, file)| FileOp::Over(i, file)),
        3 => (repo_path(), file()).prop_map(|(path, file)| FileOp::Put(path, file)),
        1 => Just(FileOp::Every),
    ]
}

fn apply(files: &Files, ops: &[FileOp]) -> Files {
    let mut files = files.clone();
    for op in ops {
        let paths: Vec<RepoPath> = files.keys().cloned().collect();
        let pick = |at: &prop::sample::Index| {
            (!paths.is_empty()).then(|| paths[at.index(paths.len())].clone())
        };
        match op {
            FileOp::Remove(at) => {
                if let Some(path) = pick(at) {
                    files.remove(&path);
                }
            }
            FileOp::Change(at, file) => {
                if let Some(path) = pick(at) {
                    files.insert(path, *file);
                }
            }
            FileOp::Below(at, file) => {
                if let Some(path) = pick(at) {
                    let below = path.join(&Name::new("a").unwrap()).unwrap();
                    put_file(&mut files, below, *file);
                }
            }
            FileOp::Over(at, file) => {
                if let Some(directory) = pick(at).and_then(|path| path.parent()) {
                    put_file(&mut files, directory, *file);
                }
            }
            FileOp::Put(path, file) => put_file(&mut files, path.clone(), *file),
            FileOp::Every => {
                for file in files.values_mut() {
                    file.content = ContentId::of(file.content.hash().as_bytes());
                }
            }
        }
    }
    files
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn a_diff_of_two_versions_of_a_tree_is_the_diff_of_their_files(
        base in files(200),
        ops in prop::collection::vec(file_op(), 0..20),
        skip in any::<prop::sample::Index>(),
    ) {
        check_diff_files(&base, &apply(&base, &ops), skip);
    }

    #[test]
    fn a_diff_of_two_unrelated_trees_is_the_diff_of_their_files(
        a in files(200),
        b in files(200),
        skip in any::<prop::sample::Index>(),
    ) {
        check_diff_files(&a, &b, skip);
    }
}

// Readers that start after a key, against the plain readers, their items filtered.

/// The range of keys of a node: from its first key (none for the first node of its level) to
/// the first key of the next node of its level (none for the last).
type KeyRange<M> = (Option<<M as Map>::Key>, Option<<M as Map>::Key>);

/// The range of each node of a stored map, its root included.
fn node_ranges<M: Subject>(root: Hash, store: &Store) -> BTreeMap<Hash, KeyRange<M>> {
    let mut ranges = BTreeMap::from([(root, (None, None))]);
    let mut level: Vec<M::Pointer> = match M::decode_root(&store[&root], M::PARAMS).unwrap().node {
        Node::Entries(_) => return ranges,
        Node::Pointers(_, pointers) => pointers,
    };
    while !level.is_empty() {
        let mut below = Vec::new();
        for (i, pointer) in level.iter().enumerate() {
            let lower = (i > 0).then(|| M::first(pointer).clone());
            let upper = level.get(i + 1).map(|next| M::first(next).clone());
            ranges.insert(M::id(pointer), (lower, upper));
            if let Node::Pointers(_, pointers) = M::decode_shard(&store[&M::id(pointer)], M::PARAMS)
                .unwrap()
                .node
            {
                below.extend(pointers);
            }
        }
        level = below;
    }
    ranges
}

/// The nodes of a stored map around a key: all of them; the path to the place of the key,
/// the nodes whose range holds it, one per level; and the nodes after the place, whose keys
/// all come after it. The others hold only keys before it.
#[derive(Default)]
struct Around {
    all: BTreeSet<Hash>,
    path: BTreeSet<Hash>,
    after: BTreeSet<Hash>,
}

fn around<M: Subject>(root: Option<Hash>, store: &Store, key: &M::Key) -> Around {
    let mut around = Around::default();
    let Some(root) = root else {
        return around;
    };
    for (hash, (lower, upper)) in node_ranges::<M>(root, store) {
        around.all.insert(hash);
        if lower.as_ref().is_some_and(|lower| lower > key) {
            around.after.insert(hash);
        } else if upper.as_ref().is_none_or(|upper| key < upper) {
            around.path.insert(hash);
        }
    }
    around
}

/// The number of levels of a stored map.
fn depth_of<M: Subject>(root: Hash, store: &Store) -> usize {
    match M::decode_root(&store[&root], M::PARAMS).unwrap().node {
        Node::Entries(_) => 1,
        Node::Pointers(level, _) => usize::from(level.get()) + 1,
    }
}

/// Walks the map `root` of `store` from `start` on, taking at most `take` entries, and returns
/// them with the hashes read, in order.
fn run_walk<M: Subject>(
    root: Hash,
    store: &Store,
    start: Option<Start<M::Key>>,
    take: usize,
) -> (Vec<EntryOf<M>>, Vec<Hash>) {
    let mut fetch = Counting {
        store,
        asked: Vec::new(),
    };
    let mut walk = AsyncWalk::<M, _>::starting(M::PARAMS, root, start, &mut fetch);
    let mut entries = Vec::new();
    while entries.len() < take
        && let Some(entry) = now(walk.next())
    {
        entries.push(entry.unwrap());
    }
    drop(walk);
    (entries, fetch.asked)
}

/// The encodings of entries, to compare them whatever their type.
fn encodings<M: Map>(entries: &[EntryOf<M>]) -> Vec<Value> {
    entries
        .iter()
        .map(|(key, value)| M::entry_value(key, value))
        .collect()
}

/// Checks the law of a walk that starts after `key`: it gives the entries after `key`, as the
/// plain walk filtered does, and reads exactly the path to the place of `key`, first, and the
/// nodes after it, each once.
fn check_walk_after<M: Subject>(entries: &[EntryOf<M>], key: &M::Key) {
    let built = M::build(entries);
    // Changes few enough to be inline have no list to read.
    let Some(root) = built.root else {
        return;
    };
    let store = store_of(&built.objects);
    let expected: Vec<EntryOf<M>> = entries.iter().filter(|(k, _)| k > key).cloned().collect();
    let (read, asked) = run_walk::<M>(root, &store, Some(Start::After(key.clone())), usize::MAX);
    assert_eq!(encodings::<M>(&read), encodings::<M>(&expected));
    let (all, _) = run_walk::<M>(root, &store, None, usize::MAX);
    let filtered: Vec<EntryOf<M>> = all.into_iter().filter(|(k, _)| k > key).collect();
    assert_eq!(encodings::<M>(&filtered), encodings::<M>(&read));

    let distinct: BTreeSet<Hash> = asked.iter().copied().collect();
    assert_eq!(distinct.len(), asked.len(), "a node read twice");
    let around = around::<M>(Some(root), &store, key);
    assert_eq!(around.path.len(), depth_of::<M>(root, &store));
    let expected_reads: BTreeSet<Hash> = around.path.union(&around.after).copied().collect();
    assert_eq!(
        distinct, expected_reads,
        "not the path to the place and the nodes after it"
    );
    let first: BTreeSet<Hash> = asked.iter().take(around.path.len()).copied().collect();
    assert_eq!(first, around.path, "the path is not read first");
}

/// Where to start: at a key of the map, or right after it, before the next; or any key.
#[derive(Clone, Debug)]
enum StartChoice {
    /// The key at this position, or a key right after it.
    Of(prop::sample::Index, bool),
    /// Any key, which may be before the first or after the last.
    Any(String),
}

fn name_start() -> impl Strategy<Value = StartChoice> {
    prop_oneof![
        3 => (any::<prop::sample::Index>(), any::<bool>())
            .prop_map(|(at, next)| StartChoice::Of(at, next)),
        // `0` sorts before the generated names, `{` after them.
        1 => "[0a-z{]{1,9}".prop_map(StartChoice::Any),
    ]
}

/// The name a choice makes among `names`.
fn start_name(names: &[&Name], choice: &StartChoice) -> Name {
    match choice {
        StartChoice::Of(at, next) if !names.is_empty() => {
            let name = names[at.index(names.len())];
            if *next {
                Name::new(format!("{name}0")).unwrap()
            } else {
                name.clone()
            }
        }
        StartChoice::Of(..) => Name::new("m").unwrap(),
        StartChoice::Any(any) => Name::new(any.as_str()).unwrap(),
    }
}

fn path_start() -> impl Strategy<Value = (StartChoice, u8)> {
    (
        prop_oneof![
            3 => (any::<prop::sample::Index>(), any::<bool>())
                .prop_map(|(at, next)| StartChoice::Of(at, next)),
            1 => "[0a-e]{1,4}(/[a-d]{1,4}){0,2}".prop_map(StartChoice::Any),
        ],
        any::<u8>(),
    )
}

/// The path a choice makes among `paths`: one of them, or a path right after it (its name
/// with one more byte, before its next sibling), a path below it, or the directory above it.
fn start_path(paths: &[&RepoPath], (choice, how): &(StartChoice, u8)) -> RepoPath {
    match choice {
        StartChoice::Of(at, next) if !paths.is_empty() => {
            let path = paths[at.index(paths.len())];
            if !*next {
                return path.clone();
            }
            match how % 3 {
                0 => RepoPath::new(format!("{path}0")).unwrap(),
                1 => path.join(&Name::new("a").unwrap()).unwrap(),
                _ => path.parent().unwrap_or_else(|| path.clone()),
            }
        }
        StartChoice::Of(..) => RepoPath::new("b").unwrap(),
        StartChoice::Any(any) => RepoPath::new(any.as_str()).unwrap(),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn a_walk_of_a_tree_after_a_name_is_the_walk_filtered(
        entries in tree_entries(400),
        start in name_start(),
    ) {
        let names: Vec<&Name> = entries.iter().map(|(name, _)| name).collect();
        check_walk_after::<TreeMap>(&entries, &start_name(&names, &start));
    }
}

proptest! {
    // Lists of changes are slow to generate: as many cases as the other tests of lists.
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn a_walk_of_file_changes_after_a_path_is_the_walk_filtered(
        changes in file_changes(400),
        start in path_start(),
    ) {
        let paths: Vec<&RepoPath> = changes.iter().map(|(path, _)| path).collect();
        check_walk_after::<FileChangeMap>(&changes, &start_path(&paths, &start));
    }
}

/// What a comparison of two stored maps that starts at a place reads, given the nodes of each
/// around the place: each node one layout holds alone, on the path to the place or after it;
/// and each node both hold that is on the path to the place in one and before it in the
/// other. A node both hold anywhere else is passed over when both sides come to it, or never
/// reached.
fn read_from_place(before: &Around, after: &Around) -> BTreeSet<Hash> {
    let mut read = BTreeSet::new();
    for (one, other) in [(before, after), (after, before)] {
        for &hash in one.path.iter().chain(&one.after) {
            let before_place = other.all.contains(&hash)
                && !other.path.contains(&hash)
                && !other.after.contains(&hash);
            if !other.all.contains(&hash) || (one.path.contains(&hash) && before_place) {
                read.insert(hash);
            }
        }
    }
    read
}

/// Compares the directories `before` and `after` of `store` with the small constants from
/// `start`, taking at most `take` items, and returns them with the hashes read, in order.
fn run_diff_from(
    before: Option<Hash>,
    after: Option<Hash>,
    start: Option<Start<Name>>,
    store: &Store,
    take: usize,
) -> (Vec<(Name, Change<Entry>)>, Vec<Hash>) {
    let mut fetch = Counting {
        store,
        asked: Vec::new(),
    };
    let _watch = Watch::new();
    let mut diff = tree::diff_starting(
        TREE,
        before.map(TreeId::from_hash),
        after.map(TreeId::from_hash),
        start,
        &mut fetch,
    );
    let mut items = Vec::new();
    while items.len() < take
        && let Some(item) = now(diff.next())
    {
        items.push(item.unwrap());
    }
    drop(diff);
    (items, fetch.asked)
}

/// Checks the laws of a comparison of two stored directories after `key`, both ways: the items
/// are those of the comparison of the two lists after `key`, and the objects read are each
/// read once, exactly those of [`read_from_place`]: so at most one node per level on each side
/// to find the place, none that holds only names before it, and after it what the whole
/// comparison reads there.
fn check_diff_after((root_a, a): Side<'_>, (root_b, b): Side<'_>, key: &Name, store: &Store) {
    for ((before, entries_before), (after, entries_after)) in
        [((root_a, a), (root_b, b)), ((root_b, b), (root_a, a))]
    {
        let start = Some(Start::After(key.clone()));
        let (items, read) = run_diff_from(before, after, start, store, usize::MAX);
        let expected: Vec<_> = compare_lists(entries_before, entries_after)
            .into_iter()
            .filter(|(name, _)| name > key)
            .collect();
        assert_eq!(items, expected);
        let distinct: BTreeSet<Hash> = read.iter().copied().collect();
        assert_eq!(distinct.len(), read.len(), "an object read twice");
        let expected_reads = if before == after {
            BTreeSet::new()
        } else {
            read_from_place(
                &around::<TreeMap>(before, store, key),
                &around::<TreeMap>(after, store, key),
            )
        };
        assert_eq!(
            distinct, expected_reads,
            "not the path to the place and the nodes after it that one side holds alone"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn a_diff_of_two_versions_of_a_directory_after_a_name_is_the_diff_filtered(
        entries in tree_entries(400),
        batch in batch(),
        start in name_start(),
    ) {
        let new = edited(&entries, &batch.edits(&entries));
        let (old, built) = (TreeMap::build(&entries), TreeMap::build(&new));
        let mut store = store_of(&old.objects);
        store.extend(store_of(&built.objects));
        let names: Vec<&Name> = entries.iter().chain(&new).map(|(name, _)| name).collect();
        let key = start_name(&names, &start);
        check_diff_after((old.root, &entries), (built.root, &new), &key, &store);
        check_diff_after((None, &[]), (built.root, &new), &key, &store);
        check_diff_after((old.root, &entries), (old.root, &entries), &key, &store);
    }

    #[test]
    fn a_diff_of_two_unrelated_directories_after_a_name_is_the_diff_filtered(
        a in tree_entries(400),
        b in tree_entries(400),
        start in name_start(),
    ) {
        let (built_a, built_b) = (TreeMap::build(&a), TreeMap::build(&b));
        let mut store = store_of(&built_a.objects);
        store.extend(store_of(&built_b.objects));
        let names: Vec<&Name> = a.iter().chain(&b).map(|(name, _)| name).collect();
        let key = start_name(&names, &start);
        check_diff_after((built_a.root, &a), (built_b.root, &b), &key, &store);
    }
}

/// Compares the trees `before` and `after` of `store` file by file with the small constants,
/// after `start` if any, skipping the directory of the item at `skip` and taking at most
/// `take` items, and returns them with the hashes read.
fn run_diff_files_from(
    (before, after): (Option<TreeId>, Option<TreeId>),
    start: Option<&RepoPath>,
    store: &Store,
    skip: Option<usize>,
    take: usize,
) -> (Vec<(RepoPath, Change<tree::File>)>, Vec<Hash>) {
    let mut fetch = Counting {
        store,
        asked: Vec::new(),
    };
    let _watch = Watch::new();
    let mut diff = tree::diff_files_starting(TREE, before, after, start, &mut fetch);
    let mut items = Vec::new();
    while items.len() < take
        && let Some(item) = now(diff.next())
    {
        items.push(item.unwrap());
        if skip == Some(items.len() - 1) {
            diff.skip_directory();
        }
    }
    drop(diff);
    (items, fetch.asked)
}

/// What comparing the trees `before` and `after` after the path whose names are `place`
/// reads, as a multiset: in each directory on the path, compared from the name of the path
/// there, what [`read_from_place`] says; below the last name of the path, and at every name
/// after the place in a directory on it, what comparing the directories there whole reads.
fn expected_reads_after(
    before: Option<&StoredDir>,
    after: Option<&StoredDir>,
    place: &[Name],
    store: &Store,
    reads: &mut Vec<Hash>,
) {
    let Some((name, rest)) = place.split_first() else {
        expected_reads(before, after, store, reads);
        return;
    };
    if before.map(|dir| dir.id) == after.map(|dir| dir.id) {
        return;
    }
    let around =
        |dir: Option<&StoredDir>| around::<TreeMap>(dir.map(|dir| dir.id.hash()), store, name);
    reads.extend(read_from_place(&around(before), &around(after)));
    let names: BTreeSet<&Name> = before
        .iter()
        .chain(after.iter())
        .flat_map(|dir| dir.entries.keys())
        .filter(|&at| at >= name)
        .collect();
    for at in names {
        let below = (StoredDir::below(before, at), StoredDir::below(after, at));
        if at == name {
            expected_reads_after(below.0, below.1, rest, store, reads);
        } else {
            expected_reads(below.0, below.1, store, reads);
        }
    }
}

/// The names of a path.
fn names_of(path: &RepoPath) -> Vec<Name> {
    path.components()
        .map(|name| Name::new(name).unwrap())
        .collect()
}

/// Checks the laws of comparisons of the trees of `a` and `b` after `key`, both ways and each
/// against nothing: the items are those of the comparison of the two sets of files after
/// `key`, the comparison reads what [`expected_reads_after`] says, and skipping the directory
/// of the item at `skip` gives the items after that directory.
fn check_diff_files_after(a: &Files, b: &Files, key: &RepoPath, skip: prop::sample::Index) {
    let mut store = Store::new();
    let (tree_a, tree_b) = (store_files(a, &mut store), store_files(b, &mut store));
    let none = Files::new();
    let place = names_of(key);
    for ((before, files_before), (after, files_after)) in [
        ((Some(&tree_a), a), (Some(&tree_b), b)),
        ((Some(&tree_b), b), (Some(&tree_a), a)),
        ((None, &none), (Some(&tree_b), b)),
        ((Some(&tree_a), a), (None, &none)),
    ] {
        let ids = (before.map(|dir| dir.id), after.map(|dir| dir.id));
        let expected: Vec<_> = compare_maps(files_before, files_after)
            .into_iter()
            .filter(|(path, _)| path > key)
            .collect();
        let (items, mut read) = run_diff_files_from(ids, Some(key), &store, None, usize::MAX);
        assert_eq!(items, expected);
        let mut reads = Vec::new();
        expected_reads_after(before, after, &place, &store, &mut reads);
        read.sort();
        reads.sort();
        assert_eq!(
            read, reads,
            "not what comparing each directory from its place reads"
        );

        if expected.is_empty() {
            continue;
        }
        let i = skip.index(expected.len());
        let (path, _) = &expected[i];
        let rest = expected[i + 1..]
            .iter()
            .filter(|(below, _)| {
                path.parent()
                    .is_some_and(|directory| !directory.is_ancestor_of(below))
            })
            .cloned();
        let skipped: Vec<_> = expected[..=i].iter().cloned().chain(rest).collect();
        let (items, _) = run_diff_files_from(ids, Some(key), &store, Some(i), usize::MAX);
        assert_eq!(items, skipped, "skipping the directory of {path}");
    }
}

/// Where to start a comparison of trees: at a path of either tree, or near it, or any path.
fn tree_path_start() -> impl Strategy<Value = (StartChoice, u8)> {
    (
        prop_oneof![
            3 => (any::<prop::sample::Index>(), any::<bool>())
                .prop_map(|(at, next)| StartChoice::Of(at, next)),
            // `0` sorts before the generated names, `d` after them.
            1 => "[0a-d](\\.?[a-c])?(/[a-c](\\.?[a-c])?){0,4}".prop_map(StartChoice::Any),
        ],
        any::<u8>(),
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn a_diff_of_two_versions_of_a_tree_after_a_path_is_the_diff_filtered(
        base in files(200),
        ops in prop::collection::vec(file_op(), 0..20),
        start in tree_path_start(),
        skip in any::<prop::sample::Index>(),
    ) {
        let other = apply(&base, &ops);
        let paths: Vec<&RepoPath> = base.keys().chain(other.keys()).collect();
        check_diff_files_after(&base, &other, &start_path(&paths, &start), skip);
    }

    #[test]
    fn a_diff_of_two_unrelated_trees_after_a_path_is_the_diff_filtered(
        a in files(200),
        b in files(200),
        start in tree_path_start(),
        skip in any::<prop::sample::Index>(),
    ) {
        let paths: Vec<&RepoPath> = a.keys().chain(b.keys()).collect();
        check_diff_files_after(&a, &b, &start_path(&paths, &start), skip);
    }
}

// Reading in pages: each page starts after the last item of the page before.

/// Reads a whole listing in pages whose sizes are `sizes`, taken in turn, up to a page that
/// gives fewer items than asked for, which has read to the end: `page` gives at most the
/// number of items asked for, after the key given, or from the first, and the number of
/// objects it read. Returns the items, the objects read, and the keys the pages after the
/// first started after.
fn in_pages<K: Clone + Ord, V>(
    sizes: &[usize],
    mut page: impl FnMut(Option<&K>, usize) -> (Vec<(K, V)>, usize),
) -> (Vec<(K, V)>, usize, Vec<K>) {
    let (mut items, mut reads, mut starts) = (Vec::new(), 0, Vec::new());
    let mut start: Option<K> = None;
    for &size in sizes.iter().cycle() {
        let (got, read) = page(start.as_ref(), size);
        reads += read;
        if let Some(key) = &start {
            starts.push(key.clone());
            if let Some((first, _)) = got.first() {
                assert!(first > key, "a page starts at or before its key");
            }
        }
        let full = got.len() == size;
        if let Some((last, _)) = got.last() {
            start = Some(last.clone());
        }
        items.extend(got);
        if !full {
            break;
        }
    }
    (items, reads, starts)
}

fn page_sizes() -> impl Strategy<Value = Vec<usize>> {
    prop::collection::vec(1..40usize, 1..6)
}

/// Checks a map read in pages: the entries of a whole walk, reading at most what it reads and
/// one node per level for each page after the first.
fn check_walk_pages<M: Subject>(entries: &[EntryOf<M>], sizes: &[usize]) {
    let built = M::build(entries);
    // Changes few enough to be inline have no list to read.
    let Some(root) = built.root else {
        return;
    };
    let store = store_of(&built.objects);
    let (all, whole) = run_walk::<M>(root, &store, None, usize::MAX);
    let (items, reads, starts) = in_pages(sizes, |start, size| {
        let start = start.map(|key: &M::Key| Start::After(key.clone()));
        let (page, read) = run_walk::<M>(root, &store, start, size);
        (page, read.len())
    });
    assert_eq!(encodings::<M>(&items), encodings::<M>(&all));
    let depth = depth_of::<M>(root, &store);
    assert!(
        reads <= whole.len() + starts.len() * depth,
        "{reads} objects read in {} pages, {} for the whole",
        starts.len() + 1,
        whole.len()
    );
}

/// The most that finding the place of a comparison of the trees `before` and `after` after
/// the path whose names are `place` reads: one node per level of the two directories of each
/// name of the path, where they differ.
fn place_bound(
    before: Option<&StoredDir>,
    after: Option<&StoredDir>,
    place: &[Name],
    store: &Store,
) -> usize {
    let Some((name, rest)) = place.split_first() else {
        return 0;
    };
    if before.map(|dir| dir.id) == after.map(|dir| dir.id) {
        return 0;
    }
    let depth =
        |dir: Option<&StoredDir>| dir.map_or(0, |dir| depth_of::<TreeMap>(dir.id.hash(), store));
    let below = (
        StoredDir::below(before, name),
        StoredDir::below(after, name),
    );
    depth(before) + depth(after) + place_bound(below.0, below.1, rest, store)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn a_tree_read_in_pages_is_read_whole_and_a_path_per_page(
        entries in tree_entries(400),
        sizes in page_sizes(),
    ) {
        check_walk_pages::<TreeMap>(&entries, &sizes);
    }

    #[test]
    fn a_diff_of_two_directories_in_pages_reads_it_whole_and_a_path_per_page_and_side(
        entries in tree_entries(400),
        batch in batch(),
        sizes in page_sizes(),
    ) {
        let new = edited(&entries, &batch.edits(&entries));
        let (old, built) = (TreeMap::build(&entries), TreeMap::build(&new));
        let mut store = store_of(&old.objects);
        store.extend(store_of(&built.objects));
        let (all, whole) = run_diff_from(old.root, built.root, None, &store, usize::MAX);
        let (items, reads, starts) = in_pages(&sizes, |start, size| {
            let start = start.map(|key: &Name| Start::After(key.clone()));
            let (page, read) = run_diff_from(old.root, built.root, start, &store, size);
            (page, read.len())
        });
        prop_assert_eq!(&items, &all);
        let depth = |root: Option<Hash>| root.map_or(0, |root| depth_of::<TreeMap>(root, &store));
        let depths = depth(old.root) + depth(built.root);
        prop_assert!(reads <= whole.len() + starts.len() * depths);
    }

    #[test]
    fn a_diff_of_two_trees_in_pages_reads_it_whole_and_the_paths_to_each_place(
        base in files(200),
        ops in prop::collection::vec(file_op(), 0..20),
        sizes in page_sizes(),
    ) {
        let other = apply(&base, &ops);
        let mut store = Store::new();
        let (a, b) = (store_files(&base, &mut store), store_files(&other, &mut store));
        let ids = (Some(a.id), Some(b.id));
        let (all, whole) = run_diff_files_from(ids, None, &store, None, usize::MAX);
        let mut bound = 0;
        let (items, reads, _) = in_pages(&sizes, |start, size| {
            if let Some(key) = start {
                bound += place_bound(Some(&a), Some(&b), &names_of(key), &store);
            }
            let (page, read) = run_diff_files_from(ids, start, &store, None, size);
            (page, read.len())
        });
        prop_assert_eq!(&items, &all);
        prop_assert!(reads <= whole.len() + bound);
    }
}

proptest! {
    // Lists of changes are slow to generate: as many cases as the other tests of lists.
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn file_changes_read_in_pages_are_read_whole_and_a_path_per_page(
        changes in file_changes(400),
        sizes in page_sizes(),
    ) {
        check_walk_pages::<FileChangeMap>(&changes, &sizes);
    }
}
