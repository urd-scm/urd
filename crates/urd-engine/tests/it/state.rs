//! The names of workspaces, and the keys and bytes of the state, frozen: a change to any of
//! them is a change of format.

#![allow(clippy::unwrap_used, reason = "tests")]

use std::collections::BTreeMap;

use urd_engine::CopyProgress;
use urd_engine::state::{
    Cause, DIR_VALUE, FORMAT, FORMAT_KEY, INDEX_PREFIX, INDEX_VALUE, KNOWN_KEY, LOG_PREFIX,
    MAP_PREFIX, MAX_OWNER_LEN, Move, NAME_END, OWNER_PREFIX, REF_DIR_PREFIX, REF_LOG_PREFIX,
    REF_PREFIX, RefCause, RefMove, SOURCE_PREFIX, StateError, StateProblem, TAG_DIR_PREFIX,
    TAG_PREFIX, WORKSPACE_PREFIX, WorkspaceRecord, decode_declaration, decode_head, decode_mapped,
    decode_ref, decode_tag, decode_workspace, encode_declaration, encode_head, encode_mapped,
    encode_ref, encode_tag, encode_workspace, index_key, log_prefix, map_key, map_prefix,
    owner_key, owner_prefix, ref_dir_key, ref_key, ref_log_prefix, source_key, tag_dir_key,
    tag_key, workspace_key,
};
use urd_engine::state::{
    CopyJob, REGION_COPY_PREFIX, RecordedVersion, VersionsEntry, WITHDRAWN_PREFIX, region_copy_key,
    versions_prefix, withdrawn_key,
};
use urd_engine::state::{
    DropCause, DroppedWorkspace, decode_dropped, decode_expiry_key, decode_trash_key, dropped_key,
    encode_dropped, expiry_key, trash_key,
};
use urd_engine::{
    Annotation, InvalidWorkspaceName, Moves, RefName, RefRules, SourceId, SourceName, Tag, Tagger,
    VersionCause, WorkspaceName,
};
use urd_store::{BubbleId, RegionId};
use urd_types::Hash;
use urd_types::cbor;
use urd_types::changeset::{Person, Timestamp};
use urd_types::id::{ChangeId, ChangesetId, ContentId};

fn id(byte: u8) -> ChangesetId {
    ChangesetId::from_hash(Hash::from_bytes([byte; 32]))
}

/// The bytes of a CBOR byte string of 32 bytes `byte`.
fn id_bytes(byte: u8) -> Vec<u8> {
    [&[0x58, 0x20][..], &[byte; 32]].concat()
}

fn name(text: &str) -> Result<WorkspaceName, InvalidWorkspaceName> {
    WorkspaceName::new(text)
}

#[test]
fn a_name_is_lowercase_letters_digits_and_three_signs() {
    for good in ["default", "a", "0", "fix-42", "a.b_c-d", "9.", "z_"] {
        assert_eq!(name(good).unwrap().as_str(), good);
    }
    assert_eq!(name(""), Err(InvalidWorkspaceName::Empty));
    for start in ["-a", ".a", "_a", "-"] {
        assert_eq!(name(start), Err(InvalidWorkspaceName::Start), "{start}");
    }
    assert_eq!(name("A"), Err(InvalidWorkspaceName::Byte { position: 0 }));
    assert_eq!(name("aB"), Err(InvalidWorkspaceName::Byte { position: 1 }));
    assert_eq!(name("a/b"), Err(InvalidWorkspaceName::Byte { position: 1 }));
    assert_eq!(name("a b"), Err(InvalidWorkspaceName::Byte { position: 1 }));
    assert_eq!(
        name("ab\0"),
        Err(InvalidWorkspaceName::Byte { position: 2 })
    );
    // Not ASCII: its first byte is refused.
    assert_eq!(name("aé"), Err(InvalidWorkspaceName::Byte { position: 1 }));
    // Names that differ only by case would be one file on two systems out of three.
    assert_eq!(
        name("Default"),
        Err(InvalidWorkspaceName::Byte { position: 0 })
    );
}

#[test]
fn a_name_is_at_most_64_bytes_and_the_length_is_checked_first() {
    let longest = "a".repeat(64);
    assert_eq!(name(&longest).unwrap().as_str(), longest);
    assert_eq!(
        name(&"a".repeat(65)),
        Err(InvalidWorkspaceName::TooLong { len: 65 })
    );
    assert_eq!(
        name(&"-".repeat(65)),
        Err(InvalidWorkspaceName::TooLong { len: 65 })
    );
    assert_eq!(WorkspaceName::MAX_LEN, 64);
}

#[test]
fn the_default_workspace_and_text() {
    let default = WorkspaceName::default_workspace();
    assert_eq!(default.as_str(), "default");
    assert_eq!(default, "default".parse().unwrap());
    assert_eq!(default.to_string(), "default");
    assert_eq!(format!("{default:?}"), "WorkspaceName(\"default\")");
    assert_eq!(
        name("-a").unwrap_err().to_string(),
        "a workspace's name starts with a letter or a digit"
    );
}

#[test]
fn the_keys_are_frozen() {
    let fix = name("fix-42").unwrap();
    assert_eq!(FORMAT_KEY, b"engine/format");
    assert_eq!(KNOWN_KEY, b"engine/known");
    assert_eq!(FORMAT, b"1");
    assert_eq!(WORKSPACE_PREFIX, b"ws/");
    assert_eq!(LOG_PREFIX, b"wslog/");
    assert_eq!(INDEX_PREFIX, b"idx/cs/");
    assert_eq!(workspace_key(&fix), b"ws/fix-42");
    assert_eq!(log_prefix(&fix), b"wslog/fix-42/");
    assert_eq!(index_key(id(7)), [&b"idx/cs/"[..], &[7; 32]].concat());
    assert_eq!(INDEX_VALUE, b"");
    assert_eq!(OWNER_PREFIX, b"wsown/");
    assert_eq!(MAX_OWNER_LEN, 255);
    assert_eq!(owner_prefix("ada"), Some(b"wsown/\x03ada".to_vec()));
    assert_eq!(
        owner_key("ada", &fix),
        Some(b"wsown/\x03adafix-42".to_vec())
    );
    let longest = "a".repeat(255);
    assert_eq!(
        owner_prefix(&longest),
        Some([&b"wsown/\xff"[..], longest.as_bytes()].concat())
    );
    assert_eq!(owner_prefix(&"a".repeat(256)), None);
    assert_eq!(owner_key(&"a".repeat(256), &fix), None);
}

#[test]
fn the_workspaces_of_one_owner_never_hold_those_of_another() {
    // The length comes first, so no owner's prefix starts another's.
    let ada = owner_prefix("ada").unwrap();
    for other in ["adam", "ad", "ada.b", "ada "] {
        assert!(!owner_prefix(other).unwrap().starts_with(&ada), "{other}");
    }
}

#[test]
fn the_log_of_one_workspace_never_holds_the_entries_of_another() {
    // No name holds `/`, so no prefix of a log starts another.
    let a = log_prefix(&name("a").unwrap());
    for other in ["a.b", "ab", "a-", "a_"] {
        assert!(
            !log_prefix(&name(other).unwrap()).starts_with(&a),
            "{other}"
        );
    }
}

#[test]
fn the_bytes_of_a_workspace_are_frozen() {
    assert_eq!(encode_head(None), [0xa0]);
    assert_eq!(
        encode_head(Some(id(7))),
        [&[0xa1, 0x00][..], &id_bytes(7)].concat()
    );
    assert_eq!(decode_head(b"ws/a", &[0xa0]), Ok(None));
    assert_eq!(
        decode_head(b"ws/a", &encode_head(Some(id(7)))),
        Ok(Some(id(7)))
    );

    // A workspace made before owners were kept reads as one of no owner.
    assert_eq!(
        decode_workspace(b"ws/a", &[&[0xa1, 0x00][..], &id_bytes(7)].concat()),
        Ok(WorkspaceRecord {
            head: Some(id(7)),
            ..WorkspaceRecord::default()
        })
    );
    assert_eq!(
        decode_workspace(b"ws/a", &[0xa0]),
        Ok(WorkspaceRecord::default())
    );

    // 2026-01-01, 1_767_225_600_000 ms: 0x0000_019b_76da_a800.
    let time = [0x1b, 0x00, 0x00, 0x01, 0x9b, 0x76, 0xda, 0xa8, 0x00];
    let whole = WorkspaceRecord {
        head: Some(id(7)),
        owner: Some("ada".to_owned()),
        base: Some(id(1)),
        made: Some(1_767_225_600_000),
        moved: Some(-5),
        onto: None,
        bubble: None,
        expires: None,
    };
    let whole_bytes = [
        &[0xa5, 0x00][..],
        &id_bytes(7),
        &[0x01, 0x63, b'a', b'd', b'a', 0x02],
        &id_bytes(1),
        &[0x03],
        &time,
        // -5 is the negative integer 4.
        &[0x04, 0x24],
    ]
    .concat();
    assert_eq!(encode_workspace(&whole), whole_bytes);
    assert_eq!(decode_workspace(b"ws/a", &whole_bytes), Ok(whole.clone()));
    assert_eq!(decode_head(b"ws/a", &whole_bytes), Ok(Some(id(7))));

    // Made with no head, by an owner: {1: "b", 3: 0, 4: 0}.
    let empty = WorkspaceRecord {
        owner: Some("b".to_owned()),
        made: Some(0),
        moved: Some(0),
        ..WorkspaceRecord::default()
    };
    let empty_bytes = [0xa3, 0x01, 0x61, b'b', 0x03, 0x00, 0x04, 0x00];
    assert_eq!(encode_workspace(&empty), empty_bytes);
    assert_eq!(decode_workspace(b"ws/a", &empty_bytes), Ok(empty));
}

#[test]
fn the_bytes_of_a_bubble_and_an_expiry_are_frozen() {
    // {0: head, 6: 16 bytes, 7: 2026-01-01}.
    let time = [0x1b, 0x00, 0x00, 0x01, 0x9b, 0x76, 0xda, 0xa8, 0x00];
    let record = WorkspaceRecord {
        head: Some(id(7)),
        bubble: Some(BubbleId::from_bytes([0xb0; 16])),
        expires: Some(1_767_225_600_000),
        ..WorkspaceRecord::default()
    };
    let bytes = [
        &[0xa3, 0x00][..],
        &id_bytes(7),
        &[0x06, 0x50],
        &[0xb0; 16],
        &[0x07],
        &time,
    ]
    .concat();
    assert_eq!(encode_workspace(&record), bytes);
    assert_eq!(decode_workspace(b"ws/a", &bytes), Ok(record));
    // A bubble of another length is refused.
    let short = [&[0xa1, 0x06, 0x4f][..], &[0xb0; 15]].concat();
    assert!(decode_workspace(b"ws/a", &short).is_err());
}

#[test]
fn the_bytes_of_a_workspace_dropped_and_the_keys_of_the_trash_are_frozen() {
    let record = WorkspaceRecord {
        head: Some(id(7)),
        bubble: Some(BubbleId::from_bytes([0xb0; 16])),
        ..WorkspaceRecord::default()
    };
    let dropped = DroppedWorkspace {
        record: record.clone(),
        dropped: 5,
        cause: DropCause::Expired,
        removed: Some(9),
    };
    // {0: {0: head, 6: bubble}, 1: 5, 2: 1, 3: 9}.
    let bytes = [
        &[0xa4, 0x00, 0xa2, 0x00][..],
        &id_bytes(7),
        &[0x06, 0x50],
        &[0xb0; 16],
        &[0x01, 0x05, 0x02, 0x01, 0x03, 0x09],
    ]
    .concat();
    assert_eq!(encode_dropped(&dropped), bytes);
    assert_eq!(decode_dropped(b"wsdropped/a", &bytes), Ok(dropped));
    let deleted = DroppedWorkspace {
        record,
        dropped: 5,
        cause: DropCause::Deleted,
        removed: None,
    };
    let bytes = encode_dropped(&deleted);
    assert_eq!(&bytes[bytes.len() - 4..], [0x01, 0x05, 0x02, 0x00]);
    assert_eq!(decode_dropped(b"wsdropped/a", &bytes), Ok(deleted));

    let bubble = BubbleId::from_bytes([0xb0; 16]);
    let key = trash_key(0x0102, &bubble);
    assert_eq!(
        key,
        [&b"wstrash/"[..], &[0, 0, 0, 0, 0, 0, 1, 2], &[0xb0; 16]].concat()
    );
    assert_eq!(decode_trash_key(&key), Some((0x0102, bubble)));
    assert!(trash_key(1, &bubble) < trash_key(256, &bubble), "by time");
    let name = WorkspaceName::new("w").unwrap();
    let key = expiry_key(7, &name);
    assert_eq!(
        key,
        [&b"wsexpire/"[..], &[0, 0, 0, 0, 0, 0, 0, 7], b"w"].concat()
    );
    assert_eq!(decode_expiry_key(&key), Some((7, name.clone())));
    assert_eq!(dropped_key(&name), b"wsdropped/w");
}

#[test]
fn the_bytes_of_a_move_are_frozen() {
    // 2026-01-01, 1_767_225_600_000 ms: 0x0000_019b_76da_a800.
    let time = [0x1b, 0x00, 0x00, 0x01, 0x9b, 0x76, 0xda, 0xa8, 0x00];
    // The moves written before owners were kept: no one, no version before.
    let made = Move {
        before: None,
        after: None,
        millis: 1_767_225_600_000,
        cause: Cause::Made,
        by: None,
        previous: None,
    };
    let made_bytes = [&[0xa2, 0x02][..], &time, &[0x03, 0x00]].concat();
    assert_eq!(made.encode(), made_bytes);
    assert_eq!(Move::decode(b"k", &made_bytes), Ok(made));

    let first = Move {
        before: None,
        after: Some(id(2)),
        millis: 1_767_225_600_000,
        cause: Cause::Created,
        by: None,
        previous: None,
    };
    let first_bytes = [
        &[0xa3, 0x01][..],
        &id_bytes(2),
        &[0x02],
        &time,
        &[0x03, 0x01],
    ]
    .concat();
    assert_eq!(first.encode(), first_bytes);
    assert_eq!(Move::decode(b"k", &first_bytes), Ok(first));

    let next = Move {
        before: Some(id(1)),
        after: Some(id(2)),
        millis: -5,
        cause: Cause::Created,
        by: None,
        previous: None,
    };
    let next_bytes = [
        &[0xa4, 0x00][..],
        &id_bytes(1),
        &[0x01],
        &id_bytes(2),
        // -5 is the negative integer 4.
        &[0x02, 0x24, 0x03, 0x01],
    ]
    .concat();
    assert_eq!(next.encode(), next_bytes);
    assert_eq!(Move::decode(b"k", &next_bytes), Ok(next.clone()));

    for millis in [0, 1, i64::MAX, -1, i64::MIN] {
        let moved = Move {
            millis,
            ..next.clone()
        };
        assert_eq!(Move::decode(b"k", &moved.encode()), Ok(moved));
    }
}

#[test]
fn the_bytes_of_a_move_by_a_user_after_a_version_are_frozen() {
    let next = Move {
        before: Some(id(1)),
        after: Some(id(2)),
        millis: -5,
        cause: Cause::Created,
        by: None,
        previous: None,
    };

    // Made at a head, by a user.
    let made_at = Move {
        before: None,
        after: Some(id(2)),
        millis: 0,
        cause: Cause::Made,
        by: Some("ada".to_owned()),
        previous: None,
    };
    let made_at_bytes = [
        &[0xa4, 0x01][..],
        &id_bytes(2),
        &[0x02, 0x00, 0x03, 0x00, 0x04, 0x63, b'a', b'd', b'a'],
    ]
    .concat();
    assert_eq!(made_at.encode(), made_at_bytes);
    assert_eq!(Move::decode(b"k", &made_at_bytes), Ok(made_at));

    // Created by a user, after version 9.
    let created = Move {
        previous: Some(9),
        by: Some("b".to_owned()),
        ..next.clone()
    };
    let created_bytes = [
        &[0xa6, 0x00][..],
        &id_bytes(1),
        &[0x01],
        &id_bytes(2),
        &[0x02, 0x24, 0x03, 0x01, 0x04, 0x61, b'b', 0x05, 0x09],
    ]
    .concat();
    assert_eq!(created.encode(), created_bytes);
    assert_eq!(Move::decode(b"k", &created_bytes), Ok(created));

    // Put back to the head of version 3, after version 24, by no one.
    let restored = Move {
        before: Some(id(2)),
        after: Some(id(1)),
        millis: 0,
        cause: Cause::Restored { version: 3 },
        by: None,
        previous: Some(24),
    };
    let restored_bytes = [
        &[0xa6, 0x00][..],
        &id_bytes(2),
        &[0x01],
        &id_bytes(1),
        &[0x02, 0x00, 0x03, 0x02, 0x05, 0x18, 0x18, 0x06, 0x03],
    ]
    .concat();
    assert_eq!(restored.encode(), restored_bytes);
    assert_eq!(Move::decode(b"k", &restored_bytes), Ok(restored));

    // A restore to a version of no head.
    let emptied = Move {
        before: Some(id(2)),
        after: None,
        millis: 0,
        cause: Cause::Restored { version: 1 },
        by: None,
        previous: Some(2),
    };
    assert_eq!(Move::decode(b"k", &emptied.encode()), Ok(emptied));

    // Deleted.
    let deleted = Move {
        before: Some(id(2)),
        after: None,
        millis: 0,
        cause: Cause::Deleted,
        by: Some("ada".to_owned()),
        previous: Some(4),
    };
    let deleted_bytes = [
        &[0xa5, 0x00][..],
        &id_bytes(2),
        &[
            0x02, 0x00, 0x03, 0x03, 0x04, 0x63, b'a', b'd', b'a', 0x05, 0x04,
        ],
    ]
    .concat();
    assert_eq!(deleted.encode(), deleted_bytes);
    assert_eq!(Move::decode(b"k", &deleted_bytes), Ok(deleted));
}

#[test]
fn the_bytes_of_a_landed_move_are_frozen() {
    // The cause 4, with a head after.
    let landed = Move {
        before: Some(id(2)),
        after: Some(id(3)),
        millis: 0,
        cause: Cause::Landed,
        by: Some("ada".to_owned()),
        previous: Some(4),
    };
    let landed_bytes = [
        &[0xa6, 0x00][..],
        &id_bytes(2),
        &[0x01],
        &id_bytes(3),
        &[
            0x02, 0x00, 0x03, 0x04, 0x04, 0x63, b'a', b'd', b'a', 0x05, 0x04,
        ],
    ]
    .concat();
    assert_eq!(landed.encode(), landed_bytes);
    assert_eq!(Move::decode(b"k", &landed_bytes), Ok(landed));
}

#[test]
fn the_bytes_of_an_amended_and_an_undone_move_are_frozen() {
    // The cause 1 of a creation, and the cause 2 of a restore, each with 1 at key 7: an amend
    // and an undo. A version that reads no key 7 refuses them, as it refuses any key it
    // does not know.
    let amended = Move {
        before: Some(id(2)),
        after: Some(id(3)),
        millis: 0,
        cause: Cause::Amended,
        by: None,
        previous: Some(4),
    };
    let amended_bytes = [
        &[0xa6, 0x00][..],
        &id_bytes(2),
        &[0x01],
        &id_bytes(3),
        &[0x02, 0x00, 0x03, 0x01, 0x05, 0x04, 0x07, 0x01],
    ]
    .concat();
    assert_eq!(amended.encode(), amended_bytes);
    assert_eq!(Move::decode(b"k", &amended_bytes), Ok(amended));
    let undone = Move {
        before: Some(id(3)),
        after: Some(id(2)),
        millis: 0,
        cause: Cause::Undone { version: 4 },
        by: None,
        previous: Some(5),
    };
    let undone_bytes = [
        &[0xa7, 0x00][..],
        &id_bytes(3),
        &[0x01],
        &id_bytes(2),
        &[0x02, 0x00, 0x03, 0x02, 0x05, 0x05, 0x06, 0x04, 0x07, 0x01],
    ]
    .concat();
    assert_eq!(undone.encode(), undone_bytes);
    assert_eq!(Move::decode(b"k", &undone_bytes), Ok(undone));
}

#[test]
fn the_versions_of_a_change_are_kept_under_its_id_and_decode_strictly() {
    let change = ChangeId::from_bytes([7; 16]);
    assert_eq!(
        versions_prefix(change),
        [&b"changever/"[..], &[7; 16]].concat()
    );
    let entry = VersionsEntry {
        versions: vec![
            RecordedVersion {
                changeset: id(2),
                cause: VersionCause::Amend,
                from: id(1),
                by: Some("ada".to_owned()),
            },
            RecordedVersion {
                changeset: id(3),
                cause: VersionCause::Land,
                from: id(2),
                by: None,
            },
        ],
        millis: 5,
    };
    // {0: [{0: id 2, 1: 1, 2: id 1, 3: "ada"}, {0: id 3, 1: 3, 2: id 2}], 1: 5}
    let bytes = [
        &[0xa2, 0x00, 0x82, 0xa4, 0x00][..],
        &id_bytes(2),
        &[0x01, 0x01, 0x02],
        &id_bytes(1),
        &[0x03, 0x63, b'a', b'd', b'a', 0xa3, 0x00],
        &id_bytes(3),
        &[0x01, 0x03, 0x02],
        &id_bytes(2),
        &[0x01, 0x05],
    ]
    .concat();
    assert_eq!(entry.encode(), bytes);
    assert_eq!(VersionsEntry::decode(b"k", &bytes), Ok(entry));
    // No version; a cause no entry records (0, a commit; 4, unknown).
    assert_eq!(
        VersionsEntry::decode(b"k", &[0xa2, 0x00, 0x80, 0x01, 0x05]),
        Err(StateError {
            key: b"k".to_vec(),
            problem: StateProblem::NotCanonical
        })
    );
    for cause in [0x00, 0x04] {
        let bytes = [
            &[0xa2, 0x00, 0x81, 0xa3, 0x00][..],
            &id_bytes(2),
            &[0x01, cause, 0x02],
            &id_bytes(1),
            &[0x01, 0x05],
        ]
        .concat();
        assert_eq!(
            VersionsEntry::decode(b"k", &bytes),
            Err(StateError {
                key: b"k".to_vec(),
                problem: StateProblem::UnknownCause(u64::from(cause))
            })
        );
    }
}

fn wrong(key: &[u8], problem: StateProblem) -> Result<(), StateError> {
    Err(StateError {
        key: key.to_vec(),
        problem,
    })
}

fn head(bytes: &[u8]) -> Result<(), StateError> {
    decode_head(b"ws/a", bytes).map(drop)
}

fn moved(bytes: &[u8]) -> Result<(), StateError> {
    Move::decode(b"wslog/a/x", bytes).map(drop)
}

#[test]
fn a_workspace_decodes_strictly_and_names_its_key() {
    let key = b"ws/a";
    // Trailing bytes, a length not in its shortest form.
    for bytes in [&[0xa0, 0x00][..], &[0xb8, 0x00]] {
        let error = cbor::decode(bytes).unwrap_err();
        assert_eq!(head(bytes), wrong(key, StateProblem::Cbor(error)));
    }
    assert_eq!(head(&[0x80]), wrong(key, StateProblem::NotAMap));
    // {8: id}: unknown.
    let unknown = [&[0xa1, 0x08][..], &id_bytes(1)].concat();
    assert_eq!(head(&unknown), wrong(key, StateProblem::UnknownField(8)));
    // {0: id, 8: 0}: unknown after a known field.
    let after = [&[0xa2, 0x00][..], &id_bytes(1), &[0x08, 0x00]].concat();
    assert_eq!(head(&after), wrong(key, StateProblem::UnknownField(8)));
    // {6: id}: a bubble is 16 bytes.
    let bubble = [&[0xa1, 0x06][..], &id_bytes(1)].concat();
    assert_eq!(head(&bubble), wrong(key, StateProblem::Malformed(6)));
    // {1: 0}: an owner not a text; {2: "a"}: a base not an id; {3: "a"}, {4: 2^63}: times
    // not times.
    assert_eq!(
        head(&[0xa1, 0x01, 0x00]),
        wrong(key, StateProblem::Malformed(1))
    );
    assert_eq!(
        head(&[0xa1, 0x02, 0x61, b'a']),
        wrong(key, StateProblem::Malformed(2))
    );
    assert_eq!(
        head(&[0xa1, 0x03, 0x61, b'a']),
        wrong(key, StateProblem::Malformed(3))
    );
    let past = [&[0xa1, 0x04, 0x1b, 0x80][..], &[0; 7]].concat();
    assert_eq!(head(&past), wrong(key, StateProblem::Malformed(4)));
    // {0: 31 bytes}, {0: "a"}.
    let short = [&[0xa1, 0x00, 0x58, 0x1f][..], &[1; 31]].concat();
    assert_eq!(head(&short), wrong(key, StateProblem::Malformed(0)));
    assert_eq!(
        head(&[0xa1, 0x00, 0x61, b'a']),
        wrong(key, StateProblem::Malformed(0))
    );
    assert_eq!(
        decode_head(key, &[0xa1, 0x00, 0x61, b'a'])
            .unwrap_err()
            .to_string(),
        "the value of \"ws/a\" has a field 0 of the wrong type"
    );
}

#[test]
fn a_move_decodes_strictly_and_names_its_key() {
    let key = b"wslog/a/x";
    let time = [0x02, 0x00];
    // {3: 0}: no time.
    assert_eq!(
        moved(&[0xa1, 0x03, 0x00]),
        wrong(key, StateProblem::MissingField(2))
    );
    // {2: 0}: no cause.
    assert_eq!(
        moved(&[0xa1, 0x02, 0x00]),
        wrong(key, StateProblem::MissingField(3))
    );
    // {2: 0, 3: 6}: an unknown cause.
    assert_eq!(
        moved(&[0xa2, 0x02, 0x00, 0x03, 0x06]),
        wrong(key, StateProblem::UnknownCause(6))
    );
    // {2: 0, 3: 4}: a land with no head after.
    assert_eq!(
        moved(&[0xa2, 0x02, 0x00, 0x03, 0x04]),
        wrong(key, StateProblem::Inconsistent)
    );
    // {0: id, 2: 0, 3: 5}: the ref set, the head moved; {2: 0, 3: 5}: the ref set, no head.
    let retargeted = [&[0xa3, 0x00][..], &id_bytes(1), &[0x02, 0x00, 0x03, 0x05]].concat();
    assert_eq!(moved(&retargeted), wrong(key, StateProblem::Inconsistent));
    assert_eq!(moved(&[0xa2, 0x02, 0x00, 0x03, 0x05]), Ok(()));
    // {2: 0, 3: 0, 8: 0}: an unknown field.
    assert_eq!(
        moved(&[0xa3, 0x02, 0x00, 0x03, 0x00, 0x08, 0x00]),
        wrong(key, StateProblem::UnknownField(8))
    );
    // {2: 0, 3: 0, 7: 1}: a making that says how; {2: 0, 3: 1, 7: 2}: a creation that says
    // how in a way this version does not know; {2: 0, 3: 1, 7: 1}: an amend with no head
    // after; {2: 0, 3: 2, 6: 1, 7: 2}: a restore that says how in a way this version does
    // not know.
    for bytes in [
        &[0xa3, 0x02, 0x00, 0x03, 0x00, 0x07, 0x01][..],
        &[0xa3, 0x02, 0x00, 0x03, 0x01, 0x07, 0x02],
        &[0xa3, 0x02, 0x00, 0x03, 0x01, 0x07, 0x01],
        &[0xa4, 0x02, 0x00, 0x03, 0x02, 0x06, 0x01, 0x07, 0x02],
    ] {
        assert_eq!(moved(bytes), wrong(key, StateProblem::Inconsistent));
    }
    // {2: 0, 3: 0, 4: 0}: who moved it, not a text; {2: 0, 3: 1, 5: "a"}: a version before,
    // not one; {2: 0, 3: 2, 6: -1}: a version restored, not one.
    assert_eq!(
        moved(&[0xa3, 0x02, 0x00, 0x03, 0x00, 0x04, 0x00]),
        wrong(key, StateProblem::Malformed(4))
    );
    assert_eq!(
        moved(&[0xa3, 0x02, 0x00, 0x03, 0x00, 0x05, 0x61, b'a']),
        wrong(key, StateProblem::Malformed(5))
    );
    assert_eq!(
        moved(&[0xa3, 0x02, 0x00, 0x03, 0x02, 0x06, 0x20]),
        wrong(key, StateProblem::Malformed(6))
    );
    // A restore names the version it restored, and only a restore does.
    assert_eq!(
        moved(&[0xa2, 0x02, 0x00, 0x03, 0x02]),
        wrong(key, StateProblem::Inconsistent)
    );
    assert_eq!(
        moved(&[0xa3, 0x02, 0x00, 0x03, 0x00, 0x06, 0x01]),
        wrong(key, StateProblem::Inconsistent)
    );
    // A deletion leaves no head.
    let deleted_with_head = [&[0xa3, 0x01][..], &id_bytes(1), &time, &[0x03, 0x03]].concat();
    assert_eq!(
        moved(&deleted_with_head),
        wrong(key, StateProblem::Inconsistent)
    );
    // {2: 2^63, 3: 0}: past an i64; {2: "a", 3: 0}; {2: 0, 3: -1}.
    let past = [&[0xa2, 0x02, 0x1b, 0x80][..], &[0; 7], &[0x03, 0x00]].concat();
    assert_eq!(moved(&past), wrong(key, StateProblem::Malformed(2)));
    assert_eq!(
        moved(&[0xa2, 0x02, 0x61, b'a', 0x03, 0x00]),
        wrong(key, StateProblem::Malformed(2))
    );
    assert_eq!(
        moved(&[0xa2, 0x02, 0x00, 0x03, 0x20]),
        wrong(key, StateProblem::Malformed(3))
    );
    // A move that made the workspace has no head before; one of created changesets has one
    // after.
    let made_with_before = [&[0xa3, 0x00][..], &id_bytes(1), &time, &[0x03, 0x00]].concat();
    assert_eq!(
        moved(&made_with_before),
        wrong(key, StateProblem::Inconsistent)
    );
    assert_eq!(
        moved(&[0xa2, 0x02, 0x00, 0x03, 0x01]),
        wrong(key, StateProblem::Inconsistent)
    );
    assert_eq!(moved(&[0x01]), wrong(key, StateProblem::NotAMap));
}

fn ref_name(text: &str) -> RefName {
    RefName::new(text).unwrap()
}

#[test]
fn the_keys_of_refs_tags_and_the_map_are_frozen() {
    let name = ref_name("release/1.0");
    assert_eq!(REF_PREFIX, b"ref/");
    assert_eq!(REF_DIR_PREFIX, b"refdir/");
    assert_eq!(REF_LOG_PREFIX, b"reflog/");
    assert_eq!(TAG_PREFIX, b"tag/");
    assert_eq!(TAG_DIR_PREFIX, b"tagdir/");
    assert_eq!(SOURCE_PREFIX, b"src/");
    assert_eq!(MAP_PREFIX, b"map/");
    assert_eq!(NAME_END, 0);
    assert_eq!(DIR_VALUE, b"");
    assert_eq!(ref_key(&name), b"ref/release/1.0");
    assert_eq!(ref_dir_key("release"), b"refdir/release");
    assert_eq!(ref_log_prefix(&name), b"reflog/release/1.0\0");
    assert_eq!(tag_key(&name), b"tag/release/1.0");
    assert_eq!(tag_dir_key("release"), b"tagdir/release");
    let svn = SourceName::new("svn").unwrap();
    assert_eq!(source_key(&svn), b"src/svn");
    assert_eq!(map_prefix(&svn), b"map/svn/");
    let id = SourceId::new(vec![1, 0x2f, 0]).unwrap();
    assert_eq!(map_key(&svn, &id), b"map/svn/\x01/\0");
}

#[test]
fn the_log_of_one_ref_never_holds_the_entries_of_another() {
    // A name holds `/`, and one name may start another: the prefix of a log ends with a
    // byte no name holds.
    for (a, b) in [
        ("a", "a/b"),
        ("a", "ab"),
        ("a", "a-b"),
        ("a", "a.b"),
        ("a/b", "a/b/c"),
        ("a/b", "a/bc"),
    ] {
        let (a, b) = (ref_name(a), ref_name(b));
        assert!(
            !ref_log_prefix(&b).starts_with(&ref_log_prefix(&a)),
            "{a} {b}"
        );
    }
    // Nor the map of one source the entries of another.
    let svn = SourceName::new("svn").unwrap();
    for other in ["svn2", "svn-a", "svn.b"] {
        let other = SourceName::new(other).unwrap();
        assert!(
            !map_prefix(&other).starts_with(&map_prefix(&svn)),
            "{other}"
        );
    }
}

#[test]
fn the_bytes_of_a_ref_are_frozen() {
    let forward = RefRules::default();
    assert_eq!(forward.moves, Moves::Forward);
    let anywhere = RefRules {
        moves: Moves::Anywhere,
        ..RefRules::default()
    };
    // {0: id, 1: {0: 0}}, and {0: id, 1: {0: 1}}.
    let forward_bytes = [&[0xa2, 0x00][..], &id_bytes(7), &[0x01, 0xa1, 0x00, 0x00]].concat();
    let anywhere_bytes = [&[0xa2, 0x00][..], &id_bytes(7), &[0x01, 0xa1, 0x00, 0x01]].concat();
    assert_eq!(encode_ref(id(7), &forward), forward_bytes);
    assert_eq!(encode_ref(id(7), &anywhere), anywhere_bytes);
    assert_eq!(decode_ref(b"ref/a", &forward_bytes), Ok((id(7), forward)));
    assert_eq!(decode_ref(b"ref/a", &anywhere_bytes), Ok((id(7), anywhere)));
}

#[test]
fn the_bytes_of_a_move_of_a_ref_are_frozen() {
    let time = [0x1b, 0x00, 0x00, 0x01, 0x9b, 0x76, 0xda, 0xa8, 0x00];
    let made = RefMove {
        before: None,
        after: id(2),
        millis: 1_767_225_600_000,
        cause: RefCause::Made,
    };
    let made_bytes = [
        &[0xa3, 0x01][..],
        &id_bytes(2),
        &[0x02],
        &time,
        &[0x03, 0x00],
    ]
    .concat();
    assert_eq!(made.encode(), made_bytes);
    assert_eq!(RefMove::decode(b"k", &made_bytes), Ok(made));
    let moved = RefMove {
        before: Some(id(2)),
        after: id(3),
        millis: -5,
        cause: RefCause::Moved,
    };
    let moved_bytes = [
        &[0xa4, 0x00][..],
        &id_bytes(2),
        &[0x01],
        &id_bytes(3),
        &[0x02, 0x24, 0x03, 0x01],
    ]
    .concat();
    assert_eq!(moved.encode(), moved_bytes);
    assert_eq!(RefMove::decode(b"k", &moved_bytes), Ok(moved));
}

fn annotated() -> Tag {
    Tag {
        changeset: id(7),
        annotation: Some(Annotation {
            tagger: Some(Tagger {
                person: Person {
                    name: "A".into(),
                    email: "a@b".into(),
                },
                time: Timestamp {
                    millis: 5,
                    offset_minutes: -60,
                },
            }),
            message: "m".into(),
            extra: BTreeMap::from([("k".to_owned(), vec![1])]),
        }),
    }
}

#[test]
fn the_bytes_of_a_tag_are_frozen() {
    let plain = Tag {
        changeset: id(7),
        annotation: None,
    };
    let plain_bytes = [&[0xa1, 0x00][..], &id_bytes(7)].concat();
    assert_eq!(encode_tag(&plain), plain_bytes);
    assert_eq!(decode_tag(b"tag/a", &plain_bytes), Ok(plain));

    // {0: id, 1: {0: {0: "A", 1: "a@b"}, 1: [5, -60], 2: "m", 3: [["k", h'01']]}}.
    let tag = annotated();
    let bytes = [
        &[0xa2, 0x00][..],
        &id_bytes(7),
        &[0x01, 0xa4],
        &[0x00, 0xa2, 0x00, 0x61, b'A', 0x01, 0x63, b'a', b'@', b'b'],
        &[0x01, 0x82, 0x05, 0x38, 0x3b],
        &[0x02, 0x61, b'm'],
        &[0x03, 0x81, 0x82, 0x61, b'k', 0x41, 0x01],
    ]
    .concat();
    assert_eq!(encode_tag(&tag), bytes);
    assert_eq!(decode_tag(b"tag/a", &bytes), Ok(tag));

    // Empty fields are left out: {0: id, 1: {0: {}, 1: [0, 0]}}.
    let empty = Tag {
        changeset: id(7),
        annotation: Some(Annotation {
            tagger: Some(Tagger {
                person: Person {
                    name: String::new(),
                    email: String::new(),
                },
                time: Timestamp {
                    millis: 0,
                    offset_minutes: 0,
                },
            }),
            message: String::new(),
            extra: BTreeMap::new(),
        }),
    };
    let empty_bytes = [
        &[0xa2, 0x00][..],
        &id_bytes(7),
        &[0x01, 0xa2, 0x00, 0xa0, 0x01, 0x82, 0x00, 0x00],
    ]
    .concat();
    assert_eq!(encode_tag(&empty), empty_bytes);
    assert_eq!(decode_tag(b"tag/a", &empty_bytes), Ok(empty));

    // No tagger: its person and its time are both left out, {0: id, 1: {2: "m"}}.
    let mut untagged = annotated();
    let annotation = untagged.annotation.as_mut().unwrap();
    annotation.tagger = None;
    annotation.extra.clear();
    let untagged_bytes = [
        &[0xa2, 0x00][..],
        &id_bytes(7),
        &[0x01, 0xa1, 0x02, 0x61, b'm'],
    ]
    .concat();
    assert_eq!(encode_tag(&untagged), untagged_bytes);
    assert_eq!(decode_tag(b"tag/a", &untagged_bytes), Ok(untagged));

    // No tagger and nothing else: an annotation all the same, {0: id, 1: {}}.
    let bare = Tag {
        changeset: id(7),
        annotation: Some(Annotation {
            tagger: None,
            message: String::new(),
            extra: BTreeMap::new(),
        }),
    };
    let bare_bytes = [&[0xa2, 0x00][..], &id_bytes(7), &[0x01, 0xa0]].concat();
    assert_eq!(encode_tag(&bare), bare_bytes);
    assert_eq!(decode_tag(b"tag/a", &bare_bytes), Ok(bare));
}

#[test]
fn the_bytes_of_a_declaration_and_of_an_entry_are_frozen() {
    let config = Hash::from_bytes([9; 32]);
    let bytes = [&[0xa1, 0x00][..], &id_bytes(9)].concat();
    assert_eq!(encode_declaration(config), bytes);
    assert_eq!(decode_declaration(b"src/a", &bytes), Ok(config));
    let entry = [&[0xa1, 0x00][..], &id_bytes(4)].concat();
    assert_eq!(encode_mapped(id(4)), entry);
    assert_eq!(decode_mapped(b"map/a/x", &entry), Ok(id(4)));
}

#[test]
fn a_ref_and_its_moves_decode_strictly_and_name_their_keys() {
    let key = b"ref/a";
    let rules = |rules: &[u8]| [&[0xa2, 0x00][..], &id_bytes(1), &[0x01], rules].concat();
    // {0: id}: no rules; {1: {0: 0}}: no head; {0: id, 1: 0}: rules not a map.
    let no_rules = [&[0xa1, 0x00][..], &id_bytes(1)].concat();
    assert_eq!(
        decode_ref(key, &no_rules).map(drop),
        wrong(key, StateProblem::MissingField(1))
    );
    assert_eq!(
        decode_ref(key, &[0xa1, 0x01, 0xa1, 0x00, 0x00]).map(drop),
        wrong(key, StateProblem::MissingField(0))
    );
    assert_eq!(
        decode_ref(key, &rules(&[0x00])).map(drop),
        wrong(key, StateProblem::Malformed(1))
    );
    // A way of moving, or a rule, that this version does not know.
    assert_eq!(
        decode_ref(key, &rules(&[0xa1, 0x00, 0x02])).map(drop),
        wrong(key, StateProblem::UnknownRule(0))
    );
    assert_eq!(
        decode_ref(key, &rules(&[0xa2, 0x00, 0x00, 0x17, 0x00])).map(drop),
        wrong(key, StateProblem::UnknownRule(23))
    );
    // {}: the rules are written whole.
    assert_eq!(
        decode_ref(key, &rules(&[0xa0])).map(drop),
        wrong(key, StateProblem::MissingRule(0))
    );
    // {0: id, 1: {0: 0}, 2: 0}.
    let after = [
        &[0xa3, 0x00][..],
        &id_bytes(1),
        &[0x01, 0xa1, 0x00, 0x00, 0x02, 0x00],
    ]
    .concat();
    assert_eq!(
        decode_ref(key, &after).map(drop),
        wrong(key, StateProblem::UnknownField(2))
    );

    let key = b"reflog/a\0x";
    let time = [0x02, 0x00];
    // A move that made the ref has no head before; one that moved it has.
    let made_with_before = [
        &[0xa4, 0x00][..],
        &id_bytes(1),
        &[0x01],
        &id_bytes(2),
        &time,
        &[0x03, 0x00],
    ]
    .concat();
    assert_eq!(
        RefMove::decode(key, &made_with_before).map(drop),
        wrong(key, StateProblem::Inconsistent)
    );
    let moved_without_before = [&[0xa3, 0x01][..], &id_bytes(2), &time, &[0x03, 0x01]].concat();
    assert_eq!(
        RefMove::decode(key, &moved_without_before).map(drop),
        wrong(key, StateProblem::Inconsistent)
    );
    assert_eq!(
        RefMove::decode(key, &[0xa2, 0x02, 0x00, 0x03, 0x00]).map(drop),
        wrong(key, StateProblem::MissingField(1))
    );
    let unknown = [&[0xa3, 0x01][..], &id_bytes(2), &time, &[0x03, 0x02]].concat();
    assert_eq!(
        RefMove::decode(key, &unknown).map(drop),
        wrong(key, StateProblem::UnknownCause(2))
    );
}

#[test]
fn tags_declarations_and_entries_decode_strictly_and_name_their_keys() {
    let key = b"tag/a";
    let tag = |annotation: &[u8]| [&[0xa2, 0x00][..], &id_bytes(1), &[0x01], annotation].concat();
    assert_eq!(
        decode_tag(key, &tag(&[0x00])).map(drop),
        wrong(key, StateProblem::Malformed(1))
    );
    assert_eq!(
        decode_tag(key, &[0xa0]).map(drop),
        wrong(key, StateProblem::MissingField(0))
    );
    // A name written though empty; the keys of `extra` out of order: bytes that decode,
    // but are not the one encoding of what they hold.
    let empty_name = [0xa2, 0x00, 0xa1, 0x00, 0x60, 0x01, 0x82, 0x00, 0x00];
    assert_eq!(
        decode_tag(key, &tag(&empty_name)).map(drop),
        wrong(key, StateProblem::NotCanonical)
    );
    let unsorted = [
        &[0xa3, 0x00, 0xa0, 0x01, 0x82, 0x00, 0x00, 0x03, 0x82][..],
        &[0x82, 0x61, b'b', 0x40, 0x82, 0x61, b'a', 0x40],
    ]
    .concat();
    assert_eq!(
        decode_tag(key, &tag(&unsorted)).map(drop),
        wrong(key, StateProblem::NotCanonical)
    );
    // A zone past the 16 bits of a timestamp's: [0, 40000].
    let far_zone = [0xa2, 0x00, 0xa0, 0x01, 0x82, 0x00, 0x19, 0x9c, 0x40];
    assert_eq!(
        decode_tag(key, &tag(&far_zone)).map(drop),
        wrong(key, StateProblem::Malformed(1))
    );
    // A tagger's person with no time, or a time with no person: the two come together.
    assert_eq!(
        decode_tag(key, &tag(&[0xa1, 0x00, 0xa0])).map(drop),
        wrong(key, StateProblem::Malformed(1))
    );
    assert_eq!(
        decode_tag(key, &tag(&[0xa1, 0x01, 0x82, 0x00, 0x00])).map(drop),
        wrong(key, StateProblem::Malformed(1))
    );

    let key = b"src/a";
    let short = [&[0xa1, 0x00, 0x58, 0x1f][..], &[1; 31]].concat();
    assert_eq!(
        decode_declaration(key, &short).map(drop),
        wrong(key, StateProblem::Malformed(0))
    );
    assert_eq!(
        decode_declaration(key, &[0xa0]).map(drop),
        wrong(key, StateProblem::MissingField(0))
    );
    let key = b"map/a/x";
    assert_eq!(
        decode_mapped(key, &[0xa0]).map(drop),
        wrong(key, StateProblem::MissingField(0))
    );
    assert_eq!(
        decode_mapped(key, &[0xa1, 0x00, 0x00]).map(drop),
        wrong(key, StateProblem::Malformed(0))
    );
}

#[test]
fn the_keys_and_bytes_of_the_copy_of_a_region_are_frozen() {
    let hr = RegionId::new("hr").unwrap();
    assert_eq!(REGION_COPY_PREFIX, b"regioncopy/");
    assert_eq!(region_copy_key(&hr), b"regioncopy/hr");
    assert_eq!(WITHDRAWN_PREFIX, b"withdrawn/");
    let content = ContentId::from_hash(Hash::from_bytes([9; 32]));
    assert_eq!(
        withdrawn_key(content),
        [&b"withdrawn/"[..], &[9; 32]].concat()
    );

    // {0: true, 1: id, 2: 3, 3: 5, 4: 2}: every field.
    let job = CopyJob {
        withdrawing: true,
        after: Some(id(7)),
        changesets: 3,
        known: 5,
        copied: 2,
    };
    let bytes = [
        &[0xa5, 0x00, 0xf5, 0x01][..],
        &id_bytes(7),
        &[0x02, 0x03, 0x03, 0x05, 0x04, 0x02],
    ]
    .concat();
    assert_eq!(job.encode(), bytes);
    assert_eq!(CopyJob::decode(b"regioncopy/hr", &bytes), Ok(job.clone()));
    assert_eq!(
        job.progress(),
        CopyProgress {
            changesets: 3,
            known: 5,
            copied: 2,
            withdrawing: true,
        }
    );
    // {3: 1}: the others left out; and {} for a job that has done nothing.
    let counted = CopyJob {
        known: 1,
        ..CopyJob::default()
    };
    assert_eq!(counted.encode(), [0xa1, 0x03, 0x01]);
    assert_eq!(
        CopyJob::decode(b"regioncopy/hr", &[0xa1, 0x03, 0x01]),
        Ok(counted)
    );
    assert_eq!(CopyJob::default().encode(), [0xa0]);
    assert_eq!(
        CopyJob::decode(b"regioncopy/hr", &[0xa0]),
        Ok(CopyJob::default())
    );
}
