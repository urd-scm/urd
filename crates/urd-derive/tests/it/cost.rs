//! The cost of deriving a tree: on a tree of 100,000 files in directories of mixed sizes,
//! three levels deep, one of them of 50,000 entries, the objects read and written follow
//! the changes, never the number of files, and a directory without a change is never read.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::collections::BTreeSet;

use common::{
    Changes, Counting, Files, History, build, changes, file, model, path, put, put_all, run,
};
use urd_derive::{RootTree, derive, mapping_key};
use urd_store::{MemObjects, ObjectBackend, ObjectBackendExt, StoreFetch};
use urd_types::Hash;
use urd_types::changeset::FileChange;
use urd_types::id::{TreeId, TreeShardId};
use urd_types::path::RepoPath;
use urd_types::tree::{Entry, Tree, TreeRoot, TreeShard};

/// `big/` holds 50,000 files; `mid/` 100 directories of 400 files; `small/` 1,000
/// directories of 10 files.
fn files() -> Files {
    let mut files = Files::new();
    for i in 0..50_000 {
        files.insert(path(&format!("big/f{i:05}")), file(i));
    }
    for d in 0..100 {
        for i in 0..400 {
            files.insert(path(&format!("mid/m{d:03}/f{i:03}")), file(d * 1_000 + i));
        }
    }
    for d in 0..1_000 {
        for i in 0..10 {
            files.insert(path(&format!("small/s{d:04}/f{i}")), file(d * 100 + i));
        }
    }
    assert_eq!(files.len(), 100_000);
    files
}

/// The hashes of the objects of the directory `id` alone: its root and its shards.
async fn layout<B: ObjectBackend>(store: &B, id: TreeId) -> (BTreeSet<Hash>, u8) {
    let mut nodes = BTreeSet::from([id.hash()]);
    let root = store.get_object::<TreeRoot>(id).await.unwrap().unwrap();
    let levels = root.level() + 1;
    let mut pointers = match root {
        TreeRoot::Flat(_) => Vec::new(),
        TreeRoot::Sharded { pointers, .. } => pointers,
    };
    while let Some(pointer) = pointers.pop() {
        nodes.insert(pointer.shard.hash());
        let shard: TreeShardId = pointer.shard;
        if let TreeShard::Pointers {
            pointers: below, ..
        } = store.get_object::<TreeShard>(shard).await.unwrap().unwrap()
        {
            pointers.extend(below);
        }
    }
    (nodes, levels)
}

/// A directory of a stored tree: its path, the objects of its layout, its levels.
type Directory = (Option<RepoPath>, BTreeSet<Hash>, u8);

/// Every directory of the stored tree `root`.
async fn directories<B: ObjectBackend>(store: &B, root: TreeId) -> Vec<Directory> {
    let mut all = Vec::new();
    let mut stack: Vec<(Option<RepoPath>, TreeId)> = vec![(None, root)];
    while let Some((dir, id)) = stack.pop() {
        let (nodes, levels) = layout(store, id).await;
        let tree = Tree::read_async(id, StoreFetch::new(store)).await.unwrap();
        for (name, entry) in tree.entries {
            if let Entry::Dir { tree, .. } = entry {
                let path = match &dir {
                    None => RepoPath::from(name),
                    Some(dir) => dir.join(&name).unwrap(),
                };
                stack.push((Some(path), tree));
            }
        }
        all.push((dir, nodes, levels));
    }
    all
}

/// The changesets counted, each with its name.
fn scenarios() -> Vec<(&'static str, Changes)> {
    let spread = (0..10_u64)
        .map(|i| match i % 3 {
            0 => (format!("big/f{:05}", i * 4_999), put(file(7))),
            1 => (format!("mid/m{:03}/f{:03}", i * 9, i * 31), put(file(7))),
            _ => (
                format!("small/s{:04}/f{}", i * 97, i % 10),
                FileChange::Delete,
            ),
        })
        .map(|(text, change)| (path(&text), change))
        .collect();
    vec![
        (
            "one file changed at the bottom",
            changes([("small/s0500/f5", put(file(1)))]),
        ),
        (
            "one file added in the large directory",
            changes([("big/f12345-new", put(file(1)))]),
        ),
        ("ten files spread", spread),
        (
            "a new directory at the root",
            changes([("new/f", put(file(1)))]),
        ),
    ]
}

#[test]
fn reads_and_writes_follow_the_changes_not_the_tree() {
    let base = files();
    run(async {
        let store = Counting::new(MemObjects::new());
        let (root, objects) = build(&base);
        put_all(&store, objects).await;
        let mut history = History::new(store.clone());
        let first = history.commit(&[], &Changes::new()).await;
        store
            .set_record(
                mapping_key::<RootTree>(first),
                root.hash().as_bytes().to_vec(),
            )
            .await
            .unwrap();

        let dirs = directories(&store.inner, root).await;
        let big = dirs
            .iter()
            .find(|(dir, ..)| dir.as_ref().map(RepoPath::as_str) == Some("big"))
            .unwrap();
        assert_eq!(big.2, 3, "a directory of 50,000 entries in three levels");
        let levels = dirs
            .iter()
            .map(|(.., levels)| u64::from(*levels))
            .max()
            .unwrap();
        // The paths have at most three components.
        let depth = 3;

        for (what, changes) in scenarios() {
            let changeset = history.commit(&[first], &changes).await;
            store.take();
            let RootTree(id) = derive::<RootTree, _>(&store, changeset).await.unwrap();
            let log = store.take();

            // The objects of the tree: not the changeset.
            let reads: Vec<Hash> = log
                .gets
                .iter()
                .copied()
                .filter(|hash| *hash != changeset.hash())
                .collect();
            let writes = log.puts.len();
            let k = changes.len() as u64;
            eprintln!(
                "{what}: {k} changes, {} objects read, {writes} written",
                reads.len()
            );
            assert!(
                reads.len() as u64 <= 3 * k * depth * levels,
                "{what}: {}",
                reads.len()
            );
            assert!(writes as u64 <= 2 * k * depth * levels, "{what}: {writes}");
            let distinct: BTreeSet<&Hash> = reads.iter().collect();
            assert_eq!(distinct.len(), reads.len(), "{what}: an object read twice");

            // No object of a directory with no change under it is read.
            for (dir, nodes, _) in &dirs {
                let touched = changes.keys().any(|path| match dir {
                    None => true,
                    Some(dir) => dir.is_ancestor_of(path),
                });
                if !touched {
                    assert!(
                        reads.iter().all(|hash| !nodes.contains(hash)),
                        "{what}: {dir:?} was read"
                    );
                }
            }

            // The law.
            let after = model(&base, &changes).unwrap();
            assert_eq!(id, build(&after).0, "{what}");
        }
    });
}
