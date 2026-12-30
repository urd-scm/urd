//! The bytes of a stored record.
//!
//! The bytes of a root, of a changeset with one parent and of merges are frozen here: a
//! record is stored, so its bytes never change. By property, every record a graph gives
//! round-trips, and any bytes decode without panicking, and decode only if they are the
//! encoding of what they decode to.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use crate::histories;

use proptest::collection::{btree_map, vec};
use proptest::prelude::*;
use urd_graph::Graph;
use urd_graph::stored::{Contradiction, DecodeError, Record};
use urd_types::Hash;
use urd_types::cbor::{self, Value};
use urd_types::id::ChangesetId;

use histories::{
    Case, case, criss_cross, line, merge_heavy, octopus, several_roots, side_branches,
};

/// The id whose 32 bytes are all `byte`.
fn id(byte: u8) -> ChangesetId {
    ChangesetId::from_hash(Hash::from_bytes([byte; 32]))
}

/// The record of `id` in `graph`, from what the graph shows of it.
fn stored(graph: &Graph, id: ChangesetId) -> Record {
    let record = graph.record(id).unwrap();
    Record {
        parents: graph.parents(id).unwrap(),
        generation: u64::from(record.generation),
        p1_depth: u64::from(record.p1_depth),
        p1_skew: record.p1_skew,
        skip_parent: record.skip_parent,
        skip_depth: u64::from(record.skip_depth),
        skip_skew: record.skip_skew,
    }
}

/// The bytes written in hexadecimal in `text`, spaces left out.
fn unhex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    digits
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

/// The head of a 32-byte string, then the 32 bytes of `id(byte)`, in hexadecimal.
fn id_hex(byte: u8) -> String {
    format!("5820 {}", format!("{byte:02x}").repeat(32))
}

/// Root `id(0x11)`; `id(0x22)` and `id(0x33)` on it; `id(0x44)`, the merge of the two;
/// another root `id(0x55)`, and `id(0x66)`, the merge of the two roots.
fn small() -> Graph {
    let mut graph = Graph::new();
    graph.add(id(0x11), &[]).unwrap();
    graph.add(id(0x22), &[id(0x11)]).unwrap();
    graph.add(id(0x33), &[id(0x11)]).unwrap();
    graph.add(id(0x44), &[id(0x22), id(0x33)]).unwrap();
    graph.add(id(0x55), &[]).unwrap();
    graph.add(id(0x66), &[id(0x11), id(0x55)]).unwrap();
    graph
}

/// The record of `changeset` in the small graph encodes to `hex`, and `hex` decodes to it.
fn assert_frozen(changeset: u8, hex: &str) {
    let record = stored(&small(), id(changeset));
    let bytes = unhex(hex);
    assert_eq!(record.encode(), bytes, "the bytes of {changeset:#x}");
    assert_eq!(Record::decode(&bytes), Ok(record));
}

#[test]
fn the_bytes_of_a_root() {
    // A map of one entry: the generation, 1. Everything else is empty.
    assert_eq!(stored(&small(), id(0x11)), Record::ROOT);
    assert_frozen(0x11, "a1 01 01");
}

#[test]
fn the_bytes_of_a_changeset_with_one_parent() {
    // Seven entries: the parent; generation 2; first-parent depth 1 and the jump to the
    // root; the root as skip parent, skip depth 1 and the jump to the root.
    let root = id_hex(0x11);
    assert_frozen(
        0x22,
        &format!("a7 00 81 {root} 01 02 02 01 03 {root} 04 {root} 05 01 06 {root}"),
    );
}

#[test]
fn the_bytes_of_a_merge() {
    // The two parents in order; generation 3; first-parent depth 2, and the jump to the
    // first parent; the root, where the two parents meet in the skip tree, as skip parent.
    let (a, b, root) = (id_hex(0x22), id_hex(0x33), id_hex(0x11));
    assert_frozen(
        0x44,
        &format!("a7 00 82 {a} {b} 01 03 02 02 03 {a} 04 {root} 05 01 06 {root}"),
    );
}

#[test]
fn the_bytes_of_a_merge_of_two_roots() {
    // The parents sit in two skip trees: no skip parent, no skip depth, no skip jump.
    let (first, second) = (id_hex(0x11), id_hex(0x55));
    assert_frozen(
        0x66,
        &format!("a4 00 82 {first} {second} 01 02 02 01 03 {first}"),
    );
}

/// `entries` as the bytes of a map.
fn map(entries: Vec<(u64, Value)>) -> Vec<u8> {
    cbor::encode(&Value::Map(entries)).unwrap()
}

fn bytes_of(changeset: ChangesetId) -> Value {
    Value::Bytes(changeset.hash().as_bytes().to_vec())
}

/// The entries of the record of a changeset with one parent, `id(1)`, a root.
fn child_entries() -> Vec<(u64, Value)> {
    vec![
        (0, Value::Array(vec![bytes_of(id(1))])),
        (1, Value::Unsigned(2)),
        (2, Value::Unsigned(1)),
        (3, bytes_of(id(1))),
        (4, bytes_of(id(1))),
        (5, Value::Unsigned(1)),
        (6, bytes_of(id(1))),
    ]
}

/// The child's entries, with `key` replaced by `value`, or left out if `value` is `None`.
fn child_with(key: u64, value: Option<Value>) -> Vec<u8> {
    let mut entries: Vec<(u64, Value)> = child_entries()
        .into_iter()
        .filter(|&(k, _)| k != key)
        .collect();
    if let Some(value) = value {
        entries.push((key, value));
        entries.sort_by_key(|&(k, _)| k);
    }
    map(entries)
}

#[test]
fn the_bytes_of_a_record_are_strict() {
    let reject = |bytes: Vec<u8>, error: DecodeError| {
        assert_eq!(Record::decode(&bytes), Err(error), "{bytes:02x?}");
    };
    assert_eq!(Record::decode(&map(child_entries())).unwrap().generation, 2);

    // Not canonical: a count in a longer form than it needs, bytes after the map.
    reject(
        unhex("a1 01 1801"),
        DecodeError::Cbor(cbor::DecodeError::NonShortest),
    );
    reject(
        unhex("a1 01 01 00"),
        DecodeError::Cbor(cbor::DecodeError::TrailingBytes),
    );
    reject(
        unhex(""),
        DecodeError::Cbor(cbor::DecodeError::UnexpectedEnd),
    );
    // Not a map.
    reject(unhex("81 01"), DecodeError::NotAMap);
    // A key no record has.
    reject(
        child_with(7, Some(Value::Unsigned(1))),
        DecodeError::UnknownKey(7),
    );
    reject(
        map(vec![(1, Value::Unsigned(1)), (9, Value::Unsigned(1))]),
        DecodeError::UnknownKey(9),
    );

    // Values of the wrong type.
    let short = Value::Bytes(vec![1; 31]);
    reject(
        child_with(0, Some(bytes_of(id(1)))),
        DecodeError::WrongType(0),
    );
    reject(
        child_with(0, Some(Value::Array(vec![short.clone()]))),
        DecodeError::WrongType(0),
    );
    reject(
        child_with(1, Some(bytes_of(id(1)))),
        DecodeError::WrongType(1),
    );
    reject(
        child_with(2, Some(Value::Bool(true))),
        DecodeError::WrongType(2),
    );
    reject(
        child_with(3, Some(short.clone())),
        DecodeError::WrongType(3),
    );
    reject(
        child_with(4, Some(Value::Unsigned(1))),
        DecodeError::WrongType(4),
    );
    reject(
        child_with(5, Some(Value::Negative(0))),
        DecodeError::WrongType(5),
    );
    reject(
        child_with(6, Some(Value::Bytes(vec![1; 33]))),
        DecodeError::WrongType(6),
    );

    // Fields written although empty.
    reject(
        map(vec![(0, Value::Array(vec![])), (1, Value::Unsigned(1))]),
        DecodeError::EmptyField(0),
    );
    reject(
        map(vec![(1, Value::Unsigned(0))]),
        DecodeError::EmptyField(1),
    );
    reject(
        map(vec![(1, Value::Unsigned(1)), (2, Value::Unsigned(0))]),
        DecodeError::EmptyField(2),
    );
    reject(
        map(vec![(1, Value::Unsigned(1)), (5, Value::Unsigned(0))]),
        DecodeError::EmptyField(5),
    );
}

/// The bytes of `record`, which must not decode, with the contradiction they show.
fn assert_contradiction(record: &Record, contradiction: Contradiction) {
    assert_eq!(record.check(), Err(contradiction), "{record:?}");
    assert_eq!(
        Record::decode(&record.encode()),
        Err(DecodeError::Contradiction(contradiction)),
        "{record:?}"
    );
}

/// The record of a changeset with one parent, a root, changed by `change`.
fn child_with_change(change: &dyn Fn(&mut Record)) -> Record {
    let mut record = Record::decode(&map(child_entries())).unwrap();
    change(&mut record);
    record
}

#[test]
fn a_record_whose_parents_contradict_its_fields_does_not_decode() {
    let with = child_with_change;
    assert_contradiction(
        &with(&|r| r.parents = vec![id(1), id(2), id(1)]),
        Contradiction::DuplicateParent(id(1)),
    );
    // No record at all, and a root of another generation.
    assert_contradiction(
        &Record {
            generation: 0,
            ..Record::ROOT
        },
        Contradiction::Generation,
    );
    assert_contradiction(
        &Record {
            generation: 2,
            ..Record::ROOT
        },
        Contradiction::Generation,
    );
    // Parents, but the generation of a root.
    assert_contradiction(&with(&|r| r.generation = 1), Contradiction::Generation);
    // A root with any depth or pointer.
    for root in [
        Record {
            p1_depth: 1,
            ..Record::ROOT
        },
        Record {
            p1_skew: Some(id(1)),
            ..Record::ROOT
        },
        Record {
            skip_parent: Some(id(1)),
            ..Record::ROOT
        },
        Record {
            skip_depth: 1,
            ..Record::ROOT
        },
        Record {
            skip_skew: Some(id(1)),
            ..Record::ROOT
        },
    ] {
        assert_contradiction(&root, Contradiction::RootWithPointer);
    }
    // Parents, but no first-parent depth or jump.
    assert_contradiction(&with(&|r| r.p1_depth = 0), Contradiction::FirstParentTree);
    assert_contradiction(&with(&|r| r.p1_skew = None), Contradiction::FirstParentTree);
    // Some of the skip tree only.
    assert_contradiction(&with(&|r| r.skip_parent = None), Contradiction::SkipTree);
    assert_contradiction(&with(&|r| r.skip_depth = 0), Contradiction::SkipTree);
    assert_contradiction(&with(&|r| r.skip_skew = None), Contradiction::SkipTree);
    // One parent, which is not the skip parent; none at all.
    assert_contradiction(
        &with(&|r| r.skip_parent = Some(id(2))),
        Contradiction::SkipParentOfOneParent,
    );
    assert_contradiction(
        &with(&|r| {
            r.skip_parent = None;
            r.skip_depth = 0;
            r.skip_skew = None;
        }),
        Contradiction::SkipParentOfOneParent,
    );
}

#[test]
fn a_record_whose_depths_contradict_its_fields_does_not_decode() {
    let with = child_with_change;
    // Depths at the generation, and a skip depth above the first-parent depth.
    assert_contradiction(&with(&|r| r.p1_depth = 2), Contradiction::Depth);
    assert_contradiction(
        &with(&|r| {
            r.generation = 9;
            r.p1_depth = 3;
            r.p1_skew = Some(id(9));
            r.skip_depth = 4;
            r.skip_skew = Some(id(9));
        }),
        Contradiction::Depth,
    );
    // A jump to the parent where the jump target is two levels down: at depth 3 the jump
    // goes to depth 0.
    assert_contradiction(
        &with(&|r| {
            r.generation = 9;
            r.p1_depth = 3;
        }),
        Contradiction::Jump,
    );
    // And a jump past the parent where the jump target is one level down: at depth 1 the
    // jump goes to depth 0, to the parent.
    assert_contradiction(&with(&|r| r.p1_skew = Some(id(9))), Contradiction::Jump);
    assert_contradiction(&with(&|r| r.skip_skew = Some(id(9))), Contradiction::Jump);
    // A merge whose skip parent is no parent, at depth 2: the jump goes to depth 1, to the
    // skip parent.
    let merge = Record {
        parents: vec![id(1), id(2)],
        generation: 4,
        p1_depth: 3,
        p1_skew: Some(id(7)),
        skip_parent: Some(id(3)),
        skip_depth: 2,
        skip_skew: Some(id(3)),
    };
    assert_eq!(merge.check(), Ok(()));
    assert_contradiction(
        &Record {
            skip_skew: Some(id(4)),
            ..merge.clone()
        },
        Contradiction::Jump,
    );
    assert_contradiction(
        &Record {
            p1_skew: Some(id(1)),
            ..merge
        },
        Contradiction::Jump,
    );
}

/// Every record of the graph of `case` checks, and round-trips through its bytes.
fn check_round_trip(case: &Case) -> Result<(), TestCaseError> {
    let graph = case.graph();
    for &changeset in &case.ids {
        let record = stored(&graph, changeset);
        prop_assert_eq!(record.check(), Ok(()));
        prop_assert_eq!(Record::decode(&record.encode()), Ok(record));
    }
    Ok(())
}

/// Bytes that decode are the encoding of the record they decode to, and that record
/// checks. Returns whether they decoded.
fn check_decode(bytes: &[u8]) -> Result<bool, TestCaseError> {
    match Record::decode(bytes) {
        Ok(record) => {
            prop_assert_eq!(record.check(), Ok(()));
            prop_assert_eq!(record.encode(), bytes);
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

/// A value that may stand in a record: often of the right type, small, or one of a few
/// ids, so that records that decode come up too.
fn field() -> impl Strategy<Value = Value> {
    let some_id = (0u8..3).prop_map(|byte| bytes_of(id(byte)));
    prop_oneof![
        (0u64..5).prop_map(Value::Unsigned),
        any::<u64>().prop_map(Value::Unsigned),
        some_id.clone(),
        vec(some_id, 0..4).prop_map(Value::Array),
        vec(any::<u8>(), 0..34).prop_map(Value::Bytes),
        Just(Value::Bool(false)),
    ]
}

/// The record of `index` in the graph of `case`, with each field in `changes` replaced.
fn changed(case: &Case, index: usize, changes: &[(u8, u64)]) -> Record {
    let graph = case.graph();
    let mut record = stored(&graph, case.ids[index % case.ids.len()]);
    for &(field, value) in changes {
        let pointer =
            (value % 4 != 0).then(|| case.ids[usize::try_from(value).unwrap() % case.ids.len()]);
        match field % 7 {
            0 => {
                let parent = case.ids[usize::try_from(value).unwrap() % case.ids.len()];
                if value % 2 == 0 {
                    record.parents.push(parent);
                } else {
                    record.parents.pop();
                }
            }
            1 => record.generation = value % 8,
            2 => record.p1_depth = value % 8,
            3 => record.p1_skew = pointer,
            4 => record.skip_parent = pointer,
            5 => record.skip_depth = value % 8,
            _ => record.skip_skew = pointer,
        }
    }
    record
}

proptest! {
    #[test]
    fn records_of_a_line_round_trip(case in case(line())) {
        check_round_trip(&case)?;
    }

    #[test]
    fn records_of_side_branches_round_trip(case in case(side_branches())) {
        check_round_trip(&case)?;
    }

    #[test]
    fn records_of_criss_cross_merges_round_trip(case in case(criss_cross())) {
        check_round_trip(&case)?;
    }

    #[test]
    fn records_of_merge_heavy_histories_round_trip(case in case(merge_heavy())) {
        check_round_trip(&case)?;
    }

    #[test]
    fn records_of_octopus_merges_round_trip(case in case(octopus())) {
        check_round_trip(&case)?;
    }

    #[test]
    fn records_of_several_roots_round_trip(case in case(several_roots())) {
        check_round_trip(&case)?;
    }

    #[test]
    fn any_bytes_decode_strictly(bytes in vec(any::<u8>(), 0..300)) {
        check_decode(&bytes)?;
    }

    #[test]
    fn any_map_decodes_strictly(entries in btree_map(0u64..8, field(), 0..8)) {
        check_decode(&map(entries.into_iter().collect()))?;
    }

    #[test]
    fn records_with_a_byte_changed_decode_strictly(
        case in case(merge_heavy()),
        index in any::<usize>(),
        at in any::<usize>(),
        byte in any::<u8>(),
    ) {
        let mut bytes = stored(&case.graph(), case.ids[index % case.ids.len()]).encode();
        let at = at % bytes.len();
        bytes[at] = byte;
        check_decode(&bytes)?;
    }

    #[test]
    fn records_with_fields_changed_decode_strictly(
        case in case(several_roots()),
        index in any::<usize>(),
        changes in vec((any::<u8>(), any::<u64>()), 1..3),
    ) {
        check_decode(&changed(&case, index, &changes).encode())?;
    }
}

#[test]
fn records_with_fields_changed_decode_sometimes() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;

    // The changed records are not all refused: the property above sees records that decode.
    let mut runner = TestRunner::deterministic();
    let strategy = (
        case(several_roots()),
        any::<usize>(),
        vec((any::<u8>(), any::<u64>()), 1..3),
    );
    let (mut decoded, mut refused) = (0, 0);
    for _ in 0..500 {
        let (case, index, changes) = strategy.new_tree(&mut runner).unwrap().current();
        let record = changed(&case, index, &changes);
        if Record::decode(&record.encode()).is_ok() {
            decoded += 1;
        } else {
            refused += 1;
        }
    }
    assert!(
        decoded > 25 && refused > 100,
        "{decoded} decoded, {refused} refused"
    );
}
