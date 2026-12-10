//! The repository in memory on its own: what it is filled with is what it gives.
//! (`agree.rs` shows that it answers as git does.)

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use urd_git::oid::{Kind, oid};
use urd_import::memory::MemoryRepository;
use urd_import::source::{CommitParents, Head, Object, ObjectReader, Reference, Repository};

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
