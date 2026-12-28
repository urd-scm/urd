//! The flat limit. A map is flat when its entries fit in the flat limit, or when the cut rule
//! makes one node of them at level 0; else it is sharded, its level 0 holds two nodes or
//! more, and its root carries more than the flat limit. Builds, reads, updates and the
//! decoders all follow that rule, at every flat limit up to the limit.
//!
//! (The rest of the module runs with the flat limit of [`TREE`], below the limit as for real
//! trees; the properties here run at several.)

use std::collections::BTreeMap;

use proptest::prelude::*;

use super::{
    Store, TREE, batch, build_by_definition_with, build_tree, check_update_with, cut_by_definition,
    entry_size, is_flat, reader, store_of, tree_entries,
};
use crate::Hash;
use crate::cbor::Value;
use crate::changeset::FileKind;
use crate::id::{ContentId, TreeId};
use crate::object::{ObjectError, ObjectType};
use crate::path::Name;
use crate::shard::{
    LIMIT, Map, MapKind, Node, Params, ShardError, Walk, encode_node, lookup, reference,
};
use crate::tree::{self, Entry, TreeMap};

/// The small constants of trees, with a flat limit far below the limit: a map of two or
/// three entries is sharded when it holds a cut.
const SMALL_FLAT: Params = Params { flat: 120, ..TREE };

/// The small constants of trees with the flat limit at the limit: no map past the flat limit
/// makes one node, since a cut is forced before.
const TREE_LIMIT: Params = Params { flat: 400, ..TREE };

/// Flat limits the properties run at: from below the minimum to the limit.
fn flat_limit() -> impl Strategy<Value = usize> {
    prop::sample::select(vec![40, 60, 120, TREE.flat, 250, TREE.limit])
}

/// The sum of the sizes of the entries.
fn size_of(entries: &[(Name, Entry)]) -> usize {
    entries
        .iter()
        .map(|(name, entry)| entry_size::<TreeMap>(name, entry))
        .sum()
}

/// The number of nodes the cut rule makes of the entries at level 0.
fn nodes_at_level_zero(params: Params, entries: &[(Name, Entry)]) -> usize {
    let items: Vec<(Vec<u8>, usize)> = entries
        .iter()
        .map(|(name, entry)| {
            (
                TreeMap::key_bytes(name).to_vec(),
                entry_size::<TreeMap>(name, entry),
            )
        })
        .collect();
    cut_by_definition(params, 0, &items).len()
}

/// The bytes of a flat tree of `entries`, whatever their size or cuts.
fn flat_bytes(entries: &[(Name, Entry)]) -> Vec<u8> {
    let values: Vec<Value> = entries
        .iter()
        .map(|(name, entry)| TreeMap::entry_value(name, entry))
        .collect();
    encode_node(ObjectType::Tree, 0, values)
}

/// Checks the layout of `entries` with `params`: the builder and `Tree::build` are the
/// definition, every object decodes alone with both decoders, the whole tree is read back and
/// checked, and a sharded tree has two nodes or more at level 0 and a root that carries more
/// than the flat limit.
fn check_layout_with(params: Params, entries: &[(Name, Entry)]) {
    let built = build_tree(params, entries);
    let root = built.root.unwrap();
    let store = store_of(&built.objects);
    assert_eq!(store.len(), built.objects.len(), "no object is given twice");
    let (expected_root, expected) = build_by_definition_with::<TreeMap>(params, entries);
    assert_eq!(Some(root), expected_root);
    assert_eq!(store, expected);

    let map: BTreeMap<Name, Entry> = entries.iter().cloned().collect();
    let mut objects = Vec::new();
    let id = tree::build_with(params, &map, |object| objects.push(object));
    assert_eq!(id.hash(), root, "Tree::build and the builder agree");
    assert_eq!(store_of(&objects), store);

    for object in &built.objects {
        if object.ty == ObjectType::Tree {
            let decoded = TreeMap::decode_root(&object.bytes, params).unwrap();
            assert!(reference::tree_root(&object.bytes, params).is_ok());
            let flat = matches!(decoded.node, Node::Entries(_));
            assert_eq!(flat, is_flat::<TreeMap>(params, entries));
            if let Node::Pointers(_, pointers) = &decoded.node {
                assert!(pointers.len() >= 2, "a sharded root has two pointers");
                assert!(decoded.entries_size > params.flat as u64);
                assert!(nodes_at_level_zero(params, entries) >= 2);
            }
        } else {
            TreeMap::decode_shard(&object.bytes, params).unwrap();
            assert!(reference::tree_shard(&object.bytes, params).is_ok());
        }
    }

    let read: Vec<(Name, Entry)> = Walk::<TreeMap, _>::new(params, root, reader(&store))
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(read, entries);
    for (name, entry) in entries.iter().step_by(3) {
        let found =
            lookup::<TreeMap, _>(params, root, name.as_str().as_bytes(), reader(&store)).unwrap();
        assert_eq!(found, Some(*entry));
    }
    let check = tree::check_layout_with(params, TreeId::from_hash(root), reader(&store));
    assert_eq!(check, Ok(()));
}

/// File `i`, with a name of three digits.
fn file(i: u32) -> (Name, Entry) {
    let entry = Entry::File {
        content: ContentId::of(&i.to_le_bytes()),
        size: u64::from(i),
        kind: FileKind::Regular,
    };
    (Name::new(format!("f{i:03}")).unwrap(), entry)
}

/// The first `count` files.
fn files(count: u32) -> Vec<(Name, Entry)> {
    (0..count).map(file).collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn at_any_flat_limit_trees_are_laid_out_as_the_rule_says(
        flat in flat_limit(),
        entries in tree_entries(120),
    ) {
        check_layout_with(Params { flat, ..TREE }, &entries);
    }

    #[test]
    fn at_any_flat_limit_an_update_gives_the_layout_of_a_fresh_build(
        flat in flat_limit(),
        entries in tree_entries(120),
        batch in batch(),
    ) {
        let params = Params { flat, ..TREE };
        let built = build_tree(params, &entries);
        let store = store_of(&built.objects);
        let edits = batch.edits(&entries);
        check_update_with(params, built.root.unwrap(), &store, &entries, &edits);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn at_any_flat_limit_twenty_updates_in_a_row_each_give_a_fresh_build(
        flat in flat_limit(),
        entries in tree_entries(120),
        batches in prop::collection::vec(batch(), 20),
    ) {
        let params = Params { flat, ..TREE };
        let built = build_tree(params, &entries);
        let (mut store, mut root, mut entries): (Store, Hash, _) =
            (store_of(&built.objects), built.root.unwrap(), entries);
        for batch in &batches {
            let edits = batch.edits(&entries);
            (store, root, entries) = check_update_with(params, root, &store, &entries, &edits);
        }
    }
}

#[test]
fn a_tree_past_the_flat_limit_is_flat_exactly_when_it_makes_one_node() {
    // The first files, one more at a time: past the flat limit, some make one node and are
    // flat, others hold a cut and are sharded, at every size up to the limit.
    let (mut one_node, mut sharded) = (0, 0);
    for count in 1..=12 {
        let entries = files(count);
        let size = size_of(&entries);
        check_layout_with(SMALL_FLAT, &entries);
        let built = build_tree(SMALL_FLAT, &entries);
        let root = built.objects.last().unwrap();
        let flat = matches!(
            TreeMap::decode_root(&root.bytes, SMALL_FLAT).unwrap().node,
            Node::Entries(_)
        );
        if size > SMALL_FLAT.flat {
            if nodes_at_level_zero(SMALL_FLAT, &entries) == 1 {
                assert!(flat, "{count} files make one node: flat");
                assert_eq!(built.objects.len(), 1, "one object");
                assert_eq!(
                    root.bytes,
                    flat_bytes(&entries),
                    "as flat trees always were"
                );
                one_node += 1;
            } else {
                assert!(!flat, "{count} files hold a cut: sharded");
                sharded += 1;
            }
        } else {
            assert!(flat, "{count} files fit in the flat limit");
        }
    }
    assert!(
        one_node > 0 && sharded > 0,
        "{one_node} flat, {sharded} sharded"
    );
}

#[test]
fn a_flat_tree_past_the_flat_limit_with_an_early_cut_is_refused() {
    // Files whose entries pass the flat limit and hold a cut before their last: the same
    // entries written flat are refused with the small flat limit, accepted with the limit.
    let mut refused = 0;
    for count in 1..=12 {
        let entries = files(count);
        let size = size_of(&entries);
        if size <= SMALL_FLAT.flat || size > SMALL_FLAT.limit {
            continue;
        }
        let bytes = flat_bytes(&entries);
        let cuts = nodes_at_level_zero(SMALL_FLAT, &entries);
        let decoded = TreeMap::decode_root(&bytes, SMALL_FLAT).map(|decoded| decoded.node);
        let by_reference = reference::tree_root(&bytes, SMALL_FLAT);
        if cuts >= 2 {
            assert!(
                matches!(
                    decoded,
                    Err(ObjectError::Shard(ShardError::EarlyCut { .. }))
                ),
                "{count} files"
            );
            assert!(by_reference.is_err());
            refused += 1;
        } else {
            assert!(decoded.is_ok() && by_reference.is_ok(), "{count} files");
        }
        assert!(TreeMap::decode_root(&bytes, TREE_LIMIT).is_ok());
        assert!(reference::tree_root(&bytes, TREE_LIMIT).is_ok());
    }
    assert!(refused > 0);
}

#[test]
fn a_flat_tree_at_the_flat_limit_to_the_byte_is_flat_whatever_cut_it_holds() {
    // Files whose entries hold a cut before their last, with the flat limit at their size:
    // they fit, so they are flat, read as such; one byte less, the cut refuses them.
    let mut fitting = 0;
    for count in 1..=12 {
        let entries = files(count);
        let size = size_of(&entries);
        let params = Params {
            flat: size,
            ..SMALL_FLAT
        };
        if size > params.limit || nodes_at_level_zero(params, &entries) < 2 {
            continue;
        }
        let bytes = flat_bytes(&entries);
        assert_eq!(
            build_tree(params, &entries).objects.last().unwrap().bytes,
            bytes
        );
        assert!(
            TreeMap::decode_root(&bytes, params).is_ok(),
            "{count} files"
        );
        assert!(
            reference::tree_root(&bytes, params).is_ok(),
            "{count} files"
        );
        let one_byte_less = Params {
            flat: size - 1,
            ..params
        };
        assert!(matches!(
            TreeMap::decode_root(&bytes, one_byte_less),
            Err(ObjectError::Shard(ShardError::EarlyCut { .. }))
        ));
        fitting += 1;
    }
    assert!(fitting > 0);
}

#[test]
fn a_flat_tree_past_the_limit_is_too_large_whatever_the_flat_limit() {
    // Past the limit, a flat tree is refused as too large, as it is with the flat limit at
    // the limit, not for the cut it holds.
    let entries = files(12);
    let size = size_of(&entries);
    assert!(size > SMALL_FLAT.limit);
    let bytes = flat_bytes(&entries);
    let expected = Some(ObjectError::Shard(ShardError::TooLarge { size }));
    for params in [SMALL_FLAT, TREE_LIMIT] {
        assert_eq!(TreeMap::decode_root(&bytes, params).err(), expected);
        assert_eq!(reference::tree_root(&bytes, params).err(), expected);
    }
}

#[test]
fn a_sharded_root_whose_entries_fit_in_the_flat_limit_is_refused() {
    // Trees sharded with the small flat limit whose entries fit in the limit: read with the
    // flat limit at the limit, a map that small is flat.
    let mut refused = 0;
    for count in 1..=12 {
        let entries = files(count);
        let size = size_of(&entries);
        if size > SMALL_FLAT.limit || nodes_at_level_zero(SMALL_FLAT, &entries) < 2 {
            continue;
        }
        let built = build_tree(SMALL_FLAT, &entries);
        let root = &built.objects.last().unwrap().bytes;
        assert!(matches!(
            TreeMap::decode_root(root, SMALL_FLAT).unwrap().node,
            Node::Pointers(..)
        ));
        let expected = Some(ObjectError::Shard(ShardError::TooSmall {
            size: size as u64,
        }));
        assert_eq!(TreeMap::decode_root(root, TREE_LIMIT).err(), expected);
        assert_eq!(reference::tree_root(root, TREE_LIMIT).err(), expected);
        refused += 1;
    }
    assert!(refused > 0);
}

#[test]
fn an_update_that_leaves_one_node_makes_a_flat_tree() {
    // From a sharded tree of many files, remove all but a run that makes one node at level
    // 0 and passes the flat limit: the update gives the flat tree a fresh build gives, from
    // a node it kept whole or one it made.
    let entries = files(40);
    let built = build_tree(SMALL_FLAT, &entries);
    let store = store_of(&built.objects);
    let mut seen = 0;
    for start in 0..entries.len() {
        for end in start + 1..=entries.len() {
            let run = &entries[start..end];
            if size_of(run) <= SMALL_FLAT.flat || nodes_at_level_zero(SMALL_FLAT, run) != 1 {
                continue;
            }
            let edits: Vec<(Name, Option<Entry>)> = entries
                .iter()
                .enumerate()
                .filter(|&(i, _)| i < start || i >= end)
                .map(|(_, (name, _))| (name.clone(), None))
                .collect();
            let (_, root, _) =
                check_update_with(SMALL_FLAT, built.root.unwrap(), &store, &entries, &edits);
            let fresh = build_tree(SMALL_FLAT, run);
            assert_eq!(Some(root), fresh.root);
            assert_eq!(root, ObjectType::Tree.hash(&flat_bytes(run)), "flat");
            seen += 1;
        }
    }
    assert!(seen > 0);
}

#[test]
fn the_real_constants_are_those_of_each_kind() {
    // Trees are cut small: flat up to 2 KiB, natural cuts about every 2 KiB, none before
    // 512 bytes.
    assert_eq!(
        Params::of(MapKind::Tree),
        Params {
            limit: LIMIT,
            flat: 2_048,
            minimum: 512,
            unit: u64::MAX / 2_048,
            largest_item: 340,
        }
    );
    // Lists of file changes are cut as they always were: flat up to the limit.
    assert_eq!(
        Params::of(MapKind::FileChanges),
        Params {
            limit: LIMIT,
            flat: LIMIT,
            minimum: 2_048,
            unit: u64::MAX / 8_192,
            largest_item: 8_320,
        }
    );
}
