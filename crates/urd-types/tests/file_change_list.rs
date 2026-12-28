//! Specification of long lists of file changes: the nodes of a sharded list, the changeset
//! field that names the top one, what decoding refuses, building, reading back, the patch id,
//! and the frozen layout.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::collections::BTreeMap;
use std::num::NonZeroU8;
use std::ops::Range;

use urd_types::changeset::{
    self, BuiltFileChanges, Changeset, ChangesetError, FileChange, FileChangeList,
    FileChangePointer, FileChangeRules, FileChanges, FileChangesBuilder, FileKind, Person,
    Timestamp,
};
use urd_types::id::{ChangesetId, ContentId, FileChangeListId, PatchId};
use urd_types::object::{Object, ObjectError, ObjectType};
use urd_types::path::RepoPath;
use urd_types::shard::{
    BuildError, Cutter, LIMIT, LayoutError, MapKind, NewObject, ReadError, ShardError,
};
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

fn path(s: &str) -> RepoPath {
    RepoPath::new(s).unwrap()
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

fn level(n: u8) -> NonZeroU8 {
    NonZeroU8::new(n).unwrap()
}

fn pointer(first: &str, byte: u8, count: u64, entries_size: u64) -> FileChangePointer {
    FileChangePointer {
        first: path(first),
        node: FileChangeListId::from_hash(Hash::from_bytes([byte; 32])),
        count,
        entries_size,
    }
}

/// Author "A <a@x>" at the epoch, nothing else.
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

const MINIMAL: &str = "10 01 a2  01 a2 00 6141 01 63614078  02 82 00 00";

type Changes = BTreeMap<RepoPath, FileChange>;

/// The `i`-th change of the generated lists: a file `d<i / 100>/f<i>`.
fn nth_change(i: u32) -> (RepoPath, FileChange) {
    let change = FileChange::Change {
        content: ContentId::of(&i.to_le_bytes()),
        size: u64::from(i),
        kind: FileKind::Regular,
        copy_from: None,
    };
    (path(&format!("d{:02}/f{i:04}", i / 100)), change)
}

/// A list of `n` changes made from a counter.
fn generated(n: u32) -> Changes {
    (0..n).map(nth_change).collect()
}

type Store = BTreeMap<Hash, Vec<u8>>;

/// Builds `changes` for a changeset with no parents; returns the result and the objects, in
/// the order the builder gave them.
fn build(changes: &Changes) -> (BuiltFileChanges, Vec<NewObject>) {
    let mut objects = Vec::new();
    let built = FileChanges::build(&[], changes, |object| objects.push(object)).unwrap();
    (built, objects)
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

/// The top node of a sharded list.
fn top(file_changes: &FileChanges) -> FileChangeListId {
    match file_changes {
        FileChanges::Sharded(top) => *top,
        FileChanges::Inline(_) => panic!("expected a sharded list"),
    }
}

fn read_all(top: FileChangeListId, store: &Store) -> Result<Changes, ReadError> {
    changeset::file_changes(top, reader(store)).collect()
}

fn node(store: &Store, id: FileChangeListId) -> FileChangeList {
    FileChangeList::from_bytes(&store[&id.hash()]).unwrap()
}

/// Stores a node and returns the pointer to it.
fn put_node(store: &mut Store, list: &FileChangeList) -> FileChangePointer {
    let bytes = list.to_bytes();
    let id = FileChangeListId::of(&bytes);
    store.insert(id.hash(), bytes);
    let (first, count, entries_size) = match list {
        FileChangeList::Changes(changes) => (
            changes.keys().next().unwrap().clone(),
            changes.len() as u64,
            changes
                .iter()
                .map(|(path, change)| changeset::file_change_size(path, change) as u64)
                .sum(),
        ),
        FileChangeList::Pointers { pointers, .. } => (
            pointers[0].first.clone(),
            pointers.iter().map(|p| p.count).sum(),
            pointers
                .iter()
                .fold(0, |sum: u64, p| sum.saturating_add(p.entries_size)),
        ),
    };
    FileChangePointer {
        first,
        node: id,
        count,
        entries_size,
    }
}

/// Stores a node of pointers and returns its id.
fn put_top(store: &mut Store, number: u8, pointers: Vec<FileChangePointer>) -> FileChangeListId {
    let list = FileChangeList::Pointers {
        level: level(number),
        pointers,
    };
    put_node(store, &list).node
}

/// The number of levels of a sharded list.
fn depth(store: &Store, top: FileChangeListId) -> u8 {
    node(store, top).level() + 1
}

// The objects, byte by byte.

#[test]
fn a_node_of_level_zero_lists_changes() {
    let list = FileChangeList::Changes(BTreeMap::from([
        (path("a"), file(0x22, 5)),
        (path("b"), FileChange::Delete),
    ]));
    let bytes = hex(
        "11 01                                      tag 0x11, format version 1
         a1                                         a map of one field
           00 82                                    0: a list of two changes, as in a changeset
             82 6161 a3 00 5820 {22*32} 01 05 02 00 [\"a\", {0: content id, 1: size 5, 2: regular}]
             82 6162 a0                             [\"b\", deleted]",
    );
    assert_eq!(list.to_bytes(), bytes);
    assert_eq!(FileChangeList::from_bytes(&bytes).unwrap(), list);
    assert_eq!(list.id(), FileChangeListId::of(&bytes));
    assert_eq!(list.id().hash(), Hash::of(Domain::FileChangeList, &bytes));
    assert_eq!(FileChangeList::TYPE, ObjectType::FileChangeList);
    assert_eq!(list.level(), 0);
}

#[test]
fn a_node_of_level_one_lists_pointers() {
    let list = FileChangeList::Pointers {
        level: level(1),
        pointers: vec![pointer("a", 0x33, 3, 129), pointer("b/c", 0x34, 1, 45)],
    };
    let bytes = hex(
        "11 01                                      tag 0x11, format version 1
         a2                                         a map of two fields
           00 82                                    0: a list of two pointers
             84 6161 5820 {33*32} 03 1881           [first path \"a\", node id, count 3, size 129]
             84 63622f63 5820 {34*32} 01 182d       [first path \"b/c\", node id, count 1, size 45]
           01 01                                    1: level 1",
    );
    assert_eq!(list.to_bytes(), bytes);
    assert_eq!(FileChangeList::from_bytes(&bytes).unwrap(), list);
    assert_eq!(list.id(), FileChangeListId::of(&bytes));
    assert_eq!(list.level(), 1);
}

#[test]
fn a_changeset_names_the_top_node_in_field_twelve() {
    let mut cs = minimal();
    cs.file_changes =
        FileChanges::Sharded(FileChangeListId::from_hash(Hash::from_bytes([0x55; 32])));
    let bytes = hex(
        "10 01                                      tag 0x10, format version 1
         a3                                         a map of three fields
           01 a2 00 6141 01 63614078                1: author
           02 82 00 00                              2: author time
           0c 5820 {55*32}                          12: the id of the top node",
    );
    assert_eq!(cs.to_bytes(), bytes);
    assert_eq!(Changeset::from_bytes(&bytes).unwrap(), cs);
    assert_eq!(cs.id(), ChangesetId::of(&bytes));
    assert_eq!(cs.signing_bytes(), bytes);
}

#[test]
fn a_small_list_stays_in_the_changeset_as_it_always_was() {
    let mut cs = minimal();
    cs.file_changes = FileChanges::Inline(BTreeMap::from([(path("a"), file(0x22, 5))]));
    let bytes = hex(&format!(
        "10 01 a3 {} 06 81 82 6161 a3 00 5820 {{22*32}} 01 05 02 00",
        &MINIMAL[8..]
    ));
    assert_eq!(cs.to_bytes(), bytes);
    assert_eq!(Changeset::from_bytes(&bytes).unwrap(), cs);
    assert_eq!(minimal().file_changes, FileChanges::Inline(BTreeMap::new()));
}

/// A path of exactly 4,096 bytes, the longest, of components of at most 255.
fn longest_path(letter: char) -> RepoPath {
    let mut components: Vec<String> = (0..15).map(|_| letter.to_string().repeat(255)).collect();
    components.push(letter.to_string().repeat(128));
    components.push(letter.to_string().repeat(127));
    let text = components.join("/");
    assert_eq!(text.len(), 4_096);
    path(&text)
}

#[test]
fn the_largest_items_fit_their_bound() {
    let largest = FileChange::Change {
        content: content(0xff),
        size: u64::MAX,
        kind: FileKind::Symlink,
        copy_from: Some((longest_path('b'), parent(0xff))),
    };
    let change_size = changeset::file_change_size(&longest_path('a'), &largest);
    assert_eq!(change_size, 8_283);
    let largest_pointer = FileChangePointer {
        first: longest_path('a'),
        node: FileChangeListId::from_hash(Hash::from_bytes([0xff; 32])),
        count: u64::MAX,
        entries_size: u64::MAX,
    };
    // 1 (list head) + 4,099 (path) + 34 (id) + 2 × 9 (count and size).
    assert_eq!(largest_pointer.size(), 4_152);
    let bound = MapKind::FileChanges.largest_item();
    assert!(change_size <= bound && largest_pointer.size() <= bound);
}

// What decoding refuses: each object breaks one rule.

const CHANGE_A: &str = "82 6161 a3 00 5820 {22*32} 01 05 02 00";
const POINTER_A: &str = "84 6161 5820 {33*32} 01 182b";
const POINTER_B: &str = "84 6162 5820 {34*32} 01 182b";

fn rejects(bytes: &str) -> ObjectError {
    FileChangeList::from_bytes(&hex(bytes)).unwrap_err()
}

#[test]
fn refuses_a_level_out_of_range() {
    assert_eq!(
        rejects(&format!("11 01 a2 00 81 {POINTER_A} 01 00")),
        ObjectError::Shard(ShardError::Level(0))
    );
    assert_eq!(
        rejects(&format!("11 01 a2 00 81 {POINTER_A} 01 19 0100")),
        ObjectError::Shard(ShardError::Level(256))
    );
    assert!(matches!(
        rejects(&format!("11 01 a2 00 81 {POINTER_A} 01 61 31")),
        ObjectError::Malformed(_)
    ));
    assert!(
        FileChangeList::from_bytes(&hex(&format!("11 01 a2 00 81 {POINTER_A} 01 18ff"))).is_ok()
    );
}

#[test]
fn refuses_items_of_the_wrong_kind_for_the_level() {
    assert_eq!(
        rejects(&format!("11 01 a1 00 81 {POINTER_A}")),
        ObjectError::Shard(ShardError::PointerAtLevelZero)
    );
    assert_eq!(
        rejects(&format!("11 01 a2 00 81 {CHANGE_A} 01 01")),
        ObjectError::Shard(ShardError::EntryAboveLevelZero)
    );
    // Neither a change nor a pointer, at any level: a pointer without its size, or with one
    // more element.
    for item in ["83 6161 5820 {33*32} 01", "85 6161 5820 {33*32} 01 182b 00"] {
        for node in [
            format!("11 01 a2 00 81 {item} 01 01"),
            format!("11 01 a1 00 81 {item}"),
        ] {
            assert!(
                matches!(rejects(&node), ObjectError::Malformed(_)),
                "{node}"
            );
        }
    }
}

#[test]
fn refuses_a_pointer_that_counts_nothing() {
    assert_eq!(
        rejects("11 01 a2 00 81 84 6161 5820 {33*32} 00 182b 01 01"),
        ObjectError::Shard(ShardError::ZeroCount)
    );
}

#[test]
fn refuses_an_empty_node() {
    assert_eq!(rejects("11 01 a0"), ObjectError::Shard(ShardError::Empty));
    assert_eq!(
        rejects("11 01 a1 01 01"),
        ObjectError::Shard(ShardError::Empty)
    );
    assert_eq!(rejects("11 01 a1 00 80"), ObjectError::NotCanonical);
    // A node below the top may hold one pointer: the last of its level.
    assert!(FileChangeList::from_bytes(&hex(&format!("11 01 a2 00 81 {POINTER_A} 01 01"))).is_ok());
}

#[test]
fn pointers_are_in_the_order_of_paths() {
    assert_eq!(
        rejects(&format!("11 01 a2 00 82 {POINTER_B} {POINTER_A} 01 01")),
        ObjectError::NotCanonical
    );
    assert_eq!(
        rejects(&format!("11 01 a2 00 82 {POINTER_A} {POINTER_A} 01 01")),
        ObjectError::NotCanonical
    );
    // Paths sort component by component: `a/b` comes before `a.b`, unlike their texts.
    let in_order = FileChangeList::Pointers {
        level: level(1),
        pointers: vec![pointer("a/b", 0x33, 1, 43), pointer("a.b", 0x34, 1, 43)],
    };
    assert!(FileChangeList::from_bytes(&in_order.to_bytes()).is_ok());
    let reversed = FileChangeList::Pointers {
        level: level(1),
        pointers: vec![pointer("a.b", 0x34, 1, 43), pointer("a/b", 0x33, 1, 43)],
    };
    assert_eq!(
        FileChangeList::from_bytes(&reversed.to_bytes()),
        Err(ObjectError::NotCanonical)
    );
}

#[test]
fn refuses_nested_changes_within_a_node() {
    let nested = FileChangeList::Changes(BTreeMap::from([
        (path("a"), file(0x22, 1)),
        (path("a/b"), file(0x22, 1)),
    ]));
    assert_eq!(
        FileChangeList::from_bytes(&nested.to_bytes()),
        Err(ObjectError::Changeset(ChangesetError::PathConflict {
            path: path("a"),
            descendant: path("a/b"),
        }))
    );
    let replaced = FileChangeList::Changes(BTreeMap::from([
        (path("a"), FileChange::Delete),
        (path("a/b"), file(0x22, 1)),
    ]));
    assert!(FileChangeList::from_bytes(&replaced.to_bytes()).is_ok());
}

#[test]
fn refuses_a_node_past_the_limit() {
    let list = FileChangeList::Changes(generated(2_000));
    let size: usize = generated(2_000)
        .iter()
        .map(|(path, change)| changeset::file_change_size(path, change))
        .sum();
    assert!(size > LIMIT);
    assert_eq!(
        FileChangeList::from_bytes(&list.to_bytes()),
        Err(ObjectError::Shard(ShardError::TooLarge { size }))
    );
}

/// Changes made from a counter, up to and including the first one at which the cut rule
/// ends a node; and the index of that one.
fn changes_to_first_cut() -> (Vec<(RepoPath, FileChange)>, usize) {
    let mut cutter = Cutter::new(MapKind::FileChanges, 0);
    let mut changes = Vec::new();
    for i in 0.. {
        let (path, change) = nth_change(i);
        let size = changeset::file_change_size(&path, &change);
        let cut = cutter.push(path.as_str().as_bytes(), size).unwrap();
        changes.push((path, change));
        if cut {
            break;
        }
    }
    let index = changes.len() - 1;
    (changes, index)
}

#[test]
fn refuses_a_node_with_a_cut_before_its_last_item() {
    let (mut changes, cut) = changes_to_first_cut();
    let closed = FileChangeList::Changes(changes.iter().cloned().collect());
    assert!(FileChangeList::from_bytes(&closed.to_bytes()).is_ok());
    changes.push(nth_change(u32::try_from(changes.len()).unwrap()));
    let early = FileChangeList::Changes(changes.into_iter().collect());
    assert_eq!(
        FileChangeList::from_bytes(&early.to_bytes()),
        Err(ObjectError::Shard(ShardError::EarlyCut { index: cut }))
    );
}

#[test]
fn refuses_objects_of_another_type() {
    assert_eq!(
        rejects("20 01 a0"),
        ObjectError::WrongType {
            expected: ObjectType::FileChangeList,
            found: 0x20
        }
    );
    assert_eq!(
        rejects(&format!("11 01 a2 00 81 {POINTER_A} 02 01")),
        ObjectError::UnknownField {
            what: "file change list",
            key: 2
        }
    );
}

// The changeset's side.

fn rejects_changeset(bytes: &str) -> ObjectError {
    Changeset::from_bytes(&hex(bytes)).unwrap_err()
}

#[test]
fn a_changeset_holds_its_changes_inline_or_sharded_never_both() {
    assert_eq!(
        rejects_changeset(&format!(
            "10 01 a4 {} 06 81 {CHANGE_A} 0c 5820 {{55*32}}",
            &MINIMAL[8..]
        )),
        ObjectError::Changeset(ChangesetError::InlineAndSharded)
    );
    assert_eq!(
        rejects_changeset(&format!("10 01 a3 {} 0c 41 00", &MINIMAL[8..])),
        ObjectError::Malformed("file change list id")
    );
}

#[test]
fn an_inline_list_past_the_limit_is_refused() {
    let changes = generated(2_000);
    let size: usize = changes
        .iter()
        .map(|(path, change)| changeset::file_change_size(path, change))
        .sum();
    let mut cs = minimal();
    cs.file_changes = FileChanges::Inline(changes);
    assert_eq!(cs.validate(), Err(ChangesetError::InlineTooLarge { size }));
    assert_eq!(
        Changeset::from_bytes(&cs.to_bytes()),
        Err(ObjectError::Changeset(ChangesetError::InlineTooLarge {
            size
        }))
    );
}

#[test]
fn the_patch_id_of_a_sharded_list_is_read_from_its_nodes() {
    let changes = generated(5_000);
    let (built, objects) = build(&changes);
    let store = store_of(&objects);
    let top = top(&built.file_changes);

    let mut cs = minimal();
    cs.file_changes = built.file_changes.clone();
    assert_eq!(cs.patch_id(reader(&store)), Ok(built.patch_id));
    assert_eq!(
        cs.file_changes.patch_id(&cs.parents, reader(&store)),
        Ok(built.patch_id)
    );
    // Not the hash of its top node: the nodes of a list with copies name their parents.
    assert_ne!(built.patch_id, PatchId::of(&store[&top.hash()]));
    // A rebased changeset keeps it.
    let mut moved = cs.clone();
    moved.message = "rebased".to_owned();
    assert_eq!(moved.patch_id(reader(&store)), Ok(built.patch_id));

    // Without the top node, or with other bytes for it, there is no patch id.
    assert_eq!(cs.patch_id(|_| None), Err(ReadError::Missing(top.hash())));
    assert_eq!(
        cs.patch_id(|_| Some(b"other".to_vec())),
        Err(ReadError::WrongHash(top.hash()))
    );
    // Nor without a node below it.
    let below = objects[0].hash;
    assert_eq!(
        cs.patch_id(|hash| (hash != below).then(|| store[&hash].clone())),
        Err(ReadError::Missing(below))
    );

    // An inline list never reads anything.
    let mut small = minimal();
    small.file_changes = FileChanges::Inline(generated(3));
    let inline_patch = small
        .patch_id(|_| panic!("an inline list reads nothing"))
        .unwrap();
    assert_eq!(inline_patch, build(&generated(3)).0.patch_id);
    assert_eq!(minimal().patch_id(|_| None), Ok(PatchId::of(&[0x80])));
}

// Building.

#[test]
fn a_small_list_is_built_inline() {
    let changes = generated(100);
    let (built, objects) = build(&changes);
    assert_eq!(objects, Vec::new());
    assert_eq!(built.file_changes, FileChanges::Inline(changes));
    let (empty, objects) = build(&Changes::new());
    assert_eq!(objects, Vec::new());
    assert_eq!(empty.file_changes, FileChanges::Inline(Changes::new()));
    assert_eq!(empty.patch_id, PatchId::of(&[0x80]));
}

#[test]
fn a_list_is_inline_exactly_when_its_changes_fit_the_limit() {
    // Find how many generated changes fit, then check both sides of the limit.
    let mut size = 0;
    let mut n = 0;
    loop {
        let (path, change) = nth_change(n);
        let next = changeset::file_change_size(&path, &change);
        if size + next > LIMIT {
            break;
        }
        size += next;
        n += 1;
    }
    let (fits, _) = build(&generated(n));
    assert!(matches!(fits.file_changes, FileChanges::Inline(_)));
    let (over, objects) = build(&generated(n + 1));
    let store = store_of(&objects);
    assert_eq!(depth(&store, top(&over.file_changes)), 2);
}

#[test]
fn the_builder_takes_changes_in_the_order_of_paths() {
    let mut builder = FileChangesBuilder::new(&[], |_| {});
    builder.push(path("a/b"), file(1, 1)).unwrap();
    // `a.b` comes after `a/b`; `a/a` comes before it.
    assert_eq!(
        builder.push(path("a/a"), file(1, 1)),
        Err(BuildError::OutOfOrder {
            previous: "a/b".to_owned(),
            key: "a/a".to_owned(),
        })
    );
    builder.push(path("a.b"), file(1, 1)).unwrap();
    assert_eq!(builder.count(), 2);
    let built = builder.finish().unwrap();
    assert_eq!(
        built.file_changes,
        FileChanges::Inline(BTreeMap::from([
            (path("a/b"), file(1, 1)),
            (path("a.b"), file(1, 1)),
        ]))
    );
}

#[test]
fn the_builder_runs_the_rules_of_changesets() {
    let mut builder = FileChangesBuilder::new(&[parent(1)], |_| {});
    builder.push(path("a"), file(1, 1)).unwrap();
    assert_eq!(
        builder.push(path("a/b"), file(1, 1)),
        Err(BuildError::Changeset(ChangesetError::PathConflict {
            path: path("a"),
            descendant: path("a/b"),
        }))
    );
    let copy = |source| FileChange::Change {
        content: content(1),
        size: 1,
        kind: FileKind::Regular,
        copy_from: Some((path("x"), source)),
    };
    builder.push(path("b"), copy(parent(1))).unwrap();
    assert_eq!(
        builder.push(path("c"), copy(parent(2))),
        Err(BuildError::Changeset(ChangesetError::CopyFromNotParent {
            path: path("c")
        }))
    );
    // A deleted path may contain changes.
    let mut builder = FileChangesBuilder::new(&[], |_| {});
    builder.push(path("a"), FileChange::Delete).unwrap();
    builder.push(path("a/b"), file(1, 1)).unwrap();
}

#[test]
fn the_rules_run_on_a_stream_of_changes() {
    let mut rules = FileChangeRules::new(&[parent(1)]);
    rules.check(&path("a"), &FileChange::Delete).unwrap();
    rules.check(&path("a/b"), &file(1, 1)).unwrap();
    assert_eq!(
        rules.check(&path("a/b/c"), &file(1, 1)),
        Err(ChangesetError::PathConflict {
            path: path("a/b"),
            descendant: path("a/b/c"),
        })
    );
}

#[test]
fn a_long_list_is_read_back_whole() {
    let changes = generated(5_000);
    let (built, objects) = build(&changes);
    let top = top(&built.file_changes);
    // The top node comes last.
    assert_eq!(objects.last().unwrap().hash, top.hash());
    for object in &objects {
        assert_eq!(object.ty, ObjectType::FileChangeList);
        assert_eq!(object.hash, object.ty.hash(&object.bytes));
        assert!(object.bytes.len() <= 65_536);
        let decoded = FileChangeList::from_bytes(&object.bytes).unwrap();
        assert_eq!(
            decoded.to_bytes(),
            object.bytes,
            "every object decodes alone to itself"
        );
    }
    let store = store_of(&objects);
    assert_eq!(store.len(), objects.len(), "no object is given twice");

    assert_eq!(read_all(top, &store).unwrap(), changes);
    assert_eq!(built.file_changes.read(reader(&store)).unwrap(), changes);
    assert_eq!(
        changeset::check_file_changes(&[], top, reader(&store)),
        Ok(())
    );
    for (i, (path, change)) in changes.iter().enumerate() {
        if i % 97 == 0 {
            assert_eq!(
                changeset::lookup_file_change(top, path, reader(&store)),
                Ok(Some(change.clone()))
            );
        }
    }
    // Before the first change, between changes, past the last one.
    let absent = [
        "a".to_owned(),
        format!("d{:02}", 0),
        format!("d{:02}/f", 0),
        format!("d{:02}/f{:04}", 49, 5_000),
        format!("d{:02}/f{:04}", 50, 5_000),
        "z".to_owned(),
    ];
    for absent in &absent {
        assert_eq!(
            changeset::lookup_file_change(top, &path(absent), reader(&store)),
            Ok(None),
            "{absent:?}"
        );
    }

    // In a changeset.
    let mut cs = minimal();
    cs.file_changes = built.file_changes;
    assert_eq!(Changeset::from_bytes(&cs.to_bytes()), Ok(cs));
}

#[test]
fn the_check_runs_the_rules_with_the_parents_of_the_changeset() {
    // A copy from a parent: valid for its changeset, not for one with other parents.
    let mut changes = generated(5_000);
    let copied = nth_change(4_000).0;
    changes.insert(
        copied.clone(),
        FileChange::Change {
            content: content(1),
            size: 1,
            kind: FileKind::Regular,
            copy_from: Some((path("x"), parent(7))),
        },
    );
    let mut objects = Vec::new();
    let built = FileChanges::build(&[parent(7)], &changes, |object| objects.push(object)).unwrap();
    let store = store_of(&objects);
    let top = top(&built.file_changes);
    assert_eq!(
        changeset::check_file_changes(&[parent(7)], top, reader(&store)),
        Ok(())
    );
    assert_eq!(
        changeset::check_file_changes(&[parent(8)], top, reader(&store)),
        Err(ReadError::Rebuild(BuildError::Changeset(
            ChangesetError::CopyFromNotParent { path: copied }
        )))
    );
}

// Reading a layout that is wrong somewhere.

#[test]
fn a_top_node_of_level_zero_is_a_list_that_belongs_inline() {
    let mut store = Store::new();
    let node = put_node(&mut store, &FileChangeList::Changes(generated(10)));
    assert_eq!(
        read_all(node.node, &store),
        Err(ReadError::Layout {
            hash: node.node.hash(),
            error: LayoutError::Flat
        })
    );
}

#[test]
fn a_top_node_has_at_least_two_pointers() {
    let changes = generated(5_000);
    let (built, objects) = build(&changes);
    let mut store = store_of(&objects);
    let top_id = top(&built.file_changes);
    let FileChangeList::Pointers { pointers, .. } = node(&store, top_id) else {
        panic!("expected pointers");
    };
    let one = put_top(&mut store, 1, vec![pointers[0].clone()]);
    assert_eq!(
        read_all(one, &store),
        Err(ReadError::Layout {
            hash: one.hash(),
            error: LayoutError::TooFewPointers
        })
    );
}

#[test]
fn a_sharded_list_must_be_too_large_to_be_inline() {
    let (changes, _) = changes_to_first_cut();
    let mut store = Store::new();
    let first = put_node(
        &mut store,
        &FileChangeList::Changes(changes.into_iter().collect()),
    );
    let second = put_node(
        &mut store,
        &FileChangeList::Changes(BTreeMap::from([(path("z"), file(1, 1))])),
    );
    let top = put_top(&mut store, 1, vec![first, second]);
    let error = Err(ReadError::Layout {
        hash: top.hash(),
        error: LayoutError::Flat,
    });
    assert_eq!(read_all(top, &store), error);
    assert_eq!(
        changeset::check_file_changes(&[], top, reader(&store)),
        error.clone().map(|_| ())
    );
    // A lookup refuses it too, having read the top node only.
    let mut reads = 0;
    let found = changeset::lookup_file_change(top, &path("z"), |hash| {
        reads += 1;
        store.get(&hash).cloned()
    });
    assert_eq!(found, error.map(|_: Changes| None));
    assert_eq!(reads, 1);
}

#[test]
fn a_top_node_must_carry_more_than_the_limit_of_changes() {
    // The nodes below are not stored: a reader decides at the top node, which decodes alone,
    // since a node below the top may count so few changes.
    let top_with = |sizes: [u64; 2]| {
        let mut store = Store::new();
        let pointers = vec![
            pointer("a", 0x33, 1, sizes[0]),
            pointer("b", 0x34, 1, sizes[1]),
        ];
        let top = put_top(&mut store, 1, pointers);
        assert!(FileChangeList::from_bytes(&store[&top.hash()]).is_ok());
        (top, store)
    };
    let limit = LIMIT as u64;
    for sizes in [[limit - 43, 43], [0, limit], [43, 43]] {
        let (top, store) = top_with(sizes);
        let error = Err(ReadError::Layout {
            hash: top.hash(),
            error: LayoutError::Flat,
        });
        assert_eq!(read_all(top, &store), error, "{sizes:?}");
        assert_eq!(
            changeset::lookup_file_change(top, &path("a"), reader(&store)),
            error.map(|_: Changes| None)
        );
    }
    // Past the limit, the reader goes on to the first node, which is missing. The sum
    // saturates: sizes that would wrap around to less than the limit pass it.
    for sizes in [[limit - 42, 43], [u64::MAX, limit], [u64::MAX; 2]] {
        let (top, store) = top_with(sizes);
        let missing = Err(ReadError::Missing(Hash::from_bytes([0x33; 32])));
        assert_eq!(read_all(top, &store), missing, "{sizes:?}");
        assert_eq!(
            changeset::lookup_file_change(top, &path("a"), reader(&store)),
            missing.map(|_: Changes| None)
        );
    }
}

#[test]
fn a_pointer_must_carry_the_count_and_size_of_its_node() {
    let (built, objects) = build(&generated(5_000));
    let mut store = store_of(&objects);
    let FileChangeList::Pointers { level, pointers } = node(&store, top(&built.file_changes))
    else {
        panic!("expected pointers");
    };
    assert_eq!(
        level.get(),
        1,
        "the test expects a top node above the leaves"
    );
    for edit in [
        |p: &mut FileChangePointer| p.count += 1,
        |p: &mut FileChangePointer| p.entries_size += 1,
        |p: &mut FileChangePointer| p.entries_size -= 1,
    ] {
        let mut tampered = pointers.clone();
        edit(&mut tampered[1]);
        let id = put_top(&mut store, level.get(), tampered);
        assert_eq!(
            read_all(id, &store),
            Err(ReadError::Layout {
                hash: pointers[1].node.hash(),
                error: LayoutError::Totals
            })
        );
        assert!(changeset::check_file_changes(&[], id, reader(&store)).is_err());
    }
}

#[test]
fn a_pointer_to_a_node_of_pointers_must_carry_the_size_below_it() {
    let (built, objects) = build(&long_paths(3_000));
    let mut store = store_of(&objects);
    let FileChangeList::Pointers { level, pointers } = node(&store, top(&built.file_changes))
    else {
        panic!("expected pointers");
    };
    assert!(level.get() >= 2);
    let FileChangeList::Pointers {
        pointers: below, ..
    } = node(&store, pointers[1].node)
    else {
        panic!("expected a node of pointers");
    };
    let sum: u64 = below.iter().map(|pointer| pointer.entries_size).sum();
    assert_eq!(pointers[1].entries_size, sum);
    for size in [sum - 1, sum + 1] {
        let mut tampered = pointers.clone();
        tampered[1].entries_size = size;
        let id = put_top(&mut store, level.get(), tampered);
        let error = Err(ReadError::Layout {
            hash: pointers[1].node.hash(),
            error: LayoutError::Totals,
        });
        assert_eq!(read_all(id, &store), error);
        // A lookup through that pointer sees it too.
        assert_eq!(
            changeset::lookup_file_change(id, &below[0].first, reader(&store)),
            error.map(|_: Changes| None)
        );
    }
}

#[test]
fn every_node_but_the_last_of_its_level_must_be_closed() {
    let (built, objects) = build(&generated(5_000));
    let mut store = store_of(&objects);
    let FileChangeList::Pointers { level, pointers } = node(&store, top(&built.file_changes))
    else {
        panic!("expected pointers");
    };
    assert_eq!(
        level.get(),
        1,
        "the test expects a top node above the leaves"
    );
    let changes_of = |store: &Store, id| match node(store, id) {
        FileChangeList::Changes(changes) => changes,
        FileChangeList::Pointers { .. } => panic!("expected changes"),
    };
    let mut first = changes_of(&store, pointers[1].node);
    let mut second = changes_of(&store, pointers[2].node);
    let (moved, change) = first.pop_last().unwrap();
    second.insert(moved, change);
    let mut tampered = pointers.clone();
    tampered[1] = put_node(&mut store, &FileChangeList::Changes(first));
    tampered[2] = put_node(&mut store, &FileChangeList::Changes(second));
    let id = put_top(&mut store, 1, tampered.clone());
    assert_eq!(
        read_all(id, &store),
        Err(ReadError::Layout {
            hash: tampered[1].node.hash(),
            error: LayoutError::NotClosed
        })
    );
}

// The builder against the rule as its definition reads.

/// The nodes of one level, as ranges of positions, cut by the rule written out from its
/// definition, with the boundary hash computed with `blake3` itself.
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
        let threshold = (u64::MAX / 8_192) * (key.len() as u64 + 40);
        let forced = size > 65_472 - 8_320;
        let natural = size >= 2_048 && (level == 0 || count >= 2) && hash < threshold;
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

/// Builds `changes` level by level, from the definition: what the changeset holds, and the
/// objects.
fn build_by_definition(changes: &Changes) -> (FileChanges, Store) {
    let mut store = Store::new();
    let size: usize = changes
        .iter()
        .map(|(path, change)| changeset::file_change_size(path, change))
        .sum();
    if size <= 65_472 {
        return (FileChanges::Inline(changes.clone()), store);
    }
    let entries: Vec<(RepoPath, FileChange)> = changes.clone().into_iter().collect();
    let items: Vec<_> = entries
        .iter()
        .map(|(path, change)| {
            let size = changeset::file_change_size(path, change);
            (path.as_str().as_bytes().to_vec(), size)
        })
        .collect();
    let mut pointers: Vec<FileChangePointer> = cuts_by_definition(0, &items)
        .into_iter()
        .map(|range| {
            let node = FileChangeList::Changes(entries[range].iter().cloned().collect());
            put_node(&mut store, &node)
        })
        .collect();
    for number in 1..=u8::MAX {
        let items: Vec<_> = pointers
            .iter()
            .map(|pointer| (pointer.first.as_str().as_bytes().to_vec(), pointer.size()))
            .collect();
        let nodes = cuts_by_definition(number, &items);
        if nodes.len() == 1 {
            let top = put_top(&mut store, number, pointers);
            return (FileChanges::Sharded(top), store);
        }
        pointers = nodes
            .into_iter()
            .map(|range| {
                let node = FileChangeList::Pointers {
                    level: level(number),
                    pointers: pointers[range].to_vec(),
                };
                put_node(&mut store, &node)
            })
            .collect();
    }
    panic!("more than 255 levels");
}

/// A list of `n` changes with paths of about 1,000 bytes, to make lists deep with few
/// changes.
fn long_paths(n: u32) -> Changes {
    let tail = "x".repeat(250);
    (0..n)
        .map(|i| {
            let text = format!("{i:06}/{tail}/{tail}/{tail}/{tail}");
            (path(&text), nth_change(i).1)
        })
        .collect()
}

#[test]
fn the_builder_gives_the_layout_of_the_definition() {
    for (changes, levels) in [
        (generated(100), None),
        (generated(5_000), Some(2)),
        (long_paths(3_000), Some(5)),
    ] {
        let (built, objects) = build(&changes);
        let (expected, expected_store) = build_by_definition(&changes);
        assert_eq!(built.file_changes, expected);
        assert_eq!(store_of(&objects), expected_store);
        if let Some(levels) = levels {
            assert_eq!(depth(&expected_store, top(&expected)), levels);
        }
    }
}

// The layout is part of the format.

#[test]
fn the_layout_of_a_generated_list_is_frozen() {
    let changes = generated(5_000);
    let (built, objects) = build(&changes);
    let store = store_of(&objects);
    let top = top(&built.file_changes);
    // If one of these changes, the rule or an encoding changed: a format break.
    assert_eq!(
        top.to_string(),
        "caeb22335fce333daa6c316262b61f83fa5337cac4862b19899e93b251137aca"
    );
    assert_eq!(objects.len(), 22);
    assert_eq!(depth(&store, top), 2);
    assert_eq!(
        built.patch_id.to_string(),
        "6b938a9745b6b314ba3b98214593a6649475e0c03f0addec3d648169b6cfdf57"
    );
    assert_eq!(read_all(top, &store).unwrap(), changes);
}
