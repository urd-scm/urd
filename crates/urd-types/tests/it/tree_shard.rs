//! Specification of large directories: the objects of a sharded tree, what decoding them
//! refuses, how a tree is built and read back, and its frozen layout.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::collections::BTreeMap;
use std::num::NonZeroU8;
use std::ops::Range;

use urd_types::changeset::FileKind;
use urd_types::id::{ContentId, TreeId, TreeShardId};
use urd_types::object::{Object, ObjectError, ObjectType};
use urd_types::path::Name;
use urd_types::shard::{
    self, BuildError, Cutter, LIMIT, LayoutError, MapKind, NewObject, ReadError, ShardError,
};
use urd_types::tree::{self, Entry, Rollup, Tree, TreeBuilder, TreePointer, TreeRoot, TreeShard};
use urd_types::{Domain, Hash};

/// Parses hex bytes, ignoring spaces. `{xx*n}` stands for the byte `xx` repeated `n` times.
/// On each line, the bytes end at the first word that is neither: the rest is a comment.
fn hex(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for line in s.lines() {
        for token in line.split_whitespace() {
            if let Some(rep) = token.strip_prefix('{').and_then(|t| t.strip_suffix('}')) {
                let (byte, count) = rep.split_once('*').unwrap();
                let byte = u8::from_str_radix(byte, 16).unwrap();
                out.extend(std::iter::repeat_n(byte, count.parse().unwrap()));
            } else if token.len() % 2 == 0 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
                for i in (0..token.len()).step_by(2) {
                    out.push(u8::from_str_radix(&token[i..i + 2], 16).unwrap());
                }
            } else {
                break;
            }
        }
    }
    out
}

fn name(s: &str) -> Name {
    Name::new(s).unwrap()
}

fn file(byte: u8, size: u64) -> Entry {
    Entry::File {
        content: ContentId::from_hash(Hash::from_bytes([byte; 32])),
        size,
        kind: FileKind::Regular,
    }
}

fn pointer(
    first: &str,
    byte: u8,
    rollup: (u64, u64, u64),
    count: u64,
    entries_size: u64,
) -> TreePointer {
    let (files, dirs, bytes) = rollup;
    TreePointer {
        first: name(first),
        shard: TreeShardId::from_hash(Hash::from_bytes([byte; 32])),
        rollup: Rollup { files, dirs, bytes },
        count,
        entries_size,
    }
}

fn level(n: u8) -> NonZeroU8 {
    NonZeroU8::new(n).unwrap()
}

/// The entry of the `i`-th name of the generated directories.
fn nth_entry(i: u32) -> Entry {
    Entry::File {
        content: ContentId::of(&i.to_le_bytes()),
        size: u64::from(i),
        kind: FileKind::Regular,
    }
}

/// A directory of `n` files named from a counter: `f0`, `f1`, ...
fn generated(n: u32) -> Tree {
    Tree {
        entries: (0..n)
            .map(|i| (name(&format!("f{i}")), nth_entry(i)))
            .collect(),
    }
}

type Store = BTreeMap<Hash, Vec<u8>>;

/// Builds `tree`, and returns its id and the objects it is made of, in the order the builder
/// gave them.
fn build(tree: &Tree) -> (TreeId, Vec<NewObject>) {
    let mut objects = Vec::new();
    let id = tree.build(|object| objects.push(object));
    (id, objects)
}

fn store_of(objects: &[NewObject]) -> Store {
    objects
        .iter()
        .map(|object| (object.hash, object.bytes.clone()))
        .collect()
}

fn reader(store: &Store) -> impl FnMut(Hash) -> Option<Vec<u8>> + '_ {
    |hash| store.get(&hash).cloned()
}

/// Puts `bytes` in the store as an object of type `ty`, and returns its hash.
fn put(store: &mut Store, ty: ObjectType, bytes: Vec<u8>) -> Hash {
    let hash = ty.hash(&bytes);
    store.insert(hash, bytes);
    hash
}

/// The root of a stored tree, which must be sharded.
fn sharded_root(store: &Store, id: TreeId) -> (NonZeroU8, Vec<TreePointer>) {
    match TreeRoot::from_bytes(&store[&id.hash()]).unwrap() {
        TreeRoot::Sharded { level, pointers } => (level, pointers),
        TreeRoot::Flat(_) => panic!("expected a sharded root"),
    }
}

/// The entries of a shard of level 0.
fn shard_entries(store: &Store, id: TreeShardId) -> BTreeMap<Name, Entry> {
    match TreeShard::from_bytes(&store[&id.hash()]).unwrap() {
        TreeShard::Entries(entries) => entries,
        TreeShard::Pointers { .. } => panic!("expected a shard of level 0"),
    }
}

/// Stores a shard of level 0 holding `entries`, and returns the pointer to it.
fn put_shard(store: &mut Store, entries: BTreeMap<Name, Entry>) -> TreePointer {
    let tree = Tree {
        entries: entries.clone(),
    };
    let hash = put(
        store,
        ObjectType::TreeShard,
        TreeShard::Entries(entries).to_bytes(),
    );
    TreePointer {
        first: tree.entries.keys().next().unwrap().clone(),
        shard: TreeShardId::from_hash(hash),
        rollup: tree.rollup(),
        count: tree.entries.len() as u64,
        entries_size: entries_size(&tree) as u64,
    }
}

/// The sum of the sizes of the entries of a tree.
fn entries_size(tree: &Tree) -> usize {
    tree.entries
        .iter()
        .map(|(name, entry)| tree::entry_size(name, entry))
        .sum()
}

/// Stores a root and returns its id.
fn put_root(store: &mut Store, level: NonZeroU8, pointers: Vec<TreePointer>) -> TreeId {
    let bytes = TreeRoot::Sharded { level, pointers }.to_bytes();
    TreeId::from_hash(put(store, ObjectType::Tree, bytes))
}

fn read_all(id: TreeId, store: &Store) -> Result<Tree, ReadError> {
    Tree::read(id, reader(store))
}

// The objects, byte by byte.

#[test]
fn a_shard_of_level_zero_lists_entries() {
    let shard = TreeShard::Entries(BTreeMap::from([
        (name("a"), file(0x22, 5)),
        (name("b"), file(0x23, 300)),
    ]));
    let bytes = hex(
        "21 01                              tag 0x21, format version 1
         a1                                 a map of one field
           00 82                            0: a list of two entries, as in a flat tree
             84 6161 00 5820 {22*32} 05     [\"a\", regular, content id, size 5]
             84 6162 00 5820 {23*32} 19012c [\"b\", regular, content id, size 300]",
    );
    assert_eq!(shard.to_bytes(), bytes);
    assert_eq!(TreeShard::from_bytes(&bytes).unwrap(), shard);
    assert_eq!(shard.id(), TreeShardId::of(&bytes));
    assert_eq!(shard.id().hash(), Hash::of(Domain::TreeShard, &bytes));
    assert_eq!(TreeShard::TYPE, ObjectType::TreeShard);
    assert_eq!(shard.level(), 0);
}

#[test]
fn a_shard_of_level_one_lists_pointers() {
    let shard = TreeShard::Pointers {
        level: level(1),
        pointers: vec![
            pointer("a", 0x33, (2, 1, 500), 3, 129),
            pointer("b", 0x34, (1, 0, 10), 1, 43),
        ],
    };
    let bytes = hex(
        "21 01                                     tag 0x21, format version 1
         a2                                        a map of two fields
           00 82                                   0: a list of two pointers
             88 6161 04 5820 {33*32} 02 01 1901f4 03 1881
                       [first name \"a\", type 4, shard id, files 2, dirs 1, bytes 500, count 3,
                        size 129]
             88 6162 04 5820 {34*32} 01 00 0a 01 182b
                       [first name \"b\", type 4, shard id, files 1, dirs 0, bytes 10, count 1,
                        size 43]
           01 01                                   1: level 1",
    );
    assert_eq!(shard.to_bytes(), bytes);
    assert_eq!(TreeShard::from_bytes(&bytes).unwrap(), shard);
    assert_eq!(shard.id(), TreeShardId::of(&bytes));
    assert_eq!(shard.level(), 1);
}

#[test]
fn the_root_of_a_sharded_tree_keeps_the_tree_tag() {
    let root = TreeRoot::Sharded {
        level: level(2),
        pointers: vec![
            pointer("a", 0x44, (100_000, 3, 1 << 32), 100_003, 4_500_000),
            pointer("m", 0x45, (7, 0, 1_000), 7, 301),
        ],
    };
    let bytes = hex(
        "20 01                                     tag 0x20 (a tree), format version 1
         a2                                        a map of two fields
           00 82                                   0: a list of two pointers
             88 6161 04 5820 {44*32} 1a000186a0 03 1b0000000100000000 1a000186a3 1a0044aa20
                 [\"a\", 4, shard id, files 100,000, dirs 3, bytes 2^32, count 100,003,
                  size 4,500,000]
             88 616d 04 5820 {45*32} 07 00 1903e8 07 19012d
                 [\"m\", 4, shard id, files 7, dirs 0, bytes 1,000, count 7, size 301]
           01 02                                   1: level 2",
    );
    assert_eq!(root.to_bytes(), bytes);
    assert_eq!(TreeRoot::from_bytes(&bytes).unwrap(), root);
    assert_eq!(root.id(), TreeId::of(&bytes));
    assert_eq!(TreeRoot::TYPE, ObjectType::Tree);
    assert_eq!(root.level(), 2);
    // The totals of the directory are the sums over the root's pointers.
    assert_eq!(
        root.rollup(),
        Rollup {
            files: 100_007,
            dirs: 3,
            bytes: (1 << 32) + 1_000
        }
    );
}

#[test]
fn a_flat_root_is_a_tree_as_it_always_was() {
    let tree = Tree {
        entries: BTreeMap::from([(name("a"), file(0x22, 5))]),
    };
    let root = TreeRoot::Flat(tree.clone());
    let bytes = hex("20 01 a1 00 81 84 6161 00 5820 {22*32} 05");
    assert_eq!(root.to_bytes(), bytes);
    assert_eq!(TreeRoot::from_bytes(&bytes).unwrap(), root);
    assert_eq!(tree.id(), TreeId::of(&bytes));
    assert_eq!(root.level(), 0);
    assert_eq!(root.rollup(), tree.rollup());
}

#[test]
fn the_largest_items_fit_their_bound() {
    let long = name(&"x".repeat(255));
    let largest_entry = Entry::Dir {
        tree: TreeId::from_hash(Hash::from_bytes([0xff; 32])),
        rollup: Rollup {
            files: u64::MAX,
            dirs: u64::MAX,
            bytes: u64::MAX,
        },
    };
    let largest_pointer = TreePointer {
        first: long.clone(),
        shard: TreeShardId::from_hash(Hash::from_bytes([0xff; 32])),
        rollup: Rollup {
            files: u64::MAX,
            dirs: u64::MAX,
            bytes: u64::MAX,
        },
        count: u64::MAX,
        entries_size: u64::MAX,
    };
    // 1 (list head) + 257 (name) + 1 (type) + 34 (id) + 3 × 9 (totals).
    assert_eq!(tree::entry_size(&long, &largest_entry), 320);
    // The same, with two more totals: the count and the size.
    assert_eq!(largest_pointer.size(), 338);
    assert!(320 <= MapKind::Tree.largest_item());
    assert!(338 <= MapKind::Tree.largest_item());
    let largest_file = Entry::File {
        content: ContentId::from_hash(Hash::from_bytes([0xff; 32])),
        size: u64::MAX,
        kind: FileKind::Symlink,
    };
    assert_eq!(tree::entry_size(&long, &largest_file), 302);
}

// What decoding refuses: each object below breaks one rule.

fn rejects_shard(bytes: &str) -> ObjectError {
    TreeShard::from_bytes(&hex(bytes)).unwrap_err()
}

fn rejects_root(bytes: &str) -> ObjectError {
    TreeRoot::from_bytes(&hex(bytes)).unwrap_err()
}

const ENTRY_A: &str = "84 6161 00 5820 {22*32} 05";
const POINTER_A: &str = "88 6161 04 5820 {33*32} 01 00 05 01 182b";
const POINTER_B: &str = "88 6162 04 5820 {34*32} 01 00 05 01 182b";

#[test]
fn refuses_a_level_out_of_range() {
    assert_eq!(
        rejects_shard(&format!("21 01 a2 00 81 {ENTRY_A} 01 00")),
        ObjectError::Shard(ShardError::Level(0))
    );
    assert_eq!(
        rejects_shard(&format!("21 01 a2 00 81 {POINTER_A} 01 190100")),
        ObjectError::Shard(ShardError::Level(256))
    );
    assert_eq!(
        rejects_root(&format!("20 01 a2 00 82 {POINTER_A} {POINTER_B} 01 00")),
        ObjectError::Shard(ShardError::Level(0))
    );
    assert!(matches!(
        rejects_shard(&format!("21 01 a2 00 81 {POINTER_A} 01 6131")),
        ObjectError::Malformed(_)
    ));
}

#[test]
fn refuses_items_of_the_wrong_kind_for_the_level() {
    assert_eq!(
        rejects_shard(&format!("21 01 a1 00 81 {POINTER_A}")),
        ObjectError::Shard(ShardError::PointerAtLevelZero)
    );
    assert_eq!(
        rejects_root(&format!("20 01 a1 00 81 {POINTER_A}")),
        ObjectError::Shard(ShardError::PointerAtLevelZero)
    );
    assert_eq!(
        rejects_shard(&format!("21 01 a2 00 81 {ENTRY_A} 01 01")),
        ObjectError::Shard(ShardError::EntryAboveLevelZero)
    );
    assert_eq!(
        rejects_root(&format!("20 01 a2 00 82 {ENTRY_A} {POINTER_B} 01 01")),
        ObjectError::Shard(ShardError::EntryAboveLevelZero)
    );
    // A pointer of the wrong shape is malformed, at any level: one total short, without its
    // size, or with one more element.
    for pointer in [
        "86 6161 04 5820 {33*32} 01 00 05",
        "87 6161 04 5820 {33*32} 01 00 05 01",
        "89 6161 04 5820 {33*32} 01 00 05 01 182b 00",
    ] {
        for shard in [
            format!("21 01 a2 00 81 {pointer} 01 01"),
            format!("21 01 a1 00 81 {pointer}"),
        ] {
            assert!(
                matches!(rejects_shard(&shard), ObjectError::Malformed(_)),
                "{shard}"
            );
        }
    }
}

#[test]
fn refuses_a_pointer_that_counts_nothing() {
    assert_eq!(
        rejects_shard(&format!(
            "21 01 a2 00 82 {POINTER_A} 88 6162 04 5820 {{34*32}} 01 00 05 00 182b 01 01"
        )),
        ObjectError::Shard(ShardError::ZeroCount)
    );
}

#[test]
fn refuses_an_empty_shard() {
    assert_eq!(
        rejects_shard("21 01 a0"),
        ObjectError::Shard(ShardError::Empty)
    );
    assert_eq!(
        rejects_shard("21 01 a1 01 01"),
        ObjectError::Shard(ShardError::Empty)
    );
    // An empty list is written as no list.
    assert_eq!(rejects_shard("21 01 a1 00 80"), ObjectError::NotCanonical);
}

#[test]
fn refuses_a_root_with_fewer_than_two_pointers() {
    assert_eq!(
        rejects_root(&format!("20 01 a2 00 81 {POINTER_A} 01 01")),
        ObjectError::Shard(ShardError::TooFewPointers)
    );
    assert_eq!(
        rejects_root("20 01 a1 01 01"),
        ObjectError::Shard(ShardError::TooFewPointers)
    );
    // A shard may have one pointer: only the root can't.
    assert!(TreeShard::from_bytes(&hex(&format!("21 01 a2 00 81 {POINTER_A} 01 01"))).is_ok());
}

#[test]
fn refuses_unsorted_or_repeated_pointers() {
    for list in [
        format!("82 {POINTER_B} {POINTER_A}"),
        format!("82 {POINTER_A} {POINTER_A}"),
    ] {
        assert_eq!(
            rejects_shard(&format!("21 01 a2 00 {list} 01 01")),
            ObjectError::NotCanonical
        );
        assert_eq!(
            rejects_root(&format!("20 01 a2 00 {list} 01 01")),
            ObjectError::NotCanonical
        );
    }
}

/// A file entry of 43 bytes: a five-letter name, a size under 24.
fn small_entry(i: u32) -> (Name, Entry) {
    (name(&format!("e{i:04}")), file(0x22, 0))
}

/// The position of the first entry at which the cut rule ends a node of level 0, if any.
fn first_cut(tree: &Tree) -> Option<usize> {
    let mut cutter = Cutter::new(MapKind::Tree, 0);
    tree.entries.iter().position(|(name, entry)| {
        cutter
            .push(name.as_str().as_bytes(), tree::entry_size(name, entry))
            .unwrap()
    })
}

#[test]
fn a_tree_is_flat_exactly_when_its_entries_fit_the_flat_limit_or_make_one_node() {
    // 49 files take 2,024 bytes, within the flat limit: flat, though the rule would cut them
    // at `f45`, the 41st.
    let within = generated(49);
    assert_eq!(entries_size(&within), 2_024);
    assert_eq!(first_cut(&within), Some(40));
    let (id, objects) = build(&within);
    let flat = TreeRoot::Flat(within.clone()).to_bytes();
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].bytes, flat);
    assert_eq!(id, TreeId::of(&flat));
    assert!(TreeRoot::from_bytes(&flat).is_ok());

    // One file more, 2,066 bytes: past the flat limit, and the same cut comes before the last
    // entry. Sharded: two shards and a root. The flat encoding of the same entries is
    // refused for that cut.
    let past = generated(50);
    assert_eq!(entries_size(&past), 2_066);
    assert_eq!(first_cut(&past), Some(40));
    let (id, objects) = build(&past);
    let store = store_of(&objects);
    assert_eq!(objects.len(), 3);
    let (_, pointers) = sharded_root(&store, id);
    assert_eq!(pointers.len(), 2);
    assert_eq!(pointers[0].count, 41);
    assert_eq!(read_all(id, &store).unwrap(), past);
    assert_eq!(
        TreeRoot::from_bytes(&TreeRoot::Flat(past).to_bytes()),
        Err(ObjectError::Shard(ShardError::EarlyCut { index: 40 }))
    );

    // 124 entries of 43 bytes, 5,332 bytes, whose first cut is at the last: one node, so
    // flat. The flat encoding decodes.
    let one_node = Tree {
        entries: (0..124).map(small_entry).collect(),
    };
    assert_eq!(first_cut(&one_node), Some(123));
    let (id, objects) = build(&one_node);
    let flat = TreeRoot::Flat(one_node.clone()).to_bytes();
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].bytes, flat);
    assert_eq!(id, TreeId::of(&flat));
    assert_eq!(TreeRoot::from_bytes(&flat), Ok(TreeRoot::Flat(one_node)));
}

#[test]
fn a_flat_tree_ends_where_a_cut_is_forced() {
    // Entries of 43 bytes whose names never pass the hash test of level 0: only the forced
    // cut ends their node, at the first entry past `LIMIT − 340` = 65,132 bytes, the 1,515th.
    let threshold = MapKind::Tree.threshold(5).unwrap();
    let names: Vec<(Name, Entry)> = (0..)
        .map(small_entry)
        .filter(|(name, _)| shard::boundary_hash(0, name.as_str().as_bytes()) >= threshold)
        .take(1_516)
        .collect();
    let tree = |count: usize| Tree {
        entries: names[..count].iter().cloned().collect(),
    };

    // Up to that entry, 65,145 bytes: one node, so flat. The tree is one object, and it
    // decodes.
    let largest = tree(1_515);
    assert_eq!(entries_size(&largest), 65_145);
    assert_eq!(first_cut(&largest), Some(1_514));
    let (id, objects) = build(&largest);
    let flat = TreeRoot::Flat(largest.clone()).to_bytes();
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].bytes, flat);
    assert_eq!(id, TreeId::of(&flat));
    assert!(TreeRoot::from_bytes(&flat).is_ok());
    assert!(flat.len() <= 65_536);

    // One entry more: the cut is forced before the last. Sharded, two shards and a root; the
    // flat encoding is refused for that cut, though it fits in the limit.
    let over = tree(1_516);
    assert!(entries_size(&over) <= LIMIT);
    let (id, objects) = build(&over);
    assert_eq!(objects.len(), 3, "two shards and a root");
    assert_eq!(depth(&store_of(&objects), id), 2);
    assert_eq!(
        TreeRoot::from_bytes(&TreeRoot::Flat(over).to_bytes()),
        Err(ObjectError::Shard(ShardError::EarlyCut { index: 1_514 }))
    );
}

#[test]
fn a_flat_tree_past_the_limit_is_too_large() {
    // 1,521 entries of 43 bytes take 65,403 bytes. A name of 30 bytes or more has a text
    // head of two bytes: its entry takes 39 bytes more than the name.
    let sized = |long_name: usize| {
        let mut entries: BTreeMap<Name, Entry> = (0..1_521).map(small_entry).collect();
        let long = name(&format!("e9999{}", "x".repeat(long_name - 5)));
        entries.insert(long, file(0x22, 0));
        Tree { entries }
    };

    // At the limit, the flat encoding is refused for the cuts its entries hold; one byte
    // more, as too large, whatever cuts they hold.
    let at_limit = sized(30);
    assert_eq!(entries_size(&at_limit), LIMIT);
    assert!(matches!(
        TreeRoot::from_bytes(&TreeRoot::Flat(at_limit).to_bytes()),
        Err(ObjectError::Shard(ShardError::EarlyCut { .. }))
    ));
    let over = sized(31);
    assert_eq!(entries_size(&over), LIMIT + 1);
    let (id, objects) = build(&over);
    assert!(objects.len() >= 3, "at least two shards and a root");
    assert_eq!(depth(&store_of(&objects), id), 3);
    assert_eq!(
        TreeRoot::from_bytes(&TreeRoot::Flat(over).to_bytes()),
        Err(ObjectError::Shard(ShardError::TooLarge { size: LIMIT + 1 }))
    );
}

/// Entries named from a counter, up to and including the first one at which the cut rule
/// ends a node; and the index of that one.
fn entries_to_first_cut() -> (Vec<(Name, Entry)>, usize) {
    let mut cutter = Cutter::new(MapKind::Tree, 0);
    let mut entries = Vec::new();
    for i in 0.. {
        let (name, entry) = small_entry(i);
        let cut = cutter
            .push(name.as_str().as_bytes(), tree::entry_size(&name, &entry))
            .unwrap();
        entries.push((name, entry));
        if cut {
            break;
        }
    }
    let index = entries.len() - 1;
    (entries, index)
}

/// A shard of level 0 that ends at its only cut, of less than 600 bytes: entries of 43 bytes
/// to the minimum of trees, then, unless the last of them ends the node, one whose name passes
/// the hash test of level 0.
fn small_closed_shard() -> BTreeMap<Name, Entry> {
    let mut cutter = Cutter::new(MapKind::Tree, 0);
    let mut push = |name: &Name, entry: &Entry| {
        cutter
            .push(name.as_str().as_bytes(), tree::entry_size(name, entry))
            .unwrap()
    };
    let mut entries = BTreeMap::new();
    // 12 entries of 43 bytes reach the minimum, 512 bytes, at the last: no cut before.
    for i in 0..12 {
        let (name, entry) = small_entry(i);
        let cut = push(&name, &entry);
        assert!(!cut || i == 11, "no cut under the minimum");
        entries.insert(name, entry);
        if cut {
            return entries;
        }
    }
    let last = (0..1_000)
        .map(|i| name(&format!("e0011!{i}")))
        .find(|name| {
            let key = name.as_str().as_bytes();
            shard::boundary_hash(0, key) < MapKind::Tree.threshold(key.len()).unwrap()
        })
        .unwrap();
    assert!(
        push(&last, &file(0x22, 0)),
        "a name that passes ends the node"
    );
    entries.insert(last, file(0x22, 0));
    entries
}

#[test]
fn refuses_a_shard_with_a_cut_before_its_last_item() {
    let (mut entries, cut) = entries_to_first_cut();
    // Up to the cut, the shard is closed and decodes.
    let closed = TreeShard::Entries(entries.iter().cloned().collect());
    assert!(TreeShard::from_bytes(&closed.to_bytes()).is_ok());
    // One entry more, and the cut falls before the last item.
    entries.push(small_entry(u32::try_from(entries.len()).unwrap()));
    let early = TreeShard::Entries(entries.into_iter().collect());
    assert_eq!(
        TreeShard::from_bytes(&early.to_bytes()),
        Err(ObjectError::Shard(ShardError::EarlyCut { index: cut }))
    );
}

#[test]
fn refuses_a_root_with_a_cut_before_its_last_item() {
    // Pointers named from a counter, until the cut rule of level 1 ends a node. Each one
    // carries more than the limit of entries, as any two in a root must.
    let mut cutter = Cutter::new(MapKind::Tree, 1);
    let mut pointers = Vec::new();
    for i in 0.. {
        let p = pointer(&format!("p{i:04}"), 0x33, (1, 0, 5), 1, 70_000);
        let cut = cutter.push(p.first.as_str().as_bytes(), p.size()).unwrap();
        pointers.push(p);
        if cut {
            break;
        }
    }
    let cut = pointers.len() - 1;
    let root = TreeRoot::Sharded {
        level: level(1),
        pointers: pointers.clone(),
    };
    assert!(TreeRoot::from_bytes(&root.to_bytes()).is_ok());
    pointers.push(pointer("q", 0x33, (1, 0, 5), 1, 70_000));
    let root = TreeRoot::Sharded {
        level: level(1),
        pointers,
    };
    assert_eq!(
        TreeRoot::from_bytes(&root.to_bytes()),
        Err(ObjectError::Shard(ShardError::EarlyCut { index: cut }))
    );
}

#[test]
fn refuses_objects_of_another_type() {
    assert_eq!(
        rejects_shard(&format!("20 01 a1 00 81 {ENTRY_A}")),
        ObjectError::WrongType {
            expected: ObjectType::TreeShard,
            found: 0x20
        }
    );
    assert_eq!(
        rejects_root(&format!("21 01 a1 00 81 {ENTRY_A}")),
        ObjectError::WrongType {
            expected: ObjectType::Tree,
            found: 0x21
        }
    );
    assert_eq!(
        rejects_shard(&format!("21 01 a2 00 81 {POINTER_A} 02 01")),
        ObjectError::UnknownField {
            what: "tree shard",
            key: 2
        }
    );
}

// Building.

#[test]
fn a_small_tree_is_one_flat_object() {
    // 49 files, 2,024 bytes: within the flat limit of trees.
    let tree = generated(49);
    assert!(entries_size(&tree) <= MapKind::Tree.flat_limit());
    let (id, objects) = build(&tree);
    let bytes = TreeRoot::Flat(tree.clone()).to_bytes();
    assert_eq!(
        objects,
        vec![NewObject {
            ty: ObjectType::Tree,
            hash: id.hash(),
            bytes: bytes.clone()
        }]
    );
    assert_eq!(id, TreeId::of(&bytes));
    assert_eq!(tree.id(), id);

    // The empty tree too.
    let (id, objects) = build(&Tree::default());
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].bytes, hex("20 01 a0"));
    assert_eq!(id, Tree::default().id());
}

#[test]
fn the_builder_takes_entries_in_order() {
    let mut builder = TreeBuilder::new(|_| {});
    builder.push(name("b"), file(1, 1)).unwrap();
    for out_of_order in ["a", "b"] {
        assert_eq!(
            builder.push(name(out_of_order), file(1, 1)),
            Err(BuildError::OutOfOrder {
                previous: "b".to_owned(),
                key: out_of_order.to_owned(),
            })
        );
    }
    builder.push(name("c"), file(1, 2)).unwrap();
    assert_eq!(
        builder.rollup(),
        Rollup {
            files: 2,
            dirs: 0,
            bytes: 3
        }
    );
    assert_eq!(builder.count(), 2);
    let id = builder.finish().unwrap();
    let expected = Tree {
        entries: BTreeMap::from([(name("b"), file(1, 1)), (name("c"), file(1, 2))]),
    };
    assert_eq!(id, expected.id());
}

#[test]
fn a_large_tree_is_read_back_whole() {
    let tree = generated(5_000);
    let (id, objects) = build(&tree);
    assert_eq!(id, tree.id());
    assert!(objects.len() > 2);
    // The root comes last, and is the only object of type tree.
    assert_eq!(objects.last().unwrap().hash, id.hash());
    for object in &objects {
        assert_eq!(object.hash, object.ty.hash(&object.bytes));
        assert!(object.bytes.len() <= 65_536);
        let bytes = match object.ty {
            ObjectType::Tree => TreeRoot::from_bytes(&object.bytes).unwrap().to_bytes(),
            ObjectType::TreeShard => TreeShard::from_bytes(&object.bytes).unwrap().to_bytes(),
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(bytes, object.bytes, "every object decodes alone to itself");
    }
    let store = store_of(&objects);
    assert_eq!(store.len(), objects.len(), "no object is given twice");

    assert_eq!(read_all(id, &store).unwrap(), tree);
    let entries: Vec<(Name, Entry)> = tree::entries(id, reader(&store))
        .collect::<Result<_, _>>()
        .unwrap();
    let expected: Vec<(Name, Entry)> = tree
        .entries
        .iter()
        .map(|(name, entry)| (name.clone(), *entry))
        .collect();
    assert_eq!(entries, expected);
    assert_eq!(tree::check_layout(id, reader(&store)), Ok(()));

    // The totals of the root's pointers are the totals of the directory.
    let root = TreeRoot::from_bytes(&store[&id.hash()]).unwrap();
    assert_eq!(root.rollup(), tree.rollup());

    for (i, (name, entry)) in tree.entries.iter().enumerate() {
        if i % 97 == 0 {
            assert_eq!(
                tree::lookup(id, name.as_str(), reader(&store)),
                Ok(Some(*entry))
            );
        }
    }
    for absent in ["", "a", "f", "f10000", "f2500x", "g", "zzz"] {
        assert_eq!(
            tree::lookup(id, absent, reader(&store)),
            Ok(None),
            "{absent:?}"
        );
    }
}

#[test]
fn a_lookup_reads_one_node_per_level() {
    let tree = generated(5_000);
    let (id, objects) = build(&tree);
    let store = store_of(&objects);
    let (level, _) = sharded_root(&store, id);
    let mut reads = 0;
    let found = tree::lookup(id, "f1234", |hash| {
        reads += 1;
        store.get(&hash).cloned()
    });
    assert_eq!(found, Ok(Some(nth_entry(1234))));
    assert_eq!(reads, usize::from(level.get()) + 1);
}

// Reading a layout that is wrong somewhere: what a reader that walks from the root sees.

/// A stored tree of two levels, and its root's pointers: 2,000 files, in 40 shards.
fn two_levels() -> (Tree, TreeId, Store, Vec<TreePointer>) {
    let tree = generated(2_000);
    let (id, objects) = build(&tree);
    let store = store_of(&objects);
    let (level, pointers) = sharded_root(&store, id);
    assert_eq!(
        level.get(),
        1,
        "the tests below expect a root above the leaves"
    );
    assert!(pointers.len() >= 4);
    (tree, id, store, pointers)
}

fn layout_error(result: Result<Tree, ReadError>) -> LayoutError {
    match result {
        Err(ReadError::Layout { error, .. }) => error,
        other => panic!("expected a layout error, got {other:?}"),
    }
}

#[test]
fn a_pointer_must_carry_the_count_totals_and_size_of_its_shard() {
    let (_, _, mut store, pointers) = two_levels();
    for edit in [
        |p: &mut TreePointer| p.count += 1,
        |p: &mut TreePointer| p.rollup.bytes += 1,
        |p: &mut TreePointer| p.rollup.files -= 1,
        |p: &mut TreePointer| p.rollup.dirs += 1,
        |p: &mut TreePointer| p.entries_size += 1,
        |p: &mut TreePointer| p.entries_size -= 1,
    ] {
        let mut tampered = pointers.clone();
        edit(&mut tampered[1]);
        let id = put_root(&mut store, level(1), tampered);
        let error = read_all(id, &store);
        assert_eq!(
            error,
            Err(ReadError::Layout {
                hash: pointers[1].shard.hash(),
                error: LayoutError::Totals
            })
        );
        assert!(tree::check_layout(id, reader(&store)).is_err());
    }
}

#[test]
fn a_pointer_to_a_shard_of_pointers_must_carry_the_size_below_it() {
    // Three levels: the root's pointers name shards of pointers, whose size is the sum of
    // the sizes their own pointers carry.
    let tree = generated(20_000);
    let (id, objects) = build(&tree);
    let mut store = store_of(&objects);
    let (root_level, pointers) = sharded_root(&store, id);
    assert_eq!(root_level.get(), 2);
    let TreeShard::Pointers {
        pointers: below, ..
    } = TreeShard::from_bytes(&store[&pointers[1].shard.hash()]).unwrap()
    else {
        panic!("expected a shard of pointers");
    };
    let sum: u64 = below.iter().map(|pointer| pointer.entries_size).sum();
    assert_eq!(pointers[1].entries_size, sum);
    for size in [sum - 1, sum + 1] {
        let mut tampered = pointers.clone();
        tampered[1].entries_size = size;
        let id = put_root(&mut store, root_level, tampered);
        let error = Err(ReadError::Layout {
            hash: pointers[1].shard.hash(),
            error: LayoutError::Totals,
        });
        assert_eq!(read_all(id, &store), error);
        // A lookup through that pointer sees it too.
        assert_eq!(
            tree::lookup(id, below[0].first.as_str(), reader(&store)),
            error.map(|_: Tree| None)
        );
    }
}

#[test]
fn a_pointer_must_name_the_first_entry_of_its_shard() {
    let (_, _, mut store, pointers) = two_levels();
    let mut tampered = pointers.clone();
    let second = shard_entries(&store, pointers[1].shard)
        .into_keys()
        .nth(1)
        .unwrap();
    tampered[1].first = second.clone();
    let id = put_root(&mut store, level(1), tampered);
    let error = Err(ReadError::Layout {
        hash: pointers[1].shard.hash(),
        error: LayoutError::FirstKey,
    });
    assert_eq!(read_all(id, &store), error);
    // A lookup that goes through that pointer sees it too.
    assert_eq!(
        tree::lookup(id, second.as_str(), reader(&store)),
        error.map(|_: Tree| None)
    );
}

#[test]
fn the_level_of_a_root_must_be_one_above_its_shards() {
    let (_, _, mut store, mut pointers) = two_levels();
    // The pointers up to the first cut of level 2, so that the root decodes alone: a root of
    // level 2 over shards of level 0.
    let mut cutter = Cutter::new(MapKind::Tree, 2);
    if let Some(cut) = pointers.iter().position(|pointer| {
        cutter
            .push(pointer.first.as_str().as_bytes(), pointer.size())
            .unwrap()
    }) {
        pointers.truncate(cut + 1);
    }
    assert!(pointers.len() >= 2);
    let id = put_root(&mut store, level(2), pointers);
    assert_eq!(
        layout_error(read_all(id, &store)),
        LayoutError::Level {
            expected: 1,
            found: 0
        }
    );
}

#[test]
fn swapped_entries_are_refused() {
    let (_, _, mut store, pointers) = two_levels();
    let entries: Vec<(Name, Entry)> = shard_entries(&store, pointers[1].shard)
        .into_iter()
        .collect();
    // The encoding of each entry alone, from a shard of one entry: `21 01 a1 00 81 <entry>`.
    let encoded: Vec<Vec<u8>> = entries
        .iter()
        .map(|entry| TreeShard::Entries([entry.clone()].into()).to_bytes()[5..].to_vec())
        .collect();
    let mut bytes = hex("21 01 a1 00");
    let n = u8::try_from(encoded.len()).unwrap();
    assert!(n >= 24);
    bytes.extend([0x98, n]);
    bytes.extend(&encoded[1]);
    bytes.extend(&encoded[0]);
    for entry in &encoded[2..] {
        bytes.extend(entry);
    }
    let hash = put(&mut store, ObjectType::TreeShard, bytes);
    let mut tampered = pointers.clone();
    tampered[1].shard = TreeShardId::from_hash(hash);
    let id = put_root(&mut store, level(1), tampered);
    assert_eq!(
        read_all(id, &store),
        Err(ReadError::Object {
            hash,
            error: ObjectError::NotCanonical
        })
    );
}

#[test]
fn every_node_but_the_last_of_its_level_must_be_closed() {
    // The last entry of a shard moved to the start of the next one: the first shard no longer
    // ends at a cut.
    let (_, _, mut store, pointers) = two_levels();
    let mut first = shard_entries(&store, pointers[1].shard);
    let mut second = shard_entries(&store, pointers[2].shard);
    let (moved, entry) = first.pop_last().unwrap();
    second.insert(moved, entry);
    let mut tampered = pointers.clone();
    tampered[1] = put_shard(&mut store, first.clone());
    tampered[2] = put_shard(&mut store, second);
    let id = put_root(&mut store, level(1), tampered.clone());
    let expected = ReadError::Layout {
        hash: tampered[1].shard.hash(),
        error: LayoutError::NotClosed,
    };
    assert_eq!(read_all(id, &store), Err(expected.clone()));
    // A lookup that reads the shard sees it too.
    let (inside, _) = first.first_key_value().unwrap();
    assert_eq!(
        tree::lookup(id, inside.as_str(), reader(&store)),
        Err(expected)
    );
}

#[test]
fn no_node_may_go_on_past_a_cut() {
    // The first entry of a shard moved to the end of the one before: that one goes on past
    // the cut that ended it.
    let (_, _, mut store, pointers) = two_levels();
    let mut first = shard_entries(&store, pointers[1].shard);
    let mut second = shard_entries(&store, pointers[2].shard);
    let cut = first.len() - 1;
    let (moved, entry) = second.pop_first().unwrap();
    first.insert(moved, entry);
    let mut tampered = pointers.clone();
    tampered[1] = put_shard(&mut store, first);
    tampered[2] = put_shard(&mut store, second);
    let id = put_root(&mut store, level(1), tampered.clone());
    assert_eq!(
        read_all(id, &store),
        Err(ReadError::Object {
            hash: tampered[1].shard.hash(),
            error: ObjectError::Shard(ShardError::EarlyCut { index: cut })
        })
    );
}

/// Whether the cut rule ends a node of these entries at its last one, and not before.
fn closed(entries: &BTreeMap<Name, Entry>) -> bool {
    let mut cutter = Cutter::new(MapKind::Tree, 0);
    let cuts: Vec<bool> = entries
        .iter()
        .map(|(name, entry)| {
            cutter
                .push(name.as_str().as_bytes(), tree::entry_size(name, entry))
                .unwrap()
        })
        .collect();
    cuts.last() == Some(&true) && cuts.iter().filter(|&&cut| cut).count() == 1
}

#[test]
fn a_shard_must_end_before_the_next_pointer() {
    // A shard whose last entry is a name of the next shard's range, chosen so that the
    // shard still ends at a cut: alone, it is a valid shard.
    let (_, _, mut store, pointers) = two_levels();
    let next_first = pointers[2].first.as_str();
    let mut entries = shard_entries(&store, pointers[1].shard);
    entries.pop_last();
    let late = (0u32..1_000_000)
        .map(|i| name(&format!("{next_first}{i}")))
        .find(|late| {
            let mut candidate = entries.clone();
            candidate.insert(late.clone(), file(0x22, 0));
            closed(&candidate)
        })
        .unwrap();
    entries.insert(late, file(0x22, 0));
    let (inside, _) = entries.first_key_value().unwrap();
    let inside = inside.clone();
    let mut tampered = pointers.clone();
    tampered[1] = put_shard(&mut store, entries);
    let id = put_root(&mut store, level(1), tampered.clone());
    let expected = ReadError::Layout {
        hash: tampered[1].shard.hash(),
        error: LayoutError::OutOfOrder,
    };
    assert_eq!(read_all(id, &store), Err(expected.clone()));
    // A lookup that reads the shard sees it too.
    assert_eq!(
        tree::lookup(id, inside.as_str(), reader(&store)),
        Err(expected)
    );
}

#[test]
fn a_shard_may_not_end_with_the_first_name_of_the_next() {
    // The last name of a shard, given again as the first entry of the next one. Each shard
    // is valid alone, each pointer says what its shard holds, and the root is valid: only
    // a shard read next to the pointer that follows it shows that the name comes twice.
    let (_, _, mut store, pointers) = two_levels();
    let (at, twice) = (1..pointers.len() - 2)
        .find_map(|at| {
            let (last, _) = shard_entries(&store, pointers[at].shard).pop_last()?;
            let mut next = shard_entries(&store, pointers[at + 1].shard);
            next.insert(last, file(0x22, 0));
            // The longer shard must still end at its only cut, and its new first name
            // must not end the root early.
            let mut tampered = pointers.clone();
            tampered[at + 1] = put_shard(&mut Store::new(), next.clone());
            let root = TreeRoot::Sharded {
                level: level(1),
                pointers: tampered,
            };
            let valid = closed(&next) && TreeRoot::from_bytes(&root.to_bytes()).is_ok();
            valid.then_some((at, next))
        })
        .unwrap();
    let mut tampered = pointers.clone();
    tampered[at + 1] = put_shard(&mut store, twice);
    let id = put_root(&mut store, level(1), tampered.clone());
    assert_eq!(
        read_all(id, &store),
        Err(ReadError::Layout {
            hash: tampered[at].shard.hash(),
            error: LayoutError::OutOfOrder
        })
    );
    assert!(tree::check_layout(id, reader(&store)).is_err());
}

#[test]
fn a_sharded_tree_must_be_too_large_to_be_flat() {
    // Two shards, each valid, the first closed, and pointers that carry their totals: but
    // their entries fit in the flat limit. The root alone shows it.
    let mut store = Store::new();
    let first = put_shard(&mut store, small_closed_shard());
    let second = put_shard(&mut store, BTreeMap::from([(name("z"), file(0x22, 0))]));
    let size = first.entries_size + second.entries_size;
    assert!(size <= MapKind::Tree.flat_limit() as u64);
    let id = put_root(&mut store, level(1), vec![first, second]);
    let refused = ObjectError::Shard(ShardError::TooSmall { size });
    assert_eq!(
        TreeRoot::from_bytes(&store[&id.hash()]),
        Err(refused.clone())
    );
    let error = Err(ReadError::Object {
        hash: id.hash(),
        error: refused,
    });
    assert_eq!(read_all(id, &store), error);
    assert_eq!(
        tree::check_layout(id, reader(&store)),
        error.clone().map(|_| ())
    );
    // A lookup refuses it too, having read the root only.
    let mut reads = 0;
    let found = tree::lookup(id, "z", |hash| {
        reads += 1;
        store.get(&hash).cloned()
    });
    assert_eq!(found, error.map(|_: Tree| None));
    assert_eq!(reads, 1);
}

#[test]
fn a_sharded_root_must_carry_more_than_the_flat_limit_of_entries() {
    // Two pointers, valid in all else. The root alone is refused when the sizes they carry
    // sum to the flat limit of trees or less, and decodes when they sum to more.
    let root = |sizes: [u64; 2]| {
        let root = TreeRoot::Sharded {
            level: level(1),
            pointers: vec![
                pointer("a", 0x33, (1, 0, 5), 1, sizes[0]),
                pointer("b", 0x34, (1, 0, 5), 1, sizes[1]),
            ],
        };
        TreeRoot::from_bytes(&root.to_bytes())
    };
    let flat = MapKind::Tree.flat_limit() as u64;
    for sizes in [[flat - 43, 43], [0, flat], [43, 43], [0, 0]] {
        let size = sizes[0] + sizes[1];
        assert_eq!(
            root(sizes),
            Err(ObjectError::Shard(ShardError::TooSmall { size })),
            "{sizes:?}"
        );
    }
    // Past the flat limit, a root may carry no more than the limit that bounds one object.
    // The sum saturates: sizes that would wrap around to less than the flat limit pass it.
    for sizes in [
        [flat - 42, 43],
        [flat + 1, 0],
        [LIMIT as u64 - 43, 43],
        [u64::MAX, flat],
        [u64::MAX; 2],
    ] {
        assert!(root(sizes).is_ok(), "{sizes:?}");
    }
}

#[test]
fn missing_and_damaged_objects_are_refused() {
    let (_, id, store, pointers) = two_levels();
    let mut missing = store.clone();
    missing.remove(&pointers[2].shard.hash());
    assert_eq!(
        read_all(id, &missing),
        Err(ReadError::Missing(pointers[2].shard.hash()))
    );
    let mut damaged = store.clone();
    damaged.get_mut(&pointers[2].shard.hash()).unwrap()[10] ^= 1;
    assert_eq!(
        read_all(id, &damaged),
        Err(ReadError::WrongHash(pointers[2].shard.hash()))
    );
    assert_eq!(
        read_all(TreeId::of(b"nothing"), &store),
        Err(ReadError::Missing(TreeId::of(b"nothing").hash()))
    );
}

// The builder against the rule as its definition reads.

/// The nodes of one level, as ranges of positions, cut by the rule written out from its
/// definition, with the constants of trees spelled out: no `Cutter`, and the boundary hash
/// computed with `blake3` itself.
fn cuts_by_definition(level: u8, items: &[(Vec<u8>, usize)]) -> Vec<Range<usize>> {
    let mut nodes = Vec::new();
    let (mut start, mut size, mut count) = (0, 0, 0);
    for (i, (key, item_size)) in items.iter().enumerate() {
        size += item_size;
        count += 1;
        let mut hasher = blake3::Hasher::new_derive_key("urd v1 shard boundary");
        hasher.update(&[level]);
        hasher.update(key);
        let hash = u64::from_le_bytes(hasher.finalize().as_bytes()[..8].try_into().unwrap());
        // Target 2,048, minimum 512, largest item 340.
        let threshold = (u64::MAX / 2_048) * (key.len() as u64 + 40);
        let forced = size > 65_472 - 340;
        let natural = size >= 512 && (level == 0 || count >= 2) && hash < threshold;
        if forced || natural {
            nodes.push(start..i + 1);
            (start, size, count) = (i + 1, 0, 0);
        }
    }
    if start < items.len() {
        nodes.push(start..items.len());
    }
    nodes
}

/// Builds `tree` level by level, from the definition, and returns its id and objects.
fn build_by_definition(tree: &Tree) -> (TreeId, Store) {
    let mut store = Store::new();
    let entries: Vec<(Name, Entry)> = tree.entries.clone().into_iter().collect();
    let items: Vec<_> = entries
        .iter()
        .map(|(name, entry)| {
            (
                name.as_str().as_bytes().to_vec(),
                tree::entry_size(name, entry),
            )
        })
        .collect();
    // Flat within the flat limit of 2,048 bytes, or when level 0 is one node.
    let leaves = cuts_by_definition(0, &items);
    if entries_size(tree) <= 2_048 || leaves.len() <= 1 {
        let bytes = TreeRoot::Flat(tree.clone()).to_bytes();
        return (
            TreeId::from_hash(put(&mut store, ObjectType::Tree, bytes)),
            store,
        );
    }
    let mut pointers: Vec<TreePointer> = leaves
        .into_iter()
        .map(|range| put_shard(&mut store, entries[range].iter().cloned().collect()))
        .collect();
    for number in 1..=u8::MAX {
        let items: Vec<_> = pointers
            .iter()
            .map(|pointer| (pointer.first.as_str().as_bytes().to_vec(), pointer.size()))
            .collect();
        let nodes = cuts_by_definition(number, &items);
        if nodes.len() == 1 {
            return (put_root(&mut store, level(number), pointers), store);
        }
        pointers = nodes
            .into_iter()
            .map(|range| {
                let node = pointers[range].to_vec();
                let mut rollup = Rollup::default();
                for pointer in &node {
                    rollup.files += pointer.rollup.files;
                    rollup.dirs += pointer.rollup.dirs;
                    rollup.bytes += pointer.rollup.bytes;
                }
                let count = node.iter().map(|pointer| pointer.count).sum();
                let entries_size = node.iter().map(|pointer| pointer.entries_size).sum();
                let first = node[0].first.clone();
                let shard = TreeShard::Pointers {
                    level: level(number),
                    pointers: node,
                };
                let hash = put(&mut store, ObjectType::TreeShard, shard.to_bytes());
                TreePointer {
                    first,
                    shard: TreeShardId::from_hash(hash),
                    rollup,
                    count,
                    entries_size,
                }
            })
            .collect();
    }
    panic!("more than 255 levels");
}

/// A directory of `n` files with names of 250 bytes, to make trees deep with few entries.
fn long_names(n: u32) -> Tree {
    let tail = "x".repeat(244);
    Tree {
        entries: (0..n)
            .map(|i| (name(&format!("{i:06}{tail}")), nth_entry(i)))
            .collect(),
    }
}

#[test]
fn the_builder_gives_the_layout_of_the_definition() {
    let one_node = Tree {
        entries: (0..124).map(small_entry).collect(),
    };
    for (tree, levels) in [
        (generated(48), 1),
        (one_node, 1),
        (generated(100), 2),
        (generated(20_000), 3),
        (long_names(5_000), 6),
    ] {
        let (id, objects) = build(&tree);
        let (expected_id, expected) = build_by_definition(&tree);
        assert_eq!(id, expected_id);
        assert_eq!(store_of(&objects), expected);
        assert_eq!(depth(&expected, expected_id), levels);
    }
}

// The layout is part of the format.

/// The number of levels of a stored tree: 1 when flat.
fn depth(store: &Store, id: TreeId) -> u8 {
    TreeRoot::from_bytes(&store[&id.hash()]).unwrap().level() + 1
}

#[test]
fn the_layout_of_a_generated_directory_is_frozen() {
    // 20,000 files, 908,610 bytes: 360 shards of entries, 7 shards of pointers above them,
    // and a root over those.
    let tree = generated(20_000);
    let (id, objects) = build(&tree);
    let store = store_of(&objects);
    // If one of these changes, the rule or an encoding changed: a format break.
    assert_eq!(
        id.to_string(),
        "55d4aa924d0b7a127bb1141f3eb27653dcdbf5d2b20b9a5f56129e310c17058d"
    );
    assert_eq!(objects.len(), 368);
    assert_eq!(depth(&store, id), 3);
    let (_, pointers) = sharded_root(&store, id);
    assert_eq!(pointers.len(), 7);
    assert_eq!(read_all(id, &store).unwrap(), tree);
}

#[test]
fn the_layout_of_a_small_sharded_directory_is_frozen() {
    // 100 files take 4,166 bytes, past the flat limit, and their names make two cuts before
    // the last: three shards under a root. A shard ends at the first name, once it holds 512
    // bytes, for which `boundary_hash(0, name) < ⌊(2⁶⁴ − 1) / 2,048⌋ × (len(name) + 40)`;
    // the last ends with the directory. The three pointers hold less than 512 bytes, so the
    // level above is one node: the root.
    let tree = generated(100);
    let (id, objects) = build(&tree);
    let store = store_of(&objects);
    assert_eq!(entries_size(&tree), 4_166);
    assert_eq!(depth(&store, id), 2);
    let (_, pointers) = sharded_root(&store, id);
    let shards: Vec<(String, String, u64, u64)> = pointers
        .iter()
        .map(|pointer| {
            let entries = shard_entries(&store, pointer.shard);
            assert_eq!(pointer.count, entries.len() as u64);
            (
                pointer.first.to_string(),
                // The name the shard ends at.
                entries.keys().next_back().unwrap().to_string(),
                pointer.count,
                pointer.entries_size,
            )
        })
        .collect();
    let expected = [
        ("f0", "f45", 41, 1_698),
        ("f46", "f7", 27, 1_128),
        ("f70", "f99", 32, 1_340),
    ];
    assert_eq!(
        shards,
        expected.map(|(first, last, count, size)| (first.to_owned(), last.to_owned(), count, size))
    );
    // The objects, in the order the builder gives them: the shards, then the root.
    let made: Vec<String> = objects
        .iter()
        .map(|object| object.hash.to_string())
        .collect();
    assert_eq!(
        made,
        [
            "80c77a18f332041c566ab549e2bfec1d19e10295a222f9b37c260b819a826e76",
            "2b0c3de4ec5c22e8fe47adc17660694f7c0db2356a0e209a4c24e7ceda464751",
            "ca68524baf20738d89b8fb48fd3f54c88a85315485d992c94972b88ef33a7403",
            "6cdc7d2daf7333afd47ccad841b659796eedc95644dc36515d2ca9607d84dfed",
        ]
    );
    assert_eq!(
        id.to_string(),
        "6cdc7d2daf7333afd47ccad841b659796eedc95644dc36515d2ca9607d84dfed"
    );
    assert_eq!(read_all(id, &store).unwrap(), tree);
}

// Directories that keep the ids they had before trees were cut small: the flat ones, of up to
// 2 KiB of entries, and larger ones whose names make no cut before the last. Their ids were
// made by the code before the change.

/// 46 entries of 43 bytes and one of 70: exactly the flat limit of trees, 2,048 bytes.
fn two_kib() -> Tree {
    let mut entries: BTreeMap<Name, Entry> = (0..46).map(small_entry).collect();
    // A name of 31 bytes: 39 bytes more in its entry.
    entries.insert(name(&format!("e9999{}", "x".repeat(26))), file(0x22, 0));
    Tree { entries }
}

#[test]
fn directories_of_two_kib_or_less_keep_their_ids() {
    for (tree, size, kept) in [
        (
            generated(48),
            1_982,
            "c500d41111ef3e7021ffa50111e868b13fc2fab1c8c5ac870d3930054fa41066",
        ),
        (
            two_kib(),
            2_048,
            "b66f1274f31938f8f4bb565780f9c9c9349c9a48792b08e39902adae994a542d",
        ),
    ] {
        assert_eq!(entries_size(&tree), size);
        let (id, objects) = build(&tree);
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0].bytes, TreeRoot::Flat(tree.clone()).to_bytes());
        assert_eq!(id.to_string(), kept);
    }
}

#[test]
fn a_directory_past_two_kib_whose_names_make_no_cut_keeps_its_id() {
    // 124 entries of 43 bytes, 5,332 bytes: the first cut of these names falls at the last,
    // so the rule makes one node of them, and the directory is flat.
    let tree = Tree {
        entries: (0..124).map(small_entry).collect(),
    };
    assert_eq!(entries_size(&tree), 5_332);
    let (id, objects) = build(&tree);
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].bytes, TreeRoot::Flat(tree.clone()).to_bytes());
    assert_eq!(
        id.to_string(),
        "a4d22dbe9bd8cb47461d897cfe47e7e08c5bbe8d42029243a208139b3da1434f"
    );
}
