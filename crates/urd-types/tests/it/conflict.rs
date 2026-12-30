//! Specification of conflicts as data: the conflict object, the file change of a changeset
//! that names one, and the entry of a tree that names one. Frozen bytes, what the canonical
//! check refuses, the bounds of the decoder, and what readers that predate them do.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::collections::BTreeMap;

use urd_types::changeset::{
    Changeset, FileChange, FileChangeList, FileChanges, FileKind, Person, Timestamp,
};
use urd_types::conflict::{self, Conflict};
use urd_types::id::{ChangesetId, ConflictId, ContentId};
use urd_types::object::{Object, ObjectError, ObjectType};
use urd_types::path::{Name, RepoPath};
use urd_types::tree::{Entry, File, Rollup, Tree, TreeRoot};
use urd_types::{Domain, Hash};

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

fn file(byte: u8, size: u64, kind: FileKind) -> File {
    File {
        content: ContentId::from_hash(Hash::from_bytes([byte; 32])),
        size,
        kind,
    }
}

#[allow(
    clippy::unnecessary_wraps,
    reason = "a base or a side is an option, which this fills"
)]
fn regular(byte: u8, size: u64) -> Option<File> {
    Some(file(byte, size, FileKind::Regular))
}

fn conflict_id(byte: u8) -> ConflictId {
    ConflictId::from_hash(Hash::from_bytes([byte; 32]))
}

fn path(s: &str) -> RepoPath {
    RepoPath::new(s).unwrap()
}

/// Checks both directions: `conflict` encodes to `bytes`, and `bytes` decode to it.
fn check(conflict: &Conflict, bytes: &str) {
    let bytes = hex(bytes);
    assert_eq!(conflict.to_bytes(), bytes, "encoding of {conflict:#?}");
    assert_eq!(Conflict::from_bytes(&bytes).unwrap(), *conflict);
    assert_eq!(conflict.id(), ConflictId::of(&bytes));
    assert_eq!(conflict.id().hash(), ObjectType::Conflict.hash(&bytes));
}

fn rejects(bytes: &str) -> ObjectError {
    Conflict::from_bytes(&hex(bytes)).unwrap_err()
}

const BASE: &str = "a3 00 5820 {11*32} 01 03 02 00";
const OURS: &str = "a3 00 5820 {22*32} 01 04 02 00";
const THEIRS: &str = "a3 00 5820 {33*32} 01 05 02 00";

// The object.

#[test]
fn the_type_of_a_conflict_is_frozen() {
    assert_eq!(Conflict::TYPE, ObjectType::Conflict);
    assert_eq!(ObjectType::Conflict.tag(), 0x12);
    assert_eq!(ObjectType::from_tag(0x12), Some(ObjectType::Conflict));
    assert_eq!(ObjectType::Conflict.domain(), Domain::Conflict);
    assert!(ObjectType::Conflict.has_envelope());
    assert_eq!(Domain::Conflict.context(), Some("urd v1 conflict"));
    assert_eq!(
        Hash::of(Domain::Conflict, b"").to_string(),
        "032513c2522d031d38e560b480edf429a5d5884c0ec31bee44d865138a17ec0a"
    );
    assert_eq!(
        Hash::of(Domain::Conflict, b"abc").to_string(),
        "2aea5729743b62325325d2c4521b1197f0090de83e72ac937854c055080da29a"
    );
}

#[test]
fn a_file_both_sides_changed() {
    let conflict = Conflict::new(
        conflict::Kind::BothChanged,
        regular(0x11, 3),
        regular(0x22, 4),
        Some(file(0x33, 5, FileKind::Executable)),
    );
    check(
        &conflict,
        &format!("12 01 a3 00 {BASE} 01 82 {OURS} a3 00 5820 {{33*32}} 01 05 02 01 02 00"),
    );
    assert_eq!(conflict.base, regular(0x11, 3));
    assert_eq!(conflict.ours(), regular(0x22, 4));
    assert_eq!(conflict.theirs(), Some(file(0x33, 5, FileKind::Executable)));
    assert_eq!(conflict.sides.len(), conflict::SIDES);
}

#[test]
fn a_file_one_side_removed() {
    // A side that holds nothing is the empty map, as a deletion is in a changeset.
    let conflict = Conflict::new(
        conflict::Kind::ChangedAndRemoved,
        regular(0x11, 3),
        None,
        regular(0x33, 5),
    );
    check(
        &conflict,
        &format!("12 01 a3 00 {BASE} 01 82 a0 {THEIRS} 02 02"),
    );
    let theirs_removed = Conflict::new(
        conflict::Kind::ChangedAndRemoved,
        regular(0x11, 3),
        regular(0x22, 4),
        None,
    );
    check(
        &theirs_removed,
        &format!("12 01 a3 00 {BASE} 01 82 {OURS} a0 02 02"),
    );
}

#[test]
fn a_file_added_on_both_sides() {
    // No base: the field is omitted.
    let conflict = Conflict::new(
        conflict::Kind::AddedTwice,
        None,
        regular(0x22, 4),
        regular(0x33, 5),
    );
    check(&conflict, &format!("12 01 a2 01 82 {OURS} {THEIRS} 02 01"));
}

#[test]
fn every_kind_has_its_number() {
    let kinds = [
        (conflict::Kind::BothChanged, 0),
        (conflict::Kind::AddedTwice, 1),
        (conflict::Kind::ChangedAndRemoved, 2),
        (conflict::Kind::KindChanged, 3),
        (conflict::Kind::Binary, 4),
        (conflict::Kind::TooLarge, 5),
        (conflict::Kind::TimeLimit, 6),
        (conflict::Kind::NeedsCommand, 7),
    ];
    for (kind, number) in kinds {
        assert_eq!(kind.code(), number, "{kind:?}");
        assert_eq!(conflict::Kind::from_code(number), Some(kind));
    }
    assert_eq!(conflict::Kind::from_code(8), None);
    // The kinds that hold of any file both sides changed, with or without a base.
    for kind in [
        conflict::Kind::KindChanged,
        conflict::Kind::Binary,
        conflict::Kind::TooLarge,
        conflict::Kind::TimeLimit,
        conflict::Kind::NeedsCommand,
    ] {
        let number = kind.code();
        check(
            &Conflict::new(kind, regular(0x11, 3), regular(0x22, 4), regular(0x33, 5)),
            &format!("12 01 a3 00 {BASE} 01 82 {OURS} {THEIRS} 02 {number:02x}"),
        );
        check(
            &Conflict::new(kind, None, regular(0x22, 4), regular(0x33, 5)),
            &format!("12 01 a2 01 82 {OURS} {THEIRS} 02 {number:02x}"),
        );
    }
}

#[test]
fn rejects_what_is_not_the_one_form_of_a_conflict() {
    let malformed = |bytes: String| {
        let error = rejects(&bytes);
        assert!(
            matches!(error, ObjectError::Malformed(_)),
            "{bytes}: {error:?}"
        );
    };
    // Not two sides.
    malformed(format!("12 01 a3 00 {BASE} 01 81 {OURS} 02 00"));
    malformed(format!(
        "12 01 a3 00 {BASE} 01 83 {OURS} {THEIRS} {OURS} 02 00"
    ));
    // No side holds a file; both sides hold the same; a side holds the base.
    malformed(format!("12 01 a3 00 {BASE} 01 82 a0 a0 02 02"));
    malformed(format!("12 01 a3 00 {BASE} 01 82 {OURS} {OURS} 02 00"));
    malformed(format!("12 01 a3 00 {BASE} 01 82 {BASE} {THEIRS} 02 00"));
    // A kind that the sides contradict: both changed without a base, added twice with one,
    // changed and removed with both sides or no base, another with a side removed.
    malformed(format!("12 01 a2 01 82 {OURS} {THEIRS} 02 00"));
    malformed(format!("12 01 a3 00 {BASE} 01 82 {OURS} {THEIRS} 02 01"));
    malformed(format!("12 01 a3 00 {BASE} 01 82 {OURS} {THEIRS} 02 02"));
    malformed(format!("12 01 a2 01 82 a0 {THEIRS} 02 02"));
    malformed(format!("12 01 a3 00 {BASE} 01 82 a0 {THEIRS} 02 04"));
    // An unknown kind, an unknown file kind, a side that is no map.
    malformed(format!("12 01 a3 00 {BASE} 01 82 {OURS} {THEIRS} 02 08"));
    malformed(format!(
        "12 01 a3 00 {BASE} 01 82 {OURS} a3 00 5820 {{33*32}} 01 05 02 03 02 00"
    ));
    malformed(format!("12 01 a3 00 {BASE} 01 82 {OURS} 80 02 00"));

    // A base that holds nothing is omitted, not written empty.
    assert_eq!(
        rejects(&format!("12 01 a3 00 a0 01 82 {OURS} {THEIRS} 02 01")),
        ObjectError::NotCanonical
    );
    // A side written with a field it doesn't have.
    assert_eq!(
        rejects(&format!(
            "12 01 a3 00 {BASE} 01 82 {OURS} a4 00 5820 {{33*32}} 01 05 02 00 03 00 02 00"
        )),
        ObjectError::UnknownField {
            what: "conflict side",
            key: 3
        }
    );
    // Fields out of order, missing, or unknown.
    assert!(matches!(
        rejects(&format!("12 01 a3 01 82 {OURS} {THEIRS} 00 {BASE} 02 00")),
        ObjectError::Cbor(_)
    ));
    assert_eq!(
        rejects(&format!("12 01 a2 00 {BASE} 01 82 {OURS} {THEIRS}")),
        ObjectError::MissingField {
            what: "conflict",
            key: 2
        }
    );
    assert_eq!(
        rejects(&format!(
            "12 01 a4 00 {BASE} 01 82 {OURS} {THEIRS} 02 00 03 00"
        )),
        ObjectError::UnknownField {
            what: "conflict",
            key: 3
        }
    );
    // Another type's tag, another version.
    assert_eq!(
        rejects("10 01 a0"),
        ObjectError::WrongType {
            expected: ObjectType::Conflict,
            found: 0x10
        }
    );
    assert_eq!(rejects("12 02 a0"), ObjectError::UnknownVersion(2));
}

#[test]
fn the_decoder_refuses_more_bytes_than_a_conflict_takes() {
    // The longest conflict: a base and two sides of the largest sizes.
    let large = Some(file(0x11, u64::MAX, FileKind::Symlink));
    let longest = Conflict::new(
        conflict::Kind::NeedsCommand,
        large,
        Some(file(0x22, u64::MAX - 1, FileKind::Symlink)),
        Some(file(0x33, u64::MAX - 2, FileKind::Symlink)),
    );
    let bytes = longest.to_bytes();
    assert!(bytes.len() <= conflict::MAX_LEN, "{}", bytes.len());
    assert_eq!(Conflict::from_bytes(&bytes).unwrap(), longest);
    // Anything longer is refused before it is decoded, however it pads.
    let mut padded = vec![0x12, 0x01, 0x5a];
    padded.extend(u32::try_from(conflict::MAX_LEN).unwrap().to_be_bytes());
    padded.resize(conflict::MAX_LEN + 1, 0);
    assert_eq!(
        Conflict::from_bytes(&padded),
        Err(ObjectError::Malformed("conflict length"))
    );
}

// In a changeset.

fn minimal() -> Changeset {
    Changeset::new(
        Person {
            name: "A".to_owned(),
            email: "a@x".to_owned(),
        },
        Timestamp {
            millis: 0,
            offset_minutes: 0,
        },
    )
}

/// The minimal changeset, with room for its file changes.
const CHANGED: &str = "10 01 a3  01 a2 00 6141 01 63614078  02 82 00 00";

#[test]
fn a_changeset_names_a_conflict_by_its_id() {
    let mut changeset = minimal();
    changeset.file_changes = FileChanges::Inline(BTreeMap::from([(
        path("a"),
        FileChange::Conflict {
            conflict: conflict_id(0x44),
        },
    )]));
    let bytes = hex(&format!("{CHANGED} 06 81 82 6161 a1 04 5820 {{44*32}}"));
    assert_eq!(changeset.to_bytes(), bytes);
    assert_eq!(Changeset::from_bytes(&bytes).unwrap(), changeset);

    // The same change, in a node of a long list, read by the decoder that reads straight
    // from the bytes.
    let node = hex("11 01 a1 00 81 82 6161 a1 04 5820 {44*32}");
    let list = FileChangeList::from_bytes(&node).unwrap();
    assert_eq!(list.to_bytes(), node);
}

#[test]
fn a_conflict_change_holds_its_id_alone() {
    let with = |change: &str| hex(&format!("{CHANGED} 06 81 82 6161 {change}"));
    for change in [
        // With a file's fields.
        "a4 00 5820 {22*32} 01 05 02 00 04 5820 {44*32}",
        "a2 01 05 04 5820 {44*32}",
        // An id of another length.
        "a1 04 581f {44*31}",
    ] {
        let error = Changeset::from_bytes(&with(change)).unwrap_err();
        assert!(
            matches!(
                error,
                ObjectError::Malformed(_) | ObjectError::MissingField { .. }
            ),
            "{change}: {error:?}"
        );
        let node = hex(&format!("11 01 a1 00 81 82 6161 {change}"));
        assert!(FileChangeList::from_bytes(&node).is_err(), "{change}");
    }
}

#[test]
fn a_conflicted_path_is_changed_not_deleted() {
    // Only a deleted path can contain changes.
    let mut changeset = minimal();
    changeset.file_changes = FileChanges::Inline(BTreeMap::from([
        (
            path("a"),
            FileChange::Conflict {
                conflict: conflict_id(0x44),
            },
        ),
        (
            path("a/b"),
            FileChange::Change {
                content: ContentId::from_hash(Hash::from_bytes([0x22; 32])),
                size: 1,
                kind: FileKind::Regular,
                copy_from: None,
            },
        ),
    ]));
    assert!(changeset.validate().is_err());
}

#[test]
fn the_patch_id_covers_a_conflict() {
    let with = |change: FileChange| {
        let mut changeset = minimal();
        changeset.file_changes = FileChanges::Inline(BTreeMap::from([(path("a"), change)]));
        changeset.patch_id(|_| None).unwrap()
    };
    let one = with(FileChange::Conflict {
        conflict: conflict_id(0x44),
    });
    let other = with(FileChange::Conflict {
        conflict: conflict_id(0x45),
    });
    let resolved = with(FileChange::Change {
        content: ContentId::from_hash(Hash::from_bytes([0x44; 32])),
        size: 1,
        kind: FileKind::Regular,
        copy_from: None,
    });
    assert_ne!(one, other);
    assert_ne!(one, resolved);
    // A rebase keeps it, as it keeps any change's.
    let mut rebased = minimal();
    rebased.parents = vec![ChangesetId::from_hash(Hash::from_bytes([9; 32]))];
    rebased.file_changes = FileChanges::Inline(BTreeMap::from([(
        path("a"),
        FileChange::Conflict {
            conflict: conflict_id(0x44),
        },
    )]));
    assert_eq!(rebased.patch_id(|_| None).unwrap(), one);
}

// In a tree.

fn name(s: &str) -> Name {
    Name::new(s).unwrap()
}

#[test]
fn a_tree_names_a_conflict_by_its_id() {
    let tree = Tree {
        entries: BTreeMap::from([
            (
                name("a"),
                Entry::File {
                    content: ContentId::from_hash(Hash::from_bytes([0x22; 32])),
                    size: 5,
                    kind: FileKind::Regular,
                },
            ),
            (
                name("c"),
                Entry::Conflict {
                    conflict: conflict_id(0x44),
                },
            ),
        ]),
    };
    let bytes = hex("20 01 a1 00 82  84 6161 00 5820 {22*32} 05  83 6163 05 5820 {44*32}");
    let root = TreeRoot::Flat(tree.clone());
    assert_eq!(root.to_bytes(), bytes);
    assert_eq!(TreeRoot::from_bytes(&bytes).unwrap(), root);
    // A conflict counts as a file, of no bytes: what it holds is in its sides.
    assert_eq!(
        tree.rollup(),
        Rollup {
            files: 2,
            dirs: 0,
            bytes: 5
        }
    );
    assert_eq!(
        urd_types::tree::entry_size(
            &name("c"),
            &Entry::Conflict {
                conflict: conflict_id(0x44)
            }
        ),
        hex("83 6163 05 5820 {44*32}").len()
    );
}

#[test]
fn rejects_a_conflict_entry_of_another_shape() {
    for entry in [
        "84 6163 05 5820 {44*32} 00", // with a size
        "82 6163 05",                 // without an id
        "83 6163 05 581f {44*31}",    // an id of 31 bytes
        "83 6163 00 5820 {44*32}",    // a file without its size
    ] {
        let bytes = hex(&format!("20 01 a1 00 81 {entry}"));
        assert!(
            matches!(TreeRoot::from_bytes(&bytes), Err(ObjectError::Malformed(_))),
            "{entry}: {:?}",
            TreeRoot::from_bytes(&bytes)
        );
    }
}

// What readers that predate conflicts do with them: a reader refuses what it doesn't know,
// rather than skip it, so these are the answers such a reader gave to the new kinds, as
// this reader gives them to the kinds after them.

#[test]
fn readers_refuse_the_kinds_they_do_not_know() {
    // The next entry type of a tree.
    let bytes = hex("20 01 a1 00 81 83 6163 06 5820 {44*32}");
    assert!(matches!(
        TreeRoot::from_bytes(&bytes),
        Err(ObjectError::Malformed(_))
    ));
    // The next field of a file change.
    let bytes = hex(&format!("{CHANGED} 06 81 82 6161 a1 05 5820 {{44*32}}"));
    assert!(Changeset::from_bytes(&bytes).is_err());
    let node = hex("11 01 a1 00 81 82 6161 a1 05 5820 {44*32}");
    assert!(FileChangeList::from_bytes(&node).is_err());
    // The next tag.
    assert_eq!(ObjectType::from_tag(0x13), None);
}
