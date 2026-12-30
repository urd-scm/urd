//! A conflict in the tree of a changeset: its file change puts a conflict entry where a file
//! would be, which a deletion takes out and a file written replaces; nothing goes below it;
//! and git can't hold it, which the git tree says, naming its path.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use common::{File, History, changes, file, files, path, put, run, stored, writes};
use urd_derive::{DeriveError, GitTree, NoGitTree, Refusal, RootTree, derive};
use urd_store::{MemObjects, StoreFetch};
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::{ConflictId, TreeId};
use urd_types::tree::{Entry, Rollup, Tree};

fn as_entry(file: File) -> Entry {
    Entry::File {
        content: file.content,
        size: file.size,
        kind: file.kind,
    }
}

fn conflict(n: u8) -> ConflictId {
    ConflictId::of(&[n])
}

fn conflicted(n: u8) -> FileChange {
    FileChange::Conflict {
        conflict: conflict(n),
    }
}

/// The entry at `at` of the tree `root`, read through the store.
async fn entry(store: &MemObjects, root: TreeId, at: &str) -> Option<Entry> {
    let mut tree = Tree::read_async(root, StoreFetch::new(store))
        .await
        .unwrap();
    let names: Vec<&str> = at.split('/').collect();
    for (depth, name) in names.iter().enumerate() {
        let found = tree.get(name).copied();
        if depth + 1 == names.len() {
            return found;
        }
        match found {
            Some(Entry::Dir { tree: inner, .. }) => {
                tree = Tree::read_async(inner, StoreFetch::new(store))
                    .await
                    .unwrap();
            }
            _ => return None,
        }
    }
    None
}

async fn root(store: &MemObjects, id: urd_types::id::ChangesetId) -> TreeId {
    let RootTree(root) = derive::<RootTree, _>(store, id).await.unwrap();
    root
}

#[test]
fn a_conflict_change_puts_a_conflict_where_a_file_was() {
    run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let base = files([("a", file(1)), ("d/x", file(2))]);
        let c0 = history.commit(&[], &writes(&base)).await;
        let c1 = history
            .commit(
                &[c0],
                &changes([("a", conflicted(1)), ("d/y", conflicted(2))]),
            )
            .await;
        let tree = root(&store, c1).await;
        let at = |path| entry(&store, tree, path);
        assert_eq!(
            at("a").await,
            Some(Entry::Conflict {
                conflict: conflict(1)
            })
        );
        assert_eq!(
            at("d/y").await,
            Some(Entry::Conflict {
                conflict: conflict(2)
            })
        );
        // A conflict counts as a file of no bytes.
        let read = Tree::read_async(tree, StoreFetch::new(&store))
            .await
            .unwrap();
        assert_eq!(
            read.rollup(),
            Rollup {
                files: 3,
                dirs: 1,
                bytes: file(2).size,
            }
        );
    });
}

#[test]
fn a_conflict_is_taken_out_and_replaced_as_a_file_is() {
    run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let c0 = history
            .commit(&[], &changes([("a", conflicted(1)), ("b", conflicted(2))]))
            .await;
        let c1 = history
            .commit(
                &[c0],
                &changes([("a", FileChange::Delete), ("b", put(file(3)))]),
            )
            .await;
        let tree = root(&store, c1).await;
        assert_eq!(entry(&store, tree, "a").await, None);
        assert_eq!(entry(&store, tree, "b").await, Some(as_entry(file(3))));
    });
}

#[test]
fn a_conflict_replaces_a_directory_as_a_file_does() {
    run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let c0 = history
            .commit(&[], &writes(&files([("d/x", file(1)), ("d/e/y", file(2))])))
            .await;
        let c1 = history
            .commit(&[c0], &changes([("d", conflicted(1))]))
            .await;
        let tree = root(&store, c1).await;
        assert_eq!(
            entry(&store, tree, "d").await,
            Some(Entry::Conflict {
                conflict: conflict(1)
            })
        );
    });
}

#[test]
fn nothing_goes_below_a_conflict() {
    run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let c0 = history.commit(&[], &changes([("a", conflicted(1))])).await;
        let below = history
            .commit(&[c0], &changes([("a/b", put(file(2)))]))
            .await;
        let refused = derive::<RootTree, _>(&store, below).await.unwrap_err();
        assert!(
            matches!(
                &refused,
                DeriveError::Refused(Refusal::BelowFile { path: p, file: f })
                    if *p == path("a/b") && *f == path("a")
            ),
            "{refused:?}"
        );

        // Taken out first, the path is free.
        let freed = history
            .commit(
                &[c0],
                &changes([("a", FileChange::Delete), ("a/b", put(file(2)))]),
            )
            .await;
        let tree = root(&store, freed).await;
        assert_eq!(entry(&store, tree, "a/b").await, Some(as_entry(file(2))));
    });
}

#[test]
fn git_cant_hold_a_conflict() {
    run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let (one, _) = stored(&store, b"one\n", FileKind::Regular).await;
        let (two, _) = stored(&store, b"two\n", FileKind::Regular).await;
        let c0 = history
            .commit(&[], &changes([("a", one), ("d/x", two.clone())]))
            .await;
        let c1 = history
            .commit(&[c0], &changes([("d/x", conflicted(1))]))
            .await;
        let none = Err(NoGitTree::Conflict { path: path("d/x") });
        assert_eq!(derive::<GitTree, _>(&store, c1).await.unwrap().id, none);
        // Read back from its stored value, the same.
        assert_eq!(derive::<GitTree, _>(&store, c1).await.unwrap().id, none);
        // Its child that resolves it has a git tree again.
        let c2 = history.commit(&[c1], &changes([("d/x", two)])).await;
        assert!(derive::<GitTree, _>(&store, c2).await.unwrap().id.is_ok());
    });
}
