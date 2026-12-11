//! What the decoders of the nodes of sharded maps refuse, written out by hand: each object
//! below differs from one they accept by one thing.
//!
//! - a head not in its shortest form, at every place a node has heads;
//! - map keys out of order, or a key twice, in a node and in a file change;
//! - a name or a path twice, names or paths out of order;
//! - a node too large, a cut that comes before the last item, a root with too few pointers.
//! - a list inside an item with more elements than its shape, though what follows reads as
//!   the next item; an entry and a pointer in one node, in either order.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::collections::BTreeMap;

use urd_types::Hash;
use urd_types::cbor::DecodeError;
use urd_types::changeset::{self, FileChange, FileChangeList, FileKind};
use urd_types::id::{ContentId, TreeShardId};
use urd_types::object::{Object, ObjectError};
use urd_types::path::{Name, RepoPath};
use urd_types::shard::{Cutter, LIMIT, MapKind, ShardError};
use urd_types::tree::{self, Entry, Rollup, Tree, TreePointer, TreeRoot, TreeShard};

/// Parses a hex string, ignoring spaces. `{xx*n}` stands for the byte `xx` repeated `n` times.
fn hex(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for token in s.split_whitespace() {
        if let Some(rep) = token.strip_prefix('{').and_then(|t| t.strip_suffix('}')) {
            let (byte, count) = rep.split_once('*').unwrap();
            let byte = u8::from_str_radix(byte, 16).unwrap();
            out.extend(std::iter::repeat_n(byte, count.parse().unwrap()));
        } else {
            for i in (0..token.len()).step_by(2) {
                out.push(u8::from_str_radix(&token[i..i + 2], 16).unwrap());
            }
        }
    }
    out
}

fn root(bytes: &str) -> Result<TreeRoot, ObjectError> {
    TreeRoot::from_bytes(&hex(bytes))
}

fn shard(bytes: &str) -> Result<TreeShard, ObjectError> {
    TreeShard::from_bytes(&hex(bytes))
}

fn list(bytes: &str) -> Result<FileChangeList, ObjectError> {
    FileChangeList::from_bytes(&hex(bytes))
}

const NON_SHORTEST: ObjectError = ObjectError::Cbor(DecodeError::NonShortest);

// Heads not in their shortest form.

#[test]
fn a_tree_refuses_every_head_not_in_its_shortest_form() {
    // A file `a` of 5 bytes, and a directory `d`.
    let file = |head: &str, name: &str, id: &str, size: &str| {
        format!("{head} {name} 00 {id} {{22*32}} {size}")
    };
    let accepted = format!("20 01 a1 00 81 {}", file("84", "6161", "5820", "05"));
    assert!(root(&accepted).is_ok());
    for refused in [
        // The map, its key, the list.
        format!("20 01 b801 00 81 {}", file("84", "6161", "5820", "05")),
        format!("20 01 a1 1800 81 {}", file("84", "6161", "5820", "05")),
        format!("20 01 a1 00 9801 {}", file("84", "6161", "5820", "05")),
        // The entry, its name, its type, its id, its size.
        format!("20 01 a1 00 81 {}", file("9804", "6161", "5820", "05")),
        format!("20 01 a1 00 81 {}", file("84", "780161", "5820", "05")),
        "20 01 a1 00 81 84 6161 1800 5820 {22*32} 05".to_owned(),
        format!("20 01 a1 00 81 {}", file("84", "6161", "590020", "05")),
        format!("20 01 a1 00 81 {}", file("84", "6161", "5820", "1805")),
        format!("20 01 a1 00 81 {}", file("84", "6161", "5820", "190005")),
        format!(
            "20 01 a1 00 81 {}",
            file("84", "6161", "5820", "1a00000005")
        ),
        format!(
            "20 01 a1 00 81 {}",
            file("84", "6161", "5820", "1b0000000000000005")
        ),
        // A total of a directory.
        "20 01 a1 00 81 86 6164 03 5820 {33*32} 02 1800 0a".to_owned(),
    ] {
        assert_eq!(root(&refused).unwrap_err(), NON_SHORTEST, "{refused}");
    }
}

#[test]
fn a_shard_of_pointers_refuses_every_head_not_in_its_shortest_form() {
    let pointer =
        |count: &str, size: &str| format!("88 6161 04 5820 {{33*32}} 01 00 05 {count} {size}");
    assert!(shard(&format!("21 01 a2 00 81 {} 01 01", pointer("01", "182b"))).is_ok());
    for refused in [
        format!("21 01 a2 00 81 {} 01 1801", pointer("01", "182b")),
        format!("21 01 a2 00 81 {} 1801 01", pointer("01", "182b")),
        format!("21 01 a2 00 81 {} 01 01", pointer("1801", "182b")),
        format!("21 01 a2 00 81 {} 01 01", pointer("01", "19002b")),
    ] {
        assert_eq!(shard(&refused).unwrap_err(), NON_SHORTEST, "{refused}");
    }
}

#[test]
fn a_list_of_changes_refuses_every_head_not_in_its_shortest_form() {
    let change = |head: &str, size: &str, kind: &str| {
        format!("82 6161 {head} 00 5820 {{22*32}} 01 {size} 02 {kind}")
    };
    assert!(list(&format!("11 01 a1 00 81 {}", change("a3", "05", "00"))).is_ok());
    for refused in [
        format!("11 01 a1 00 81 {}", change("b803", "05", "00")),
        format!("11 01 a1 00 81 {}", change("a3", "1805", "00")),
        format!("11 01 a1 00 81 {}", change("a3", "05", "1800")),
        "11 01 a1 00 81 9802 6161 a0".to_owned(),
        "11 01 a1 00 81 82 780161 a0".to_owned(),
        "11 01 a1 00 81 82 6161 b800".to_owned(),
        // A copy's source.
        "11 01 a1 00 81 82 6161 a4 00 5820 {22*32} 01 05 02 00 03 9802 6162 5820 {01*32}"
            .to_owned(),
    ] {
        assert_eq!(list(&refused).unwrap_err(), NON_SHORTEST, "{refused}");
    }
    let pointer = "84 6161 5820 {33*32} 1801 182b";
    assert_eq!(
        list(&format!("11 01 a2 00 81 {pointer} 01 01")).unwrap_err(),
        NON_SHORTEST
    );
}

// Map keys.

#[test]
fn map_keys_out_of_order_or_twice_are_refused() {
    let entry = "84 6161 00 5820 {22*32} 05";
    let pointer = "88 6161 04 5820 {33*32} 01 00 05 01 182b";
    assert!(shard(&format!("21 01 a2 00 81 {pointer} 01 01")).is_ok());
    let order = ObjectError::Cbor(DecodeError::MapKeyOrder);
    assert_eq!(
        shard(&format!("21 01 a2 01 01 00 81 {pointer}")).unwrap_err(),
        order
    );
    assert_eq!(
        root(&format!("20 01 a2 00 81 {entry} 00 81 {entry}")).unwrap_err(),
        order
    );
    // In a file change: its size before its contents, and its kind twice.
    assert_eq!(
        list("11 01 a1 00 81 82 6161 a3 01 05 00 5820 {22*32} 02 00").unwrap_err(),
        order
    );
    assert_eq!(
        list("11 01 a1 00 81 82 6161 a4 00 5820 {22*32} 01 05 02 00 02 00").unwrap_err(),
        order
    );
    // A key that is not an unsigned integer.
    assert_eq!(
        root(&format!("20 01 a1 20 81 {entry}")).unwrap_err(),
        ObjectError::Cbor(DecodeError::MapKeyNotUnsigned)
    );
}

// Each element of an item.

#[test]
fn an_element_of_a_file_change_out_of_its_values_or_its_shape_is_refused() {
    // A file `a` of 5 bytes, of kind `kind`, maybe copied, and the change of `a/b`.
    let node = |change: &str| format!("11 01 a1 00 81 82 6161 {change}");
    let file = |kind: &str| format!("a3 00 5820 {{22*32}} 01 05 02 {kind}");
    let copied = |source: &str| format!("a4 00 5820 {{22*32}} 01 05 02 00 03 {source}");
    for accepted in [
        node(&file("00")),
        node(&file("01")),
        node(&file("02")),
        node("a0"),
        node(&copied("82 6162 5820 {01*32}")),
    ] {
        assert!(list(&accepted).is_ok(), "{accepted}");
    }
    for refused in [
        // Kinds past the three there are.
        node(&file("03")),
        node(&file("17")),
        node(&file("1818")),
        node(&file("1bffffffffffffffff")),
        node(&file("20")),
        // A field missing, a field no change has, a field of the wrong type.
        node("a2 00 5820 {22*32} 01 05"),
        node("a2 01 05 02 00"),
        node("a4 00 5820 {22*32} 01 05 02 00 04 00"),
        node("a3 00 5820 {22*32} 01 6135 02 00"),
        node("a3 00 581f {22*31} 01 05 02 00"),
        node("a3 00 5821 {22*33} 01 05 02 00"),
        // A copy's source of the wrong shape, or with no valid path.
        node(&copied("81 6162")),
        node(&copied("83 6162 5820 {01*32} 00")),
        node(&copied("82 6162 581f {01*31}")),
        node(&copied("82 60 5820 {01*32}")),
        node(&copied("82 622e2e 5820 {01*32}")),
        // A change that is no map, and an item of three elements.
        node("80"),
        "11 01 a1 00 81 83 6161 a0 00".to_owned(),
    ] {
        assert!(list(&refused).is_err(), "{refused}");
    }
}

#[test]
fn an_element_of_a_tree_entry_out_of_its_values_or_its_shape_is_refused() {
    let entry = |code: &str, rest: &str| format!("20 01 a1 00 81 84 6161 {code} {rest}");
    assert!(root(&entry("00", "5820 {22*32} 05")).is_ok());
    for refused in [
        // Types past the four of entries, and the pointer's at level 0.
        entry("05", "5820 {22*32} 05"),
        entry("17", "5820 {22*32} 05"),
        entry("04", "5820 {22*32} 05"),
        // A size or an id of the wrong type.
        entry("00", "5820 {22*32} 6135"),
        entry("00", "4135 05"),
        entry("00", "5820 {22*32} 3b0000000000000000"),
    ] {
        assert!(root(&refused).is_err(), "{refused}");
    }
    // A directory, then one with each total of the wrong type.
    let dir = |totals: &str| format!("20 01 a1 00 81 86 6164 03 5820 {{33*32}} {totals}");
    assert!(root(&dir("02 00 0a")).is_ok());
    for totals in ["20 00 0a", "02 f5 0a", "02 00 80"] {
        assert!(root(&dir(totals)).is_err(), "{totals}");
    }
}

// Names and paths.

#[test]
fn a_name_twice_or_names_out_of_order_are_refused() {
    let entry = |name: &str| format!("84 {name} 00 5820 {{22*32}} 05");
    let pointer = |name: &str| format!("88 {name} 04 5820 {{33*32}} 01 00 05 01 182b");
    let (a, b) = ("6161", "6162");
    assert!(root(&format!("20 01 a1 00 82 {} {}", entry(a), entry(b))).is_ok());
    assert!(
        shard(&format!(
            "21 01 a2 00 82 {} {} 01 01",
            pointer(a),
            pointer(b)
        ))
        .is_ok()
    );
    for (first, second) in [(a, a), (b, a)] {
        assert_eq!(
            root(&format!(
                "20 01 a1 00 82 {} {}",
                entry(first),
                entry(second)
            ))
            .unwrap_err(),
            ObjectError::NotCanonical
        );
        assert_eq!(
            shard(&format!(
                "21 01 a1 00 82 {} {}",
                entry(first),
                entry(second)
            ))
            .unwrap_err(),
            ObjectError::NotCanonical
        );
        assert_eq!(
            shard(&format!(
                "21 01 a2 00 82 {} {} 01 01",
                pointer(first),
                pointer(second)
            ))
            .unwrap_err(),
            ObjectError::NotCanonical
        );
    }
}

#[test]
fn a_path_twice_or_paths_out_of_order_are_refused() {
    let change = |path: &str| format!("82 {path} a0");
    // `a/b` comes before `a.b`, though not as text.
    let (a_slash_b, a_dot_b) = ("63612f62", "63612e62");
    assert!(
        list(&format!(
            "11 01 a1 00 82 {} {}",
            change(a_slash_b),
            change(a_dot_b)
        ))
        .is_ok()
    );
    for (first, second) in [(a_dot_b, a_slash_b), (a_dot_b, a_dot_b)] {
        assert_eq!(
            list(&format!(
                "11 01 a1 00 82 {} {}",
                change(first),
                change(second)
            ))
            .unwrap_err(),
            ObjectError::NotCanonical
        );
    }
}

// The rules of one node.

fn file(i: u32) -> Entry {
    Entry::File {
        content: ContentId::of(&i.to_le_bytes()),
        size: u64::from(i),
        kind: FileKind::Regular,
    }
}

fn name(i: u32) -> Name {
    Name::new(format!("entry-{i:05}")).unwrap()
}

#[test]
fn a_node_too_large_is_refused() {
    // A flat tree of more than the limit of entries.
    let entries: BTreeMap<Name, Entry> = (0..1_500).map(|i| (name(i), file(i))).collect();
    let size: usize = entries
        .iter()
        .map(|(name, entry)| tree::entry_size(name, entry))
        .sum();
    assert!(size > LIMIT);
    let flat = TreeRoot::Flat(Tree { entries }).to_bytes();
    assert_eq!(
        TreeRoot::from_bytes(&flat),
        Err(ObjectError::Shard(ShardError::TooLarge { size }))
    );
    // The same as a shard: the cut rule ends it before, which is found first or not.
    let entries: BTreeMap<Name, Entry> = (0..1_500).map(|i| (name(i), file(i))).collect();
    assert!(TreeShard::from_bytes(&TreeShard::Entries(entries).to_bytes()).is_err());
    // A list of changes.
    let changes: BTreeMap<RepoPath, FileChange> = (0..1_200)
        .map(|i| {
            let path = RepoPath::new(format!("d/{}", name(i))).unwrap();
            (
                path,
                FileChange::Change {
                    content: ContentId::of(&i.to_le_bytes()),
                    size: 1,
                    kind: FileKind::Regular,
                    copy_from: None,
                },
            )
        })
        .collect();
    let size: usize = changes
        .iter()
        .map(|(path, change)| changeset::file_change_size(path, change))
        .sum();
    assert!(size > LIMIT);
    assert!(FileChangeList::from_bytes(&FileChangeList::Changes(changes).to_bytes()).is_err());
}

#[test]
fn a_cut_before_the_last_item_is_refused() {
    let mut cutter = Cutter::new(MapKind::Tree, 0);
    let mut entries = BTreeMap::new();
    let mut cut = None;
    for i in 0.. {
        let (name, entry) = (name(i), file(i));
        let ends = cutter
            .push(name.as_str().as_bytes(), tree::entry_size(&name, &entry))
            .unwrap();
        entries.insert(name, entry);
        if ends {
            cut = Some(entries.len() - 1);
            break;
        }
    }
    let closed = TreeShard::Entries(entries.clone());
    assert!(TreeShard::from_bytes(&closed.to_bytes()).is_ok());
    let n = u32::try_from(entries.len()).unwrap();
    entries.insert(name(n), file(n));
    assert_eq!(
        TreeShard::from_bytes(&TreeShard::Entries(entries).to_bytes()),
        Err(ObjectError::Shard(ShardError::EarlyCut {
            index: cut.unwrap()
        }))
    );
}

#[test]
fn a_root_with_too_few_pointers_is_refused() {
    let pointer = |first: &str| TreePointer {
        first: Name::new(first).unwrap(),
        shard: TreeShardId::from_hash(Hash::from_bytes([0x33; 32])),
        rollup: Rollup {
            files: 1,
            dirs: 0,
            bytes: 5,
        },
        count: 1,
        entries_size: 70_000,
    };
    let level = std::num::NonZeroU8::new(1).unwrap();
    let two = TreeRoot::Sharded {
        level,
        pointers: vec![pointer("a"), pointer("b")],
    };
    assert!(TreeRoot::from_bytes(&two.to_bytes()).is_ok());
    for pointers in [vec![pointer("a")], vec![]] {
        let root = TreeRoot::Sharded { level, pointers };
        assert_eq!(
            TreeRoot::from_bytes(&root.to_bytes()),
            Err(ObjectError::Shard(ShardError::TooFewPointers))
        );
    }
}

// What an item holds is read by its shape: what follows it is never taken for the next item.

#[test]
fn a_copy_source_of_three_elements_is_refused_though_the_third_reads_as_the_next_change() {
    // A change of `a`, copied from `c`, then the deletion of `b`.
    let change = "82 6161 a4 00 5820 {22*32} 01 05 02 00 03";
    let next = "82 6162 a0";
    assert!(
        list(&format!(
            "11 01 a1 00 82 {change} 82 6163 5820 {{01*32}} {next}"
        ))
        .is_ok()
    );
    // The source says it has three elements, and the deletion of `b` is its third: read as
    // its first two, the deletion would be read as the second change, and the bytes, which
    // are not even one CBOR value, would be a second encoding of the list above.
    let refused = format!("11 01 a1 00 82 {change} 83 6163 5820 {{01*32}} {next}");
    assert_eq!(
        list(&refused).unwrap_err(),
        ObjectError::Malformed("copy source")
    );
}

#[test]
fn an_entry_and_a_pointer_in_one_node_are_refused_in_either_order() {
    let entry = "84 6161 00 5820 {22*32} 05";
    let pointer = "88 6162 04 5820 {33*32} 01 00 05 01 182b";
    assert!(root(&format!("20 01 a1 00 81 {entry}")).is_ok());
    // An entry, then a pointer: at level 0, the pointer is refused, never left out.
    assert_eq!(
        root(&format!("20 01 a1 00 82 {entry} {pointer}")).unwrap_err(),
        ObjectError::Shard(ShardError::PointerAtLevelZero)
    );
    // A pointer, then an entry, at level 1: the entry is refused.
    let pointer = "88 6161 04 5820 {33*32} 01 00 05 01 182b";
    let entry = "84 6162 00 5820 {22*32} 05";
    assert_eq!(
        shard(&format!("21 01 a2 00 82 {pointer} {entry} 01 01")).unwrap_err(),
        ObjectError::Shard(ShardError::EntryAboveLevelZero)
    );
}
