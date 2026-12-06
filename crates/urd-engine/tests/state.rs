//! The names of workspaces, and the keys and bytes of the state, frozen: a change to any of
//! them is a change of format.

#![allow(clippy::unwrap_used, reason = "tests")]

use urd_engine::state::{
    Cause, FORMAT, FORMAT_KEY, INDEX_PREFIX, INDEX_VALUE, LOG_PREFIX, Move, StateError,
    StateProblem, WORKSPACE_PREFIX, decode_head, encode_head, index_key, log_prefix, workspace_key,
};
use urd_engine::{InvalidWorkspaceName, WorkspaceName};
use urd_types::Hash;
use urd_types::cbor;
use urd_types::id::ChangesetId;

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
    assert_eq!(FORMAT, b"1");
    assert_eq!(WORKSPACE_PREFIX, b"ws/");
    assert_eq!(LOG_PREFIX, b"wslog/");
    assert_eq!(INDEX_PREFIX, b"idx/cs/");
    assert_eq!(workspace_key(&fix), b"ws/fix-42");
    assert_eq!(log_prefix(&fix), b"wslog/fix-42/");
    assert_eq!(index_key(id(7)), [&b"idx/cs/"[..], &[7; 32]].concat());
    assert_eq!(INDEX_VALUE, b"");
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
}

#[test]
fn the_bytes_of_a_move_are_frozen() {
    // 2026-01-01, 1_767_225_600_000 ms: 0x0000_019b_76da_a800.
    let time = [0x1b, 0x00, 0x00, 0x01, 0x9b, 0x76, 0xda, 0xa8, 0x00];
    let made = Move {
        before: None,
        after: None,
        millis: 1_767_225_600_000,
        cause: Cause::Made,
    };
    let made_bytes = [&[0xa2, 0x02][..], &time, &[0x03, 0x00]].concat();
    assert_eq!(made.encode(), made_bytes);
    assert_eq!(Move::decode(b"k", &made_bytes), Ok(made));

    let first = Move {
        before: None,
        after: Some(id(2)),
        millis: 1_767_225_600_000,
        cause: Cause::Created,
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
    assert_eq!(Move::decode(b"k", &next_bytes), Ok(next));

    for millis in [0, 1, i64::MAX, -1, i64::MIN] {
        let moved = Move { millis, ..next };
        assert_eq!(Move::decode(b"k", &moved.encode()), Ok(moved));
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
    // {1: id}: unknown.
    let unknown = [&[0xa1, 0x01][..], &id_bytes(1)].concat();
    assert_eq!(head(&unknown), wrong(key, StateProblem::UnknownField(1)));
    // {0: id, 1: 0}: unknown after a known field.
    let after = [&[0xa2, 0x00][..], &id_bytes(1), &[0x01, 0x00]].concat();
    assert_eq!(head(&after), wrong(key, StateProblem::UnknownField(1)));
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
    // {2: 0, 3: 2}: an unknown cause.
    assert_eq!(
        moved(&[0xa2, 0x02, 0x00, 0x03, 0x02]),
        wrong(key, StateProblem::UnknownCause(2))
    );
    // {2: 0, 3: 0, 4: 0}: an unknown field.
    assert_eq!(
        moved(&[0xa3, 0x02, 0x00, 0x03, 0x00, 0x04, 0x00]),
        wrong(key, StateProblem::UnknownField(4))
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
    // A move that made the workspace has no head; one of created changesets has one after.
    let made_with_head = [&[0xa3, 0x01][..], &id_bytes(1), &time, &[0x03, 0x00]].concat();
    assert_eq!(
        moved(&made_with_head),
        wrong(key, StateProblem::Inconsistent)
    );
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
