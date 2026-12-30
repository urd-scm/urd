//! The patch id of a changeset: what it does to its files, wherever it sits in history.
//!
//! A clean rebase keeps it, copies included, inline or sharded: a copy names its source by
//! the parent's place, not by the parent's id. Any change to a file gives another. The
//! builder, the changeset read whole and the reader that waits on a store agree, and the
//! bytes it hashes are frozen.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{self, Future};
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use proptest::prelude::*;
use urd_types::Hash;
use urd_types::changeset::{
    BuiltFileChanges, Changeset, FileChange, FileChangeRules, FileChanges, FileKind, Person,
    Timestamp,
};
use urd_types::id::{ChangesetId, ConflictId, ContentId, PatchId};
use urd_types::object::Object;
use urd_types::path::RepoPath;
use urd_types::shard::{Fetch, NewObject, ReadError};

type Changes = BTreeMap<RepoPath, FileChange>;
type Store = BTreeMap<Hash, Vec<u8>>;

/// Parses hex bytes, ignoring spaces. `{xx*n}` stands for the byte `xx` repeated `n` times.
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

fn id(byte: u8) -> ChangesetId {
    ChangesetId::from_hash(Hash::from_bytes([byte; 32]))
}

fn content(byte: u8) -> ContentId {
    ContentId::from_hash(Hash::from_bytes([byte; 32]))
}

fn file(byte: u8, size: u64) -> FileChange {
    FileChange::Change {
        content: content(byte),
        size,
        kind: FileKind::Regular,
        copy_from: None,
    }
}

fn copy(byte: u8, size: u64, from: &str, source: ChangesetId) -> FileChange {
    FileChange::Change {
        content: content(byte),
        size,
        kind: FileKind::Regular,
        copy_from: Some((path(from), source)),
    }
}

/// A changeset of `parents` with the changes `file_changes`, by "A <a@x>" at the epoch.
fn changeset(parents: &[ChangesetId], file_changes: FileChanges) -> Changeset {
    let mut cs = Changeset::new(
        Person {
            name: "A".to_owned(),
            email: "a@x".to_owned(),
        },
        Timestamp {
            millis: 0,
            offset_minutes: 0,
        },
    );
    cs.parents = parents.to_vec();
    cs.file_changes = file_changes;
    cs
}

/// `changes` with the source of each copy moved from the parent at its place among `from`
/// to the parent at the same place among `to`: what a clean rebase onto `to` gives.
fn rebased(changes: &Changes, from: &[ChangesetId], to: &[ChangesetId]) -> Changes {
    changes
        .iter()
        .map(|(path, change)| {
            let change = match change {
                FileChange::Change {
                    content,
                    size,
                    kind,
                    copy_from: Some((source_path, source)),
                } => {
                    let place = from.iter().position(|p| p == source).unwrap();
                    FileChange::Change {
                        content: *content,
                        size: *size,
                        kind: *kind,
                        copy_from: Some((source_path.clone(), to[place])),
                    }
                }
                other => other.clone(),
            };
            (path.clone(), change)
        })
        .collect()
}

/// Builds `changes` for a changeset of `parents`; the result, and the objects by hash.
fn build(parents: &[ChangesetId], changes: &Changes) -> (BuiltFileChanges, Store) {
    let mut objects: Vec<NewObject> = Vec::new();
    let built = FileChanges::build(parents, changes, |object| objects.push(object)).unwrap();
    let store = objects
        .into_iter()
        .map(|object| (object.hash, object.bytes))
        .collect();
    (built, store)
}

fn reader(store: &Store) -> impl FnMut(Hash) -> Option<Vec<u8>> + '_ {
    |hash| store.get(&hash).cloned()
}

/// A store that answers at once, through [`Fetch`].
struct MapFetch<'a>(&'a Store);

impl Fetch for MapFetch<'_> {
    type Error = Infallible;

    fn fetch(
        &mut self,
        hash: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Infallible>> + Send {
        future::ready(Ok(self.0.get(&hash).cloned()))
    }
}

/// The output of a future that never waits.
fn now<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("a reader waited on a store that is always ready"),
    }
}

/// The patch id of the changeset of `parents` that builds `changes`, every way it is had:
/// the builder's, the changeset's, its list's, and the reader's that waits on a store. All
/// must agree.
fn patch_id(parents: &[ChangesetId], changes: &Changes) -> PatchId {
    let (built, store) = build(parents, changes);
    let cs = changeset(parents, built.file_changes.clone());
    assert_eq!(
        cs.patch_id(reader(&store)),
        Ok(built.patch_id),
        "the changeset's"
    );
    assert_eq!(
        cs.file_changes.patch_id(parents, reader(&store)),
        Ok(built.patch_id),
        "the list's"
    );
    let waited = now(cs.patch_id_async(MapFetch(&store)));
    assert_eq!(waited.ok(), Some(built.patch_id), "the reader's that waits");
    built.patch_id
}

/// The `i`-th change of the long lists: a file `d<i / 100>/f<i>`, every seventh copied from
/// `f<i - 1>` of the parent at `i % parents`, every eleventh a deletion.
fn nth_change(i: u32, parents: &[ChangesetId]) -> (RepoPath, FileChange) {
    let change = if i % 11 == 10 {
        FileChange::Delete
    } else {
        let copy_from = (i % 7 == 6 && !parents.is_empty()).then(|| {
            let place = usize::try_from(i).unwrap() % parents.len();
            (path(&format!("d/f{}", i - 1)), parents[place])
        });
        FileChange::Change {
            content: ContentId::of(&i.to_le_bytes()),
            size: u64::from(i),
            kind: FileKind::Regular,
            copy_from,
        }
    };
    (path(&format!("d{:02}/f{i:04}", i / 100)), change)
}

/// A long list of `n` changes, for a changeset of `parents`: sharded past a few hundred.
fn long(n: u32, parents: &[ChangesetId]) -> Changes {
    (0..n).map(|i| nth_change(i, parents)).collect()
}

// The laws, on lists of any shape.

fn any_path() -> impl Strategy<Value = RepoPath> {
    "[a-d]{1,3}(/[a-d]{1,3}){0,2}".prop_map(|s| RepoPath::new(s).unwrap())
}

/// A change, copied from a path of the parent at a place below `parents`, or not; a
/// deletion; or a conflict.
fn any_change(parents: usize) -> impl Strategy<Value = (FileChange, usize)> {
    let kind = prop_oneof![
        Just(FileKind::Regular),
        Just(FileKind::Executable),
        Just(FileKind::Symlink)
    ];
    let copy = prop::option::of((any_path(), 0..parents));
    prop_oneof![
        4 => (any::<[u8; 32]>(), any::<u64>(), kind, copy).prop_map(|(h, size, kind, copy)| {
            let place = copy.as_ref().map_or(0, |(_, place)| *place);
            let change = FileChange::Change {
                content: ContentId::from_hash(Hash::from_bytes(h)),
                size,
                kind,
                copy_from: copy.map(|(path, place)| (path, id(u8::try_from(place).unwrap()))),
            };
            (change, place)
        }),
        1 => Just((FileChange::Delete, 0)),
        1 => any::<[u8; 32]>().prop_map(|h| {
            let conflict = ConflictId::from_hash(Hash::from_bytes(h));
            (FileChange::Conflict { conflict }, 0)
        }),
    ]
}

/// Lists of changes that obey the rules of a changeset whose parents are `id(0)` to
/// `id(parents - 1)`: a path inside a changed path is dropped, unless the outer one is
/// deleted.
fn any_changes(parents: usize, max: usize) -> impl Strategy<Value = Changes> {
    prop::collection::btree_map(any_path(), any_change(parents), 1..max).prop_map(|map| {
        let mut kept: Vec<(RepoPath, FileChange)> = Vec::new();
        for (path, (change, _)) in map {
            if let Some((outer, outer_change)) = kept.last()
                && *outer_change != FileChange::Delete
                && outer.is_ancestor_of(&path)
            {
                continue;
            }
            kept.push((path, change));
        }
        kept.into_iter().collect()
    })
}

/// The parents `id(0)` to `id(n - 1)`, and others for a rebase, as many.
fn parents_and_others(n: usize) -> (Vec<ChangesetId>, Vec<ChangesetId>) {
    let ids = |start: usize| -> Vec<ChangesetId> {
        (start..start + n)
            .map(|byte| id(u8::try_from(byte).unwrap()))
            .collect()
    };
    (ids(0), ids(100))
}

/// Whether `changes` obey the rules of a changeset whose parents are `parents`.
fn obeys_the_rules(parents: &[ChangesetId], changes: &Changes) -> bool {
    let mut rules = FileChangeRules::new(parents);
    changes
        .iter()
        .all(|(path, change)| rules.check(path, change).is_ok())
}

/// One edit of a file of a list.
#[derive(Clone, Debug)]
enum Edit {
    /// Its contents.
    Content,
    /// Its size.
    Size,
    /// Its kind.
    Kind,
    /// The path it is copied from; made a copy if it was not.
    CopyPath,
    /// The parent it is copied from, for a changeset of two parents; made a copy if it was
    /// not.
    CopyParent,
    /// No longer a copy, if it was one; else deleted.
    Uncopied,
    /// A deletion made a file, a file a deletion.
    Deleted,
    /// Another path holds it: one that sorts after every path the lists have.
    Moved,
    /// Left out of the list.
    Dropped,
}

fn any_edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        Just(Edit::Content),
        Just(Edit::Size),
        Just(Edit::Kind),
        Just(Edit::CopyPath),
        Just(Edit::CopyParent),
        Just(Edit::Uncopied),
        Just(Edit::Deleted),
        Just(Edit::Moved),
        Just(Edit::Dropped),
    ]
}

/// `changes`, a list for a changeset whose parents are `parents`, with `edit` made to the
/// change at the place `at`.
fn edited(changes: &Changes, parents: &[ChangesetId], at: usize, edit: &Edit) -> Changes {
    let mut changes = changes.clone();
    let path = changes.keys().nth(at).unwrap().clone();
    let change = changes.remove(&path).unwrap();
    let other_parent = |source: &ChangesetId| {
        if *source == parents[0] {
            parents[1]
        } else {
            parents[0]
        }
    };
    let (path, change) = match (edit, change) {
        (Edit::Dropped, _) => return changes,
        (Edit::Moved, change) => (RepoPath::new("zz/moved").unwrap(), change),
        (_, FileChange::Delete | FileChange::Conflict { .. }) => (path, file(0, 0)),
        (
            Edit::Deleted | Edit::Uncopied,
            FileChange::Change {
                copy_from: None, ..
            },
        )
        | (Edit::Deleted, FileChange::Change { .. }) => (path, FileChange::Delete),
        (
            edit,
            FileChange::Change {
                content,
                size,
                kind,
                copy_from,
            },
        ) => {
            let (content, size, kind, copy_from) = match edit {
                Edit::Content => {
                    let mut bytes = *content.hash().as_bytes();
                    bytes[0] ^= 1;
                    (
                        ContentId::from_hash(Hash::from_bytes(bytes)),
                        size,
                        kind,
                        copy_from,
                    )
                }
                Edit::Size => (content, size ^ 1, kind, copy_from),
                Edit::Kind => {
                    let kind = match kind {
                        FileKind::Regular => FileKind::Executable,
                        FileKind::Executable => FileKind::Symlink,
                        FileKind::Symlink => FileKind::Regular,
                    };
                    (content, size, kind, copy_from)
                }
                Edit::CopyPath => {
                    let copy_from = match copy_from {
                        Some((from, source)) => Some((
                            RepoPath::new(format!("{}x", from.as_str())).unwrap(),
                            source,
                        )),
                        None => Some((RepoPath::new("zz/source").unwrap(), parents[0])),
                    };
                    (content, size, kind, copy_from)
                }
                Edit::CopyParent => {
                    let copy_from = match copy_from {
                        Some((from, source)) => Some((from, other_parent(&source))),
                        None => Some((RepoPath::new("zz/source").unwrap(), parents[1])),
                    };
                    (content, size, kind, copy_from)
                }
                Edit::Uncopied => (content, size, kind, None),
                Edit::Deleted | Edit::Moved | Edit::Dropped => unreachable!("handled above"),
            };
            (
                path,
                FileChange::Change {
                    content,
                    size,
                    kind,
                    copy_from,
                },
            )
        }
    };
    changes.insert(path, change);
    changes
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// A clean rebase: the same changes onto other parents, each copy from the parent at
    /// the same place. The changeset's id changes, its patch id does not.
    #[test]
    fn a_clean_rebase_keeps_the_patch_id(
        (n, changes) in (1..=3usize).prop_flat_map(|n| (Just(n), any_changes(n, 24))),
    ) {
        let (parents, others) = parents_and_others(n);
        let moved = rebased(&changes, &parents, &others);
        let before = patch_id(&parents, &changes);
        let after = patch_id(&others, &moved);
        prop_assert_eq!(before, after);
        let (built, _) = build(&parents, &changes);
        let (rebuilt, _) = build(&others, &moved);
        prop_assert_ne!(
            changeset(&parents, built.file_changes).id(),
            changeset(&others, rebuilt.file_changes).id()
        );
    }

    /// Any change to a file: its contents, size, kind, the path or parent it is copied
    /// from, whether it is a copy, deleted or not, at another path, or left out.
    #[test]
    fn any_change_to_a_file_breaks_the_patch_id(
        changes in any_changes(2, 24),
        at in any::<prop::sample::Index>(),
        edit in any_edit(),
    ) {
        let (parents, _) = parents_and_others(2);
        let other = edited(&changes, &parents, at.index(changes.len()), &edit);
        prop_assume!(other != changes);
        // A deletion made a file may now hold the paths below it: such a list is no list.
        prop_assume!(obeys_the_rules(&parents, &other));
        prop_assert_ne!(patch_id(&parents, &changes), patch_id(&parents, &other));
    }

    /// An inline list: the hash of the list as a changeset holds it, each copy's source by
    /// its parent's place.
    #[test]
    fn the_patch_id_of_an_inline_list_is_the_hash_of_its_items(
        (n, changes) in (1..=3usize).prop_flat_map(|n| (Just(n), any_changes(n, 24))),
    ) {
        let (parents, _) = parents_and_others(n);
        let mut bytes = head(4, changes.len() as u64);
        for (path, change) in &changes {
            bytes.extend(item(&parents, path, change));
        }
        prop_assert_eq!(patch_id(&parents, &changes), PatchId::of(&bytes));
    }
}

#[test]
fn a_clean_rebase_of_a_sharded_list_keeps_the_patch_id() {
    for n in 1..=2 {
        let (parents, others) = parents_and_others(n);
        let changes = long(3_000, &parents);
        let moved = rebased(&changes, &parents, &others);
        let (built, _) = build(&parents, &changes);
        let (rebuilt, _) = build(&others, &moved);
        let (FileChanges::Sharded(top), FileChanges::Sharded(other_top)) =
            (&built.file_changes, &rebuilt.file_changes)
        else {
            panic!("a list of 3,000 changes is sharded");
        };
        // The nodes name the parents of the copies: they differ.
        assert_ne!(top, other_top);
        assert_eq!(patch_id(&parents, &changes), patch_id(&others, &moved));
    }
}

#[test]
fn any_change_to_a_file_of_a_sharded_list_breaks_the_patch_id() {
    let (parents, _) = parents_and_others(2);
    let changes = long(3_000, &parents);
    let base = patch_id(&parents, &changes);
    for edit in [
        Edit::Content,
        Edit::Size,
        Edit::Kind,
        Edit::CopyPath,
        Edit::CopyParent,
        Edit::Uncopied,
        Edit::Deleted,
        Edit::Moved,
        Edit::Dropped,
    ] {
        for at in [0, 6, 1_500, 2_999] {
            let other = edited(&changes, &parents, at, &edit);
            assert_ne!(other, changes, "{edit:?} at {at}");
            assert_ne!(patch_id(&parents, &other), base, "{edit:?} at {at}");
        }
    }
}

#[test]
fn a_copy_names_its_parent_by_its_place() {
    let changes = |source| -> Changes { [(path("b"), copy(1, 2, "a", source))].into() };
    // The same copy, from the first parent, in a changeset of one parent and of two: the
    // second parent is not named.
    assert_eq!(
        patch_id(&[id(1)], &changes(id(1))),
        patch_id(&[id(2), id(3)], &changes(id(2)))
    );
    // From the first parent, then from the second, of the same parents: another patch.
    assert_ne!(
        patch_id(&[id(1), id(2)], &changes(id(1))),
        patch_id(&[id(1), id(2)], &changes(id(2)))
    );
    // Parents in another order: a copy from the same parent, at another place.
    assert_ne!(
        patch_id(&[id(1), id(2)], &changes(id(2))),
        patch_id(&[id(2), id(1)], &changes(id(2)))
    );
}

// The bytes hashed, frozen.

#[test]
fn the_patch_id_of_an_inline_list_is_the_hash_of_its_encoding_with_each_copy_by_place() {
    let parents = [id(0xaa), id(0xbb)];
    let changes: Changes = [
        (path("a"), file(0x22, 5)),
        (path("b"), FileChange::Delete),
        (path("c"), copy(0x33, 7, "a", id(0xbb))),
    ]
    .into();
    let expected = PatchId::of(&hex("83 \
         82 6161 a3 00 5820 {22*32} 01 05 02 00 \
         82 6162 a0 \
         82 6163 a4 00 5820 {33*32} 01 07 02 00 03 82 6161 01"));
    assert_eq!(patch_id(&parents, &changes), expected);
    // Without a copy, the hash of the list as the changeset holds it, as it always was.
    let plain: Changes = [(path("a"), file(0x22, 5)), (path("b"), FileChange::Delete)].into();
    let cs = changeset(&parents, FileChanges::Inline(plain.clone()));
    let held = hex("82 82 6161 a3 00 5820 {22*32} 01 05 02 00 82 6162 a0");
    assert_eq!(cs.patch_id(|_| None), Ok(PatchId::of(&held)));
    assert_eq!(patch_id(&parents, &plain), PatchId::of(&held));
    assert_eq!(patch_id(&[], &Changes::new()), PatchId::of(&[0x80]));
    // Frozen: if this changes, the definition changed.
    assert_eq!(
        expected.to_string(),
        "50da713644ad0154871fe7d0549733efc35908f9e8da60fc30af465ca68cd6ba"
    );
}

#[test]
fn a_copy_whose_source_is_not_a_parent_is_hashed_with_its_id() {
    // A changeset that breaks the rule, which no store holds: still a patch id, the hash of
    // the list as it is.
    let changes: Changes = [(path("c"), copy(0x33, 7, "a", id(0xcc)))].into();
    let cs = changeset(&[id(0xaa)], FileChanges::Inline(changes));
    let expected = PatchId::of(&hex(
        "81 82 6163 a4 00 5820 {33*32} 01 07 02 00 03 82 6161 5820 {cc*32}",
    ));
    assert_eq!(cs.patch_id(|_| None), Ok(expected));
}

#[test]
fn the_patch_id_of_a_sharded_list_is_the_hash_of_its_changes_after_the_tag_of_its_nodes() {
    let parents = [id(0xaa)];
    let changes = long(3_000, &parents);
    let (built, store) = build(&parents, &changes);
    assert!(matches!(built.file_changes, FileChanges::Sharded(_)));
    // The changes one after the other, each as an inline list writes it, a copy's source
    // by its place: the byte 0x11 first, the tag of a node, which no list starts with.
    let mut bytes = vec![0x11];
    for (path, change) in &changes {
        bytes.extend_from_slice(&item(&parents, path, change));
    }
    assert_eq!(patch_id(&parents, &changes), PatchId::of(&bytes));
    // Frozen: if this changes, the definition changed.
    assert_eq!(
        built.patch_id.to_string(),
        "8cc92367f1c98a154754043e82ddbea15f51500c1006230e2b633ecab311eef2"
    );
    let top = match built.file_changes {
        FileChanges::Sharded(top) => top,
        FileChanges::Inline(_) => unreachable!(),
    };
    // Without its nodes, or with other bytes for them, there is no patch id.
    let cs = changeset(&parents, built.file_changes.clone());
    assert_eq!(cs.patch_id(|_| None), Err(ReadError::Missing(top.hash())));
    assert_eq!(
        cs.patch_id(|_| Some(b"other".to_vec())),
        Err(ReadError::WrongHash(top.hash()))
    );
    let _ = store;
}

// A writer of the items hashed, apart from the crate's: canonical CBOR by hand.

/// The head of a CBOR item of major type `major` and argument `n`.
fn head(major: u8, n: u64) -> Vec<u8> {
    let major = major << 5;
    match n {
        0..=23 => vec![major | u8::try_from(n).unwrap()],
        24..=0xff => vec![major | 0x18, u8::try_from(n).unwrap()],
        0x100..=0xffff => [
            vec![major | 0x19],
            u16::try_from(n).unwrap().to_be_bytes().to_vec(),
        ]
        .concat(),
        0x1_0000..=0xffff_ffff => [
            vec![major | 0x1a],
            u32::try_from(n).unwrap().to_be_bytes().to_vec(),
        ]
        .concat(),
        _ => [vec![major | 0x1b], n.to_be_bytes().to_vec()].concat(),
    }
}

fn text(s: &str) -> Vec<u8> {
    [head(3, s.len() as u64), s.as_bytes().to_vec()].concat()
}

fn bytes32(hash: Hash) -> Vec<u8> {
    [head(2, 32), hash.as_bytes().to_vec()].concat()
}

/// The item `[path, change]` a patch id hashes, for a changeset of `parents`: a copy's
/// source by its parent's place.
fn item(parents: &[ChangesetId], path: &RepoPath, change: &FileChange) -> Vec<u8> {
    let change = match change {
        FileChange::Delete => head(5, 0),
        FileChange::Conflict { conflict } => {
            [head(5, 1), head(0, 4), bytes32(conflict.hash())].concat()
        }
        FileChange::Change {
            content,
            size,
            kind,
            copy_from,
        } => {
            let kind = match kind {
                FileKind::Regular => 0,
                FileKind::Executable => 1,
                FileKind::Symlink => 2,
            };
            let mut out = head(5, if copy_from.is_some() { 4 } else { 3 });
            out.extend(head(0, 0));
            out.extend(bytes32(content.hash()));
            out.extend(head(0, 1));
            out.extend(head(0, *size));
            out.extend(head(0, 2));
            out.extend(head(0, kind));
            if let Some((from, source)) = copy_from {
                let place = parents.iter().position(|p| p == source).unwrap();
                out.extend(head(0, 3));
                out.extend(head(4, 2));
                out.extend(text(from.as_str()));
                out.extend(head(0, place as u64));
            }
            out
        }
    };
    [head(4, 2), text(path.as_str()), change].concat()
}
