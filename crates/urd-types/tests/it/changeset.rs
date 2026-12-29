//! Specification of `urd_types::changeset`: the encoding of changesets, the rules they obey,
//! and what their identifiers cover.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::collections::BTreeMap;

use urd_types::Hash;
use urd_types::cbor::DecodeError;
use urd_types::changeset::{
    Changeset, ChangesetError, FileChange, FileKind, Person, Provenance, Signature,
    SignatureScheme, Timestamp,
};
use urd_types::id::{ChangeId, ChangesetId, ContentId, PatchId};
use urd_types::object::{Object, ObjectError, ObjectType};
use urd_types::path::{PathError, RepoPath};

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

fn path(s: &str) -> RepoPath {
    RepoPath::new(s).unwrap()
}

fn person(name: &str, email: &str) -> Person {
    Person {
        name: name.to_owned(),
        email: email.to_owned(),
    }
}

fn content(byte: u8) -> ContentId {
    ContentId::from_hash(Hash::from_bytes([byte; 32]))
}

fn parent(byte: u8) -> ChangesetId {
    ChangesetId::from_hash(Hash::from_bytes([byte; 32]))
}

fn file(byte: u8, size: u64) -> FileChange {
    FileChange::Change {
        content: content(byte),
        size,
        kind: FileKind::Regular,
        copy_from: None,
    }
}

/// Author "A <a@x>" at the epoch, nothing else.
fn minimal() -> Changeset {
    Changeset::new(
        person("A", "a@x"),
        Timestamp {
            millis: 0,
            offset_minutes: 0,
        },
    )
}

const MINIMAL: &str = "10 01 a2  01 a2 00 6141 01 63614078  02 82 00 00";

fn with_changes(changes: &[(&str, FileChange)]) -> Changeset {
    let mut cs = minimal();
    let changes: BTreeMap<_, _> = changes.iter().map(|(p, c)| (path(p), c.clone())).collect();
    cs.file_changes = changes.into();
    cs
}

/// Checks both directions: `cs` encodes to `bytes`, and `bytes` decode to `cs`.
fn check(cs: &Changeset, bytes: &str) {
    let bytes = hex(bytes);
    assert_eq!(cs.to_bytes(), bytes, "encoding of {cs:#?}");
    assert_eq!(Changeset::from_bytes(&bytes).unwrap(), *cs);
    assert_eq!(cs.id(), ChangesetId::of(&bytes));
}

fn rejects(bytes: &str) -> ObjectError {
    Changeset::from_bytes(&hex(bytes)).unwrap_err()
}

// Encoding.

#[test]
fn minimal_changeset() {
    check(&minimal(), MINIMAL);
    assert_eq!(Changeset::TYPE, ObjectType::Changeset);
}

#[test]
fn common_changeset() {
    let mut cs = with_changes(&[("a", file(0x22, 5)), ("b", FileChange::Delete)]);
    cs.parents = vec![parent(0x11)];
    cs.message = "m".to_owned();
    cs.snapshot = true;
    check(
        &cs,
        "10 01 a6
           00 81 5820 {11*32}
           01 a2 00 6141 01 63614078
           02 82 00 00
           05 616d
           06 82
              82 6161 a3 00 5820 {22*32} 01 05 02 00
              82 6162 a0
           09 f5",
    );
}

#[test]
fn every_field() {
    let mut cs = minimal();
    cs.parents = vec![parent(0x11), parent(0x12)];
    cs.committer = Some(person("S", ""));
    cs.commit_time = Some(Timestamp {
        millis: 1000,
        offset_minutes: 120,
    });
    cs.file_changes = BTreeMap::from([
        (
            path("x"),
            FileChange::Change {
                content: content(0x22),
                size: 0,
                kind: FileKind::Executable,
                copy_from: Some((path("y"), parent(0x12))),
            },
        ),
        (
            path("y/z"),
            FileChange::Change {
                content: content(0x23),
                size: 24,
                kind: FileKind::Symlink,
                copy_from: None,
            },
        ),
    ])
    .into();
    cs.change_id = Some(ChangeId::from_bytes([0x07; 16]));
    cs.provenance = Some(Provenance {
        agent: "c".to_owned(),
        model: Some("m".to_owned()),
        session: None,
        on_behalf_of: Some(person("H", "h@x")),
        transcript: Some(content(0x44)),
        extra: BTreeMap::from([("k".to_owned(), vec![0x01])]),
    });
    cs.extra = BTreeMap::from([("import.git".to_owned(), vec![0xab])]);
    cs.signature = Some(Signature {
        scheme: SignatureScheme::SshSig,
        bytes: vec![0x01, 0x02],
    });
    check(
        &cs,
        "10 01 aa
           00 82 5820 {11*32} 5820 {12*32}
           01 a2 00 6141 01 63614078
           02 82 00 00
           03 a1 00 6153
           04 82 1903e8 1878
           06 82
              82 6178 a4 00 5820 {22*32} 01 00 02 01 03 82 6179 5820 {12*32}
              82 63792f7a a3 00 5820 {23*32} 01 1818 02 02
           07 50 {07*16}
           08 a5 00 6163 01 616d 03 a2 00 6148 01 63684078 04 5820 {44*32}
                 05 81 82 616b 4101
           0a 81 82 6a696d706f72742e676974 41ab
           0b a2 00 00 01 420102",
    );
}

#[test]
fn timestamps_cover_the_signed_ranges() {
    let mut cs = minimal();
    cs.author_time = Timestamp {
        millis: -1,
        offset_minutes: -60,
    };
    check(&cs, "10 01 a2 01 a2 00 6141 01 63614078 02 82 20 383b");

    for (millis, offset_minutes) in [(i64::MIN, i16::MIN), (i64::MAX, i16::MAX)] {
        cs.author_time = Timestamp {
            millis,
            offset_minutes,
        };
        assert_eq!(Changeset::from_bytes(&cs.to_bytes()).unwrap(), cs);
    }
}

#[test]
fn optional_text_keeps_an_explicit_empty_string() {
    // `None` is omitted, `Some("")` is not: they are different values.
    let mut cs = minimal();
    cs.provenance = Some(Provenance {
        agent: "c".to_owned(),
        model: Some(String::new()),
        session: None,
        on_behalf_of: None,
        transcript: None,
        extra: BTreeMap::new(),
    });
    check(
        &cs,
        &format!("10 01 a3 {} 08 a2 00 6163 01 60", &MINIMAL[8..]),
    );
}

// Decoding: what must be rejected.

#[test]
fn rejects_bad_envelopes() {
    assert_eq!(rejects(""), ObjectError::Truncated);
    assert_eq!(rejects("10"), ObjectError::Truncated);
    assert_eq!(
        rejects("20 01 a0"),
        ObjectError::WrongType {
            expected: ObjectType::Changeset,
            found: 0x20
        }
    );
    assert_eq!(
        rejects(&format!("10 02 {}", &MINIMAL[6..])),
        ObjectError::UnknownVersion(2)
    );
    assert_eq!(
        rejects("10 01 a2 01"),
        ObjectError::Cbor(DecodeError::UnexpectedEnd)
    );
}

#[test]
fn rejects_fields_that_should_have_been_omitted() {
    let body = "01 a2 00 6141 01 63614078 02 82 00 00";
    for extra in [
        "00 80", // no parents
        "05 60", // empty message
        "06 80", // no file changes
        "09 f4", // snapshot: false
        "0a 80", // no extra
    ] {
        let (key, value) = extra.split_once(' ').unwrap();
        let bytes = if key == "00" {
            format!("10 01 a3 {extra} {body}")
        } else {
            format!("10 01 a3 {body} {key} {value}")
        };
        assert_eq!(rejects(&bytes), ObjectError::NotCanonical, "{extra}");
    }
    // An empty email inside a person.
    assert_eq!(
        rejects("10 01 a2 01 a2 00 6141 01 60 02 82 00 00"),
        ObjectError::NotCanonical
    );
}

#[test]
fn rejects_unsorted_or_duplicated_entries() {
    let changes = |entries: &str| format!("10 01 a3 {} 06 {entries}", &MINIMAL[8..]);
    // Unsorted.
    assert_eq!(
        rejects(&changes("82 82 6162 a0 82 6161 a0")),
        ObjectError::NotCanonical
    );
    // Duplicated.
    assert_eq!(
        rejects(&changes("82 82 6161 a0 82 6161 a0")),
        ObjectError::NotCanonical
    );
    // Sorted bytewise ("a.b" < "a/b"), but paths sort component by component.
    assert_eq!(
        rejects(&changes("82 82 63612e62 a0 82 63612f62 a0")),
        ObjectError::NotCanonical
    );
    // Extra keys: unsorted.
    assert_eq!(
        rejects(&format!(
            "10 01 a3 {} 0a 82 82 6162 40 82 6161 40",
            &MINIMAL[8..]
        )),
        ObjectError::NotCanonical
    );
}

#[test]
fn rejects_unknown_and_missing_fields() {
    assert_eq!(
        rejects(&format!("10 01 a3 {} 0d 00", &MINIMAL[8..])),
        ObjectError::UnknownField {
            what: "changeset",
            key: 13
        }
    );
    assert_eq!(
        rejects("10 01 a1 02 82 00 00"),
        ObjectError::MissingField {
            what: "changeset",
            key: 1
        }
    );
    // Omitted is not missing: a person written without an email has the empty email.
    let mut no_email = minimal();
    no_email.author.email.clear();
    check(&no_email, "10 01 a2 01 a1 00 6141 02 82 00 00");
    assert_eq!(
        rejects("10 01 a2 01 a2 00 6141 07 00 02 82 00 00"),
        ObjectError::UnknownField {
            what: "person",
            key: 7
        }
    );
}

#[test]
fn rejects_values_of_the_wrong_shape() {
    for bytes in [
        "10 01 80",                                                       // not a map
        "10 01 a2 01 6141 02 82 00 00",                                   // author is text
        "10 01 a2 01 a2 00 6141 01 63614078 02 81 00", // timestamp of one element
        "10 01 a2 01 a2 00 6141 01 63614078 02 82 00 198000", // offset > i16::MAX
        "10 01 a2 01 a2 00 6141 01 63614078 02 82 3b8000000000000000 00", // millis < i64::MIN
    ] {
        assert!(
            matches!(rejects(bytes), ObjectError::Malformed(_)),
            "{bytes}: {:?}",
            rejects(bytes)
        );
    }
    // A parent of 31 bytes.
    let short_parent = format!("10 01 a3 00 81 581f {{11*31}} {}", &MINIMAL[8..]);
    assert!(matches!(rejects(&short_parent), ObjectError::Malformed(_)));
    // A file change of an unknown kind.
    let bad_kind = format!(
        "10 01 a3 {} 06 81 82 6161 a3 00 5820 {{22*32}} 01 05 02 03",
        &MINIMAL[8..]
    );
    assert!(matches!(rejects(&bad_kind), ObjectError::Malformed(_)));
}

#[test]
fn rejects_invalid_paths() {
    assert_eq!(
        rejects(&format!(
            "10 01 a3 {} 06 81 82 64612f2f62 a0",
            &MINIMAL[8..]
        )),
        ObjectError::Path(PathError::EmptyName { position: 2 })
    );
}

// The rules of a valid changeset.

#[test]
fn parents_are_distinct() {
    let mut cs = minimal();
    cs.parents = vec![parent(1), parent(2), parent(1)];
    assert_eq!(
        cs.validate(),
        Err(ChangesetError::DuplicateParent(parent(1)))
    );
    assert_eq!(
        Changeset::from_bytes(&cs.to_bytes()),
        Err(ObjectError::Changeset(ChangesetError::DuplicateParent(
            parent(1)
        )))
    );
}

#[test]
fn copies_come_from_a_parent() {
    let mut cs = with_changes(&[(
        "b",
        FileChange::Change {
            content: content(1),
            size: 1,
            kind: FileKind::Regular,
            copy_from: Some((path("a"), parent(9))),
        },
    )]);
    cs.parents = vec![parent(1)];
    let error = ChangesetError::CopyFromNotParent { path: path("b") };
    assert_eq!(cs.validate(), Err(error.clone()));
    assert_eq!(
        Changeset::from_bytes(&cs.to_bytes()),
        Err(ObjectError::Changeset(error))
    );

    cs.parents.push(parent(9));
    assert_eq!(cs.validate(), Ok(()));
}

#[test]
fn changed_paths_are_not_nested_unless_the_outer_one_is_deleted() {
    let conflict = |p: &str, d: &str| ChangesetError::PathConflict {
        path: path(p),
        descendant: path(d),
    };
    let delete = || FileChange::Delete;

    for (changes, expected) in [
        (
            vec![("a", file(1, 1)), ("a/b", file(2, 1))],
            Err(conflict("a", "a/b")),
        ),
        (
            vec![("a", file(1, 1)), ("a/b/c", delete())],
            Err(conflict("a", "a/b/c")),
        ),
        // A file replaced by a directory.
        (vec![("a", delete()), ("a/b", file(2, 1))], Ok(())),
        (vec![("a", delete()), ("a/b", delete())], Ok(())),
        (
            vec![("a", delete()), ("a/b", file(2, 1)), ("a/b/c", file(3, 1))],
            Err(conflict("a/b", "a/b/c")),
        ),
        // Not nested: "ab" and "a.b" are siblings of "a".
        (
            vec![("a", file(1, 1)), ("a.b", file(2, 1)), ("ab/c", file(3, 1))],
            Ok(()),
        ),
    ] {
        let cs = with_changes(&changes);
        assert_eq!(cs.validate(), expected, "{changes:?}");
        if let Err(error) = expected {
            assert_eq!(
                Changeset::from_bytes(&cs.to_bytes()),
                Err(ObjectError::Changeset(error))
            );
        }
    }
}

// Identity.

/// An edit to a changeset.
type Edit = Box<dyn Fn(&mut Changeset)>;

#[test]
fn every_field_is_part_of_the_id() {
    let base = minimal();
    let edits: Vec<Edit> = vec![
        Box::new(|cs| cs.parents.push(parent(1))),
        Box::new(|cs| cs.author.email.push('!')),
        Box::new(|cs| cs.author_time.offset_minutes = 1),
        Box::new(|cs| cs.committer = Some(person("S", "s@x"))),
        Box::new(|cs| {
            cs.commit_time = Some(Timestamp {
                millis: 0,
                offset_minutes: 0,
            });
        }),
        Box::new(|cs| cs.message.push('m')),
        Box::new(|cs| {
            cs.file_changes = BTreeMap::from([(path("f"), FileChange::Delete)]).into();
        }),
        Box::new(|cs| cs.change_id = Some(ChangeId::from_bytes([0; 16]))),
        Box::new(|cs| {
            cs.provenance = Some(Provenance {
                agent: "a".to_owned(),
                model: None,
                session: None,
                on_behalf_of: None,
                transcript: None,
                extra: BTreeMap::new(),
            });
        }),
        Box::new(|cs| cs.snapshot = true),
        Box::new(|cs| {
            cs.extra.insert("k".to_owned(), vec![]);
        }),
        Box::new(|cs| {
            cs.signature = Some(Signature {
                scheme: SignatureScheme::SshSig,
                bytes: vec![],
            });
        }),
    ];
    for (i, edit) in edits.iter().enumerate() {
        let mut cs = base.clone();
        edit(&mut cs);
        assert_ne!(cs.id(), base.id(), "edit {i}");
    }
}

#[test]
fn signing_bytes_are_the_encoding_without_the_signature() {
    let mut cs = with_changes(&[("a", file(1, 1))]);
    let unsigned = cs.to_bytes();
    assert_eq!(cs.signing_bytes(), unsigned);
    cs.signature = Some(Signature {
        scheme: SignatureScheme::SshSig,
        bytes: vec![1, 2, 3],
    });
    assert_eq!(cs.signing_bytes(), unsigned);
    assert_ne!(cs.to_bytes(), unsigned);
}

#[test]
fn the_patch_id_covers_only_the_file_changes() {
    let cs = with_changes(&[("a", file(0x22, 5)), ("b", FileChange::Delete)]);
    assert_eq!(
        cs.patch_id(|_| None),
        Ok(PatchId::of(&hex(
            "82 82 6161 a3 00 5820 {22*32} 01 05 02 00 82 6162 a0"
        )))
    );
    assert_eq!(minimal().patch_id(|_| None), Ok(PatchId::of(&[0x80])));

    // Rebased, reworded, re-signed: same patch.
    let mut moved = cs.clone();
    moved.parents = vec![parent(3)];
    moved.message = "rebased".to_owned();
    moved.committer = Some(person("server", ""));
    moved.change_id = Some(ChangeId::from_bytes([1; 16]));
    moved.snapshot = true;
    assert_eq!(moved.patch_id(|_| None), cs.patch_id(|_| None));
    assert_ne!(moved.id(), cs.id());

    // Any change to the files: another patch.
    let edited = with_changes(&[("a", file(0x22, 6)), ("b", FileChange::Delete)]);
    assert_ne!(edited.patch_id(|_| None), cs.patch_id(|_| None));
}
