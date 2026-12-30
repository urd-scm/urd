//! The repository in memory on its own: what it is filled with is what it gives.
//! (`agree.rs` shows that it answers as git does.)

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::collections::BTreeSet;

use proptest::collection::vec;
use proptest::prelude::*;
use urd_git::oid::{Kind, Oid, oid};
use urd_import::memory::MemoryRepository;
use urd_import::source::{CommitParents, Head, Object, ObjectReader, Reference, Repository};

/// A history: for each commit, the indexes of its parents among the commits before it
/// (any, so merges, octopus merges and several roots come up).
fn histories() -> impl Strategy<Value = Vec<Vec<usize>>> {
    vec(vec(any::<prop::sample::Index>(), 0..4), 1..40).prop_map(|commits| {
        commits
            .into_iter()
            .enumerate()
            .map(|(at, parents)| {
                let mut parents: Vec<usize> = if at == 0 {
                    Vec::new()
                } else {
                    parents.iter().map(|index| index.index(at)).collect()
                };
                parents.sort_unstable();
                parents.dedup();
                parents
            })
            .collect()
    })
}

/// The repository of `history`, and the id of each of its commits.
fn repository(history: &[Vec<usize>]) -> (MemoryRepository, Vec<Oid>) {
    let mut memory = MemoryRepository::new();
    let tree = memory.insert(Kind::Tree, Vec::new()).unwrap();
    let mut ids: Vec<Oid> = Vec::new();
    for (at, parents) in history.iter().enumerate() {
        let mut bytes = format!("tree {tree}\n");
        for &parent in parents {
            bytes.push_str("parent ");
            bytes.push_str(&ids[parent].to_string());
            bytes.push('\n');
        }
        bytes.push_str("author A <a@x> 1 +0000\ncommitter A <a@x> 1 +0000\n\n");
        bytes.push_str(&at.to_string());
        ids.push(memory.insert(Kind::Commit, bytes).unwrap());
    }
    (memory, ids)
}

/// The commits reachable from `from`, by their indexes.
fn reachable(history: &[Vec<usize>], from: &[usize]) -> BTreeSet<usize> {
    let mut seen = BTreeSet::new();
    let mut stack = from.to_vec();
    while let Some(at) = stack.pop() {
        if seen.insert(at) {
            stack.extend(&history[at]);
        }
    }
    seen
}

proptest! {
    #[test]
    fn a_walk_gives_parents_first_exactly_what_is_reachable_once(
        history in histories(),
        reach in vec(any::<prop::sample::Index>(), 0..4),
        leave_out in vec(any::<prop::sample::Index>(), 0..3),
    ) {
        let (memory, ids) = repository(&history);
        let reach: Vec<usize> = reach.iter().map(|index| index.index(history.len())).collect();
        let leave_out: Vec<usize> = leave_out.iter().map(|index| index.index(history.len())).collect();
        let walk: Vec<CommitParents> = memory
            .commits(
                &reach.iter().map(|&at| ids[at]).collect::<Vec<_>>(),
                &leave_out.iter().map(|&at| ids[at]).collect::<Vec<_>>(),
            )
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let mut given = BTreeSet::new();
        for commit in &walk {
            let at = ids.iter().position(|&id| id == commit.id).unwrap();
            let parents: Vec<Oid> = history[at].iter().map(|&parent| ids[parent]).collect();
            prop_assert_eq!(&commit.parents, &parents);
            for parent in &history[at] {
                // Every parent that the walk gives comes before.
                prop_assert!(
                    given.contains(parent) || !walk.iter().any(|c| c.id == ids[*parent]),
                    "commit {} before its parent {}", at, parent
                );
            }
            prop_assert!(given.insert(at), "commit {} twice", at);
        }
        let expected: BTreeSet<usize> = reachable(&history, &reach)
            .difference(&reachable(&history, &leave_out))
            .copied()
            .collect();
        prop_assert_eq!(given, expected);
    }
}

#[test]
fn an_object_is_put_by_its_bytes_and_read_by_its_id() {
    let mut memory = MemoryRepository::new();
    let id = memory.insert(Kind::Blob, b"hello\n".to_vec()).unwrap();
    assert_eq!(id, oid(Kind::Blob, b"hello\n").unwrap());
    // Putting it again changes nothing.
    assert_eq!(memory.insert(Kind::Blob, b"hello\n".to_vec()).unwrap(), id);
    let mut reader = memory.reader().unwrap();
    assert_eq!(
        reader.read(id, u64::MAX).unwrap(),
        Some(Object {
            kind: Kind::Blob,
            size: 6,
            bytes: Some(b"hello\n".to_vec())
        })
    );
    assert_eq!(
        reader.read(id, 5).unwrap(),
        Some(Object {
            kind: Kind::Blob,
            size: 6,
            bytes: None
        })
    );
    assert_eq!(
        reader
            .read(oid(Kind::Tree, b"hello\n").unwrap(), 0)
            .unwrap(),
        None
    );
}

#[test]
fn a_repository_that_lies_is_caught_by_a_reader_that_checks_only() {
    let mut memory = MemoryRepository::new();
    let good = memory.insert(Kind::Blob, b"good\n".to_vec()).unwrap();
    let named = oid(Kind::Blob, b"the bytes the id was made from\n").unwrap();
    // Bytes under an id they do not have, as a pack that lies.
    memory.insert_under(named, Kind::Blob, b"other bytes\n".to_vec());
    let found = oid(Kind::Blob, b"other bytes\n").unwrap();
    let mut checked = memory.reader().unwrap();
    match checked.read(named, u64::MAX) {
        Err(urd_import::error::Error::HashMismatch { id, found: hashed }) => {
            assert_eq!((id, hashed), (named, found));
        }
        other => panic!("{other:?}"),
    }
    // The reader goes on, as one over git does.
    assert!(checked.read(good, u64::MAX).unwrap().is_some());
    // Over the limit, the bytes are not read, so not checked.
    assert_eq!(checked.read(named, 0).unwrap().unwrap().bytes, None);
    let mut unchecked = memory.unchecked_reader().unwrap();
    assert_eq!(
        unchecked.read(named, u64::MAX).unwrap().unwrap().bytes,
        Some(b"other bytes\n".to_vec())
    );
    // Opening one unchecked changes no other.
    assert!(memory.reader().unwrap().read(named, u64::MAX).is_err());
}

#[test]
fn a_reader_sees_the_repository_as_it_was_opened() {
    let mut memory = MemoryRepository::new();
    let first = memory.insert(Kind::Blob, b"first\n".to_vec()).unwrap();
    let mut reader = memory.reader().unwrap();
    let second = memory.insert(Kind::Blob, b"second\n".to_vec()).unwrap();
    assert!(reader.read(first, 0).unwrap().is_some());
    assert!(reader.read(second, 0).unwrap().is_none());
    assert!(memory.reader().unwrap().read(second, 0).unwrap().is_some());
}

#[test]
fn references_are_listed_by_name_with_their_tags_peeled() {
    let mut memory = MemoryRepository::new();
    let tree = memory.insert(Kind::Tree, Vec::new()).unwrap();
    let commit = memory
        .insert(
            Kind::Commit,
            format!("tree {tree}\nauthor A <a@x> 1 +0000\ncommitter A <a@x> 1 +0000\n\nm\n"),
        )
        .unwrap();
    let tag = memory
        .insert(
            Kind::Tag,
            format!("object {commit}\ntype commit\ntag v1\ntagger A <a@x> 1 +0000\n\nv1\n"),
        )
        .unwrap();
    let outer = memory
        .insert(
            Kind::Tag,
            format!("object {tag}\ntype tag\ntag v2\ntagger A <a@x> 1 +0000\n\nv2\n"),
        )
        .unwrap();
    memory.set_reference(b"refs/tags/v2".to_vec(), outer);
    memory.set_reference(b"refs/heads/main".to_vec(), commit);
    memory.set_reference(b"refs/heads/old".to_vec(), commit);
    memory.remove_reference(b"refs/heads/old");
    memory.set_symbolic_reference(
        b"refs/remotes/origin/HEAD".to_vec(),
        b"refs/heads/main".to_vec(),
    );
    memory.set_symbolic_reference(
        b"refs/remotes/origin/gone".to_vec(),
        b"refs/heads/none".to_vec(),
    );
    memory.set_head(Head::Symbolic(b"refs/heads/main".to_vec()));
    assert_eq!(
        memory.references().unwrap(),
        vec![
            Reference {
                name: b"refs/heads/main".to_vec(),
                target: commit,
                peeled: None,
                symbolic: None,
            },
            Reference {
                name: b"refs/remotes/origin/HEAD".to_vec(),
                target: commit,
                peeled: None,
                symbolic: Some(b"refs/heads/main".to_vec()),
            },
            Reference {
                name: b"refs/tags/v2".to_vec(),
                target: outer,
                peeled: Some(commit),
                symbolic: None,
            },
        ]
    );
    assert_eq!(
        memory.head().unwrap(),
        Head::Symbolic(b"refs/heads/main".to_vec())
    );
    let walk: Vec<CommitParents> = memory
        .commits(&[outer], &[])
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        walk,
        vec![CommitParents {
            id: commit,
            parents: Vec::new()
        }]
    );
}
