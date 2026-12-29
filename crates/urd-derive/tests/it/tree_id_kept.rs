//! What a changeset keeps outside Urd's tree: its first parent's, with the changes of its
//! two keys applied in order, every removal said; and each way the keys can be damaged,
//! named by key, problem and item.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::collections::BTreeMap;

use common::{ModeChange, OutsideChange, kept_extra, oid};
use urd_derive::{Kept, KeptDamage, KeptKey, KeptProblem, MODES_KEY, OUTSIDE_KEY};
use urd_types::cbor::{self, Value};
use urd_types::changeset::{Changeset, Person, Timestamp};

const SUBMODULE: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER: &str = "89abcdef0123456789abcdef0123456789abcdef";

fn with(extra: BTreeMap<String, Vec<u8>>) -> Changeset {
    let mut changeset = Changeset::new(
        Person {
            name: "Ada".into(),
            email: "ada@example.com".into(),
        },
        Timestamp {
            millis: 0,
            offset_minutes: 0,
        },
    );
    changeset.extra = extra;
    changeset
}

fn after(
    kept: &Kept,
    outside: &[OutsideChange<'_>],
    modes: &[ModeChange<'_>],
) -> Result<Kept, KeptDamage> {
    kept.after(&with(kept_extra(outside, modes)))
}

/// The extra of a changeset whose key `key` holds `value`, encoded.
fn raw(key: &str, value: &Value) -> Changeset {
    with(BTreeMap::from([(
        key.to_owned(),
        cbor::encode(value).unwrap(),
    )]))
}

fn damage(key: KeptKey, problem: KeptProblem) -> KeptDamage {
    KeptDamage { key, problem }
}

/// What is kept, as lists: each entry's path with its mode and id, each mode's path with it.
type Listed = (Vec<(Vec<u8>, String)>, Vec<(String, String)>);

fn listed(kept: &Kept) -> Listed {
    (
        kept.outside()
            .map(|(path, mode, id)| (path.to_vec(), format!("{mode} {id}")))
            .collect(),
        kept.modes()
            .map(|(path, mode)| (path.to_owned(), mode.to_owned()))
            .collect(),
    )
}

#[test]
fn the_keys_are_those_the_import_writes() {
    assert_eq!(OUTSIDE_KEY, urd_import::convert::OUTSIDE);
    assert_eq!(MODES_KEY, urd_import::convert::MODES);
}

#[test]
fn changes_apply_in_order_and_a_changeset_without_keys_keeps_its_parents() {
    let sub = oid(SUBMODULE);
    let other = oid(OTHER);
    let first = after(
        &Kept::default(),
        &[
            (b"a/s", Some(("160000", sub))),
            (b"b", Some(("40000", other))),
            (b"\xff", Some(("100644", other))),
        ],
        &[("d", Some("040000")), ("f", Some("100664"))],
    )
    .unwrap();
    assert_eq!(
        listed(&first),
        (
            vec![
                (b"a/s".to_vec(), format!("160000 {sub}")),
                (b"b".to_vec(), format!("40000 {other}")),
                (b"\xff".to_vec(), format!("100644 {other}")),
            ],
            vec![
                ("d".to_owned(), "040000".to_owned()),
                ("f".to_owned(), "100664".to_owned()),
            ]
        )
    );

    // A changeset made in Urd keeps it all.
    assert_eq!(first.after(&with(BTreeMap::new())).unwrap(), first);

    // Removed, moved, changed.
    let second = after(
        &first,
        &[
            (b"a/s", None),
            (b"b", Some(("160000", sub))),
            (b"c/s", Some(("160000", sub))),
        ],
        &[("d", None), ("f", Some("100600"))],
    )
    .unwrap();
    assert_eq!(
        listed(&second),
        (
            vec![
                (b"b".to_vec(), format!("160000 {sub}")),
                (b"c/s".to_vec(), format!("160000 {sub}")),
                (b"\xff".to_vec(), format!("100644 {other}")),
            ],
            vec![("f".to_owned(), "100600".to_owned())]
        )
    );

    // Everything removed is nothing kept.
    let gone = after(
        &second,
        &[(b"b", None), (b"c/s", None), (b"\xff", None)],
        &[("f", None)],
    )
    .unwrap();
    assert!(gone.is_empty());
    assert_eq!(gone, Kept::default());
}

#[test]
fn an_entry_may_take_the_place_of_another_above_or_below_it_in_one_changeset() {
    let sub = oid(SUBMODULE);
    let below = after(&Kept::default(), &[(b"a/b", Some(("160000", sub)))], &[]).unwrap();
    // `a` put and `a/b` removed: in the order of paths, the put comes first.
    let above = after(
        &below,
        &[(b"a", Some(("160000", sub))), (b"a/b", None)],
        &[],
    )
    .unwrap();
    assert_eq!(listed(&above).0, [(b"a".to_vec(), format!("160000 {sub}"))]);
    let back = after(
        &above,
        &[(b"a", None), (b"a/b", Some(("160000", sub)))],
        &[],
    )
    .unwrap();
    assert_eq!(back, below);
}

#[test]
fn an_entry_nested_in_another_is_damage() {
    let sub = oid(SUBMODULE);
    let a = after(&Kept::default(), &[(b"a", Some(("160000", sub)))], &[]).unwrap();
    assert_eq!(
        after(&a, &[(b"a/b", Some(("160000", sub)))], &[]),
        Err(damage(KeptKey::Outside, KeptProblem::Nested(0)))
    );
    let deep = after(&Kept::default(), &[(b"a/b/c", Some(("160000", sub)))], &[]).unwrap();
    assert_eq!(
        after(
            &deep,
            &[(b"0", Some(("160000", sub))), (b"a", Some(("160000", sub)))],
            &[]
        ),
        Err(damage(KeptKey::Outside, KeptProblem::Nested(1)))
    );
    assert_eq!(
        after(
            &Kept::default(),
            &[
                (b"x", Some(("160000", sub))),
                (b"x/y", Some(("160000", sub)))
            ],
            &[]
        ),
        Err(damage(KeptKey::Outside, KeptProblem::Nested(0)))
    );
}

#[test]
fn a_removal_of_what_is_not_kept_is_damage() {
    let sub = oid(SUBMODULE);
    let kept = after(
        &Kept::default(),
        &[(b"s", Some(("160000", sub)))],
        &[("f", Some("100664"))],
    )
    .unwrap();
    assert_eq!(
        after(&kept, &[(b"s", None), (b"t", None)], &[]),
        Err(damage(KeptKey::Outside, KeptProblem::NotKept(1)))
    );
    assert_eq!(
        after(&kept, &[], &[("g", None)]),
        Err(damage(KeptKey::Modes, KeptProblem::NotKept(0)))
    );
    // The entries are looked at before the modes.
    assert_eq!(
        after(&kept, &[(b"t", None)], &[("g", None)]),
        Err(damage(KeptKey::Outside, KeptProblem::NotKept(0)))
    );
}

#[test]
fn entries_not_laid_out_as_the_rule_says_are_damage() {
    let id = Value::Bytes(oid(SUBMODULE).as_bytes().to_vec());
    let put = |path: Value, mode: &str| {
        Value::Map(vec![
            (0, path),
            (1, Value::Text(mode.to_owned())),
            (2, id.clone()),
        ])
    };
    let bytes = |path: &[u8]| Value::Bytes(path.to_vec());
    let outside = [
        // Not an array, or an empty one.
        (Value::Map(vec![]), KeptProblem::Layout),
        (Value::Array(vec![]), KeptProblem::Layout),
        // An item that is not a map, a path as text, a mode without an id.
        (Value::Array(vec![Value::Unsigned(0)]), KeptProblem::Item(0)),
        (
            Value::Array(vec![Value::Map(vec![(0, Value::Text("s".into()))])]),
            KeptProblem::Item(0),
        ),
        (
            Value::Array(vec![Value::Map(vec![
                (0, bytes(b"s")),
                (1, Value::Text("160000".into())),
            ])]),
            KeptProblem::Item(0),
        ),
        // An id of 19 bytes, an unknown field.
        (
            Value::Array(vec![Value::Map(vec![
                (0, bytes(b"s")),
                (1, Value::Text("160000".into())),
                (2, Value::Bytes(vec![0; 19])),
            ])]),
            KeptProblem::Item(0),
        ),
        (
            Value::Array(vec![Value::Map(vec![(0, bytes(b"s")), (3, bytes(b"x"))])]),
            KeptProblem::Item(0),
        ),
        // Modes that are not octal digits, or empty.
        (
            Value::Array(vec![put(bytes(b"s"), "16x000")]),
            KeptProblem::Item(0),
        ),
        (
            Value::Array(vec![put(bytes(b"s"), "")]),
            KeptProblem::Item(0),
        ),
        // Paths that are not paths: empty, an empty name, a NUL.
        (
            Value::Array(vec![put(bytes(b""), "160000")]),
            KeptProblem::Item(0),
        ),
        (
            Value::Array(vec![
                put(bytes(b"a"), "160000"),
                put(bytes(b"a//b"), "160000"),
            ]),
            KeptProblem::Item(1),
        ),
        (
            Value::Array(vec![put(bytes(b"/a"), "160000")]),
            KeptProblem::Item(0),
        ),
        (
            Value::Array(vec![put(bytes(b"a/"), "160000")]),
            KeptProblem::Item(0),
        ),
        (
            Value::Array(vec![put(bytes(b"a\0b"), "160000")]),
            KeptProblem::Item(0),
        ),
        // Out of Urd's order of paths (`a/b` comes before `a.b`), and a path twice.
        (
            Value::Array(vec![
                put(bytes(b"a.b"), "160000"),
                put(bytes(b"a/b"), "160000"),
            ]),
            KeptProblem::Order(1),
        ),
        (
            Value::Array(vec![put(bytes(b"a"), "160000"), put(bytes(b"a"), "160000")]),
            KeptProblem::Order(1),
        ),
    ];
    for (value, problem) in outside {
        assert_eq!(
            Kept::default().after(&raw(OUTSIDE_KEY, &value)),
            Err(damage(KeptKey::Outside, problem)),
            "{value:?}"
        );
    }

    // Bytes that are not canonical CBOR.
    let changeset = with(BTreeMap::from([(
        OUTSIDE_KEY.to_owned(),
        vec![0x81, 0xa0, 0x00],
    )]));
    assert_eq!(
        Kept::default().after(&changeset),
        Err(damage(KeptKey::Outside, KeptProblem::Layout))
    );
}

#[test]
fn modes_not_laid_out_as_the_rule_says_are_damage() {
    let mode = |path: &str, mode: &str| {
        Value::Map(vec![
            (0, Value::Text(path.to_owned())),
            (1, Value::Text(mode.to_owned())),
        ])
    };
    let modes = [
        (Value::Bytes(vec![]), KeptProblem::Layout),
        (Value::Array(vec![]), KeptProblem::Layout),
        // A path as bytes; paths that are not Urd's.
        (
            Value::Array(vec![Value::Map(vec![
                (0, Value::Bytes(b"f".to_vec())),
                (1, Value::Text("100664".into())),
            ])]),
            KeptProblem::Item(0),
        ),
        (
            Value::Array(vec![mode("a//b", "100664")]),
            KeptProblem::Item(0),
        ),
        (
            Value::Array(vec![mode("..", "100664")]),
            KeptProblem::Item(0),
        ),
        // Modes git writes, a gitlink's, one git does not know, digits that are not octal.
        (
            Value::Array(vec![mode("f", "100644")]),
            KeptProblem::Item(0),
        ),
        (Value::Array(vec![mode("f", "40000")]), KeptProblem::Item(0)),
        (
            Value::Array(vec![mode("f", "160644")]),
            KeptProblem::Item(0),
        ),
        (
            Value::Array(vec![mode("f", "170000")]),
            KeptProblem::Item(0),
        ),
        (
            Value::Array(vec![mode("f", "100694")]),
            KeptProblem::Item(0),
        ),
        // Out of order: `a/b` before `a.b`.
        (
            Value::Array(vec![mode("a.b", "100664"), mode("a/b", "100664")]),
            KeptProblem::Order(1),
        ),
    ];
    for (value, problem) in modes {
        assert_eq!(
            Kept::default().after(&raw(MODES_KEY, &value)),
            Err(damage(KeptKey::Modes, problem)),
            "{value:?}"
        );
    }

    // The modes git writes otherwise that the rule takes.
    for text in ["100664", "100600", "100775", "040000", "120777", "40755"] {
        let kept = Kept::default()
            .after(&raw(MODES_KEY, &Value::Array(vec![mode("f", text)])))
            .unwrap();
        assert_eq!(kept.modes().collect::<Vec<_>>(), [("f", text)]);
    }
}
