//! Specification of `urd_types::tree`: the encoding of trees and their rollups.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::collections::BTreeMap;

use urd_types::Hash;
use urd_types::changeset::FileKind;
use urd_types::id::{ContentId, TreeId};
use urd_types::object::{Object, ObjectError, ObjectType};
use urd_types::path::{Name, PathError};
use urd_types::tree::{Entry, Rollup, Tree, TreeRoot};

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

fn file(byte: u8, size: u64, kind: FileKind) -> Entry {
    Entry::File {
        content: ContentId::from_hash(Hash::from_bytes([byte; 32])),
        size,
        kind,
    }
}

fn dir(byte: u8, files: u64, dirs: u64, bytes: u64) -> Entry {
    Entry::Dir {
        tree: TreeId::from_hash(Hash::from_bytes([byte; 32])),
        rollup: Rollup { files, dirs, bytes },
    }
}

fn tree(entries: Vec<(&str, Entry)>) -> Tree {
    Tree {
        entries: entries
            .into_iter()
            .map(|(name, entry)| (Name::new(name).unwrap(), entry))
            .collect::<BTreeMap<_, _>>(),
    }
}

/// A small tree is one object, its root.
fn check(tree: &Tree, bytes: &str) {
    let bytes = hex(bytes);
    let root = TreeRoot::Flat(tree.clone());
    assert_eq!(root.to_bytes(), bytes, "encoding of {tree:#?}");
    assert_eq!(TreeRoot::from_bytes(&bytes).unwrap(), root);
    assert_eq!(tree.id(), TreeId::of(&bytes));
}

fn rejects(bytes: &str) -> ObjectError {
    TreeRoot::from_bytes(&hex(bytes)).unwrap_err()
}

#[test]
fn empty_tree() {
    check(&Tree::default(), "20 01 a0");
    assert_eq!(TreeRoot::TYPE, ObjectType::Tree);
    assert_eq!(Tree::default().rollup(), Rollup::default());
}

#[test]
fn every_kind_of_entry() {
    let t = tree(vec![
        ("l", file(0x25, 3, FileKind::Symlink)),
        ("e", file(0x24, 0, FileKind::Executable)),
        ("d", dir(0x33, 2, 0, 10)),
        ("a", file(0x22, 5, FileKind::Regular)),
    ]);
    check(
        &t,
        "20 01 a1 00 84
           84 6161 00 5820 {22*32} 05
           86 6164 03 5820 {33*32} 02 00 0a
           84 6165 01 5820 {24*32} 00
           84 616c 02 5820 {25*32} 03",
    );
}

#[test]
fn rollup_sums_the_entries_and_counts_directories() {
    let t = tree(vec![
        ("a", file(1, 5, FileKind::Regular)),
        ("d", dir(2, 2, 3, 10)),
        ("e", dir(3, 1, 0, 1)),
        ("l", file(4, 3, FileKind::Symlink)),
    ]);
    assert_eq!(
        t.rollup(),
        Rollup {
            files: 2 + 2 + 1,
            dirs: 2 + 3,
            bytes: 5 + 10 + 1 + 3
        }
    );
    assert_eq!(t.get("d"), Some(&dir(2, 2, 3, 10)));
    assert_eq!(t.get("x"), None);

    // Rollups saturate instead of overflowing: they come from untrusted objects.
    let huge = tree(vec![
        ("a", file(1, u64::MAX, FileKind::Regular)),
        ("b", dir(2, u64::MAX, u64::MAX, 1)),
    ]);
    assert_eq!(
        huge.rollup(),
        Rollup {
            files: u64::MAX,
            dirs: u64::MAX,
            bytes: u64::MAX
        }
    );
}

#[test]
fn rejects_unsorted_duplicated_or_empty_entries() {
    let a = "84 6161 00 5820 {22*32} 05";
    let b = "84 6162 00 5820 {22*32} 05";
    assert_eq!(
        rejects(&format!("20 01 a1 00 82 {b} {a}")),
        ObjectError::NotCanonical
    );
    assert_eq!(
        rejects(&format!("20 01 a1 00 82 {a} {a}")),
        ObjectError::NotCanonical
    );
    // Names sort bytewise: "B" (0x42) before "a" (0x61).
    let upper_b = "84 6142 00 5820 {22*32} 05";
    assert!(TreeRoot::from_bytes(&hex(&format!("20 01 a1 00 82 {upper_b} {a}"))).is_ok());
    assert_eq!(
        rejects(&format!("20 01 a1 00 82 {a} {upper_b}")),
        ObjectError::NotCanonical
    );
    // No entries is the empty tree, whose entries are omitted.
    assert_eq!(rejects("20 01 a1 00 80"), ObjectError::NotCanonical);
}

#[test]
fn rejects_invalid_names() {
    for (name, error) in [
        ("60", PathError::Empty),
        ("612e", PathError::DotName { position: 0 }),
        ("63612f62", PathError::Slash { position: 1 }),
    ] {
        assert_eq!(
            rejects(&format!("20 01 a1 00 81 84 {name} 00 5820 {{22*32}} 05")),
            ObjectError::Path(error),
            "{name}"
        );
    }
}

#[test]
fn rejects_malformed_entries() {
    for entry in [
        "84 6161 04 5820 {22*32} 05",    // unknown entry type
        "85 6161 00 5820 {22*32} 05 00", // file with an extra element
        "84 6161 03 5820 {33*32} 02",    // directory missing its rollup
        "84 6161 00 581f {22*31} 05",    // id of 31 bytes
        "84 6161 00 5820 {22*32} 20",    // negative size
        "a1 00 6161",                    // not an array
    ] {
        let bytes = format!("20 01 a1 00 81 {entry}");
        assert!(
            matches!(rejects(&bytes), ObjectError::Malformed(_)),
            "{entry}: {:?}",
            rejects(&bytes)
        );
    }
    assert_eq!(
        rejects("20 01 a1 02 80"),
        ObjectError::UnknownField {
            what: "tree",
            key: 2
        }
    );
    assert_eq!(
        rejects("10 01 a0"),
        ObjectError::WrongType {
            expected: ObjectType::Tree,
            found: 0x10
        }
    );
}

#[test]
fn trees_are_history_independent() {
    // However the entries were inserted, the same contents give the same id.
    let mut one = Tree::default();
    one.entries
        .insert(Name::new("b").unwrap(), file(2, 2, FileKind::Regular));
    one.entries
        .insert(Name::new("a").unwrap(), file(1, 1, FileKind::Regular));
    let mut two = Tree::default();
    two.entries
        .insert(Name::new("a").unwrap(), file(1, 1, FileKind::Regular));
    two.entries
        .insert(Name::new("b").unwrap(), file(2, 2, FileKind::Regular));
    assert_eq!(one.id(), two.id());

    let mut three = two.clone();
    three
        .entries
        .insert(Name::new("b").unwrap(), file(2, 2, FileKind::Executable));
    assert_ne!(three.id(), two.id());
}
