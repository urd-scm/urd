//! The tree of a changeset, by hand: each row of its definition, the two refusals, the
//! empty tree, a changeset with no change, a directory that crosses into a sharded layout
//! and back, changes given as a sharded list, and the frozen bytes of one mapping.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::collections::BTreeMap;
use std::fmt::Write as _;

use common::{
    Changes, Counting, Files, History, changes, file, files, model, path, put, put_all, run,
    tree_id, walk, writes,
};
use urd_derive::{DeriveError, Refusal, RootTree, apply, derive, derived, mapping_key};
use urd_store::{MemObjects, ObjectBackend, ObjectBackendExt};
use urd_types::Hash;
use urd_types::changeset::{
    FileChange, FileChangeList, FileChangePointer, FileChanges, file_change_size,
};
use urd_types::id::FileChangeListId;
use urd_types::object::Object;
use urd_types::path::{Name, RepoPath};
use urd_types::shard::{Cutter, LIMIT, MapKind};
use urd_types::tree::{self, Tree, TreeRoot, TreeShard};

/// Stores `base` as the tree of a first changeset, then `changes` as a changeset on it, and
/// derives the tree of the second: the files it holds, or the refusal. Checks the law on
/// the way.
fn derive_on(base: &Files, changes: &Changes) -> Result<Files, Refusal> {
    run(async {
        let mut history = History::new(MemObjects::new());
        let first = history.commit(&[], &writes(base)).await;
        let second = history.commit(&[first], changes).await;
        let store = history.store;
        let RootTree(parent) = derive::<RootTree, _>(&store, first).await.unwrap();
        assert_eq!(parent, tree_id(base));
        match derive::<RootTree, _>(&store, second).await {
            Ok(RootTree(id)) => {
                let files = walk(&store, id).await;
                assert_eq!(id, tree_id(&files), "another id than a build from nothing");
                Ok(files)
            }
            Err(DeriveError::Refused(refusal)) => {
                assert_eq!(derived::<RootTree, _>(&store, second).await.unwrap(), None);
                Err(refusal)
            }
            Err(error) => panic!("not a refusal: {error:?}"),
        }
    })
}

/// Checks that the derivation agrees with the model, and returns what both give.
fn check(base: &Files, changes: &Changes) -> Result<Files, Refusal> {
    let derived = derive_on(base, changes);
    assert_eq!(derived, model(base, changes));
    derived
}

fn base() -> Files {
    files([
        ("a", file(1)),
        ("d/x", file(2)),
        ("d/y", file(3)),
        ("e/f/g", file(4)),
        ("e/h", file(5)),
    ])
}

#[test]
fn a_deletion_removes_the_file() {
    let after = check(&base(), &changes([("a", FileChange::Delete)])).unwrap();
    assert!(!after.contains_key(&path("a")));
    assert_eq!(after.len(), 4);
}

#[test]
fn a_file_at_a_file_replaces_it_even_by_the_same_file() {
    let after = check(
        &base(),
        &changes([("d/x", put(file(9))), ("d/y", put(file(3)))]),
    )
    .unwrap();
    assert_eq!(after[&path("d/x")], file(9));
    assert_eq!(after[&path("d/y")], file(3));

    // Only the same files: the same tree.
    let same = check(
        &base(),
        &changes([("a", put(file(1))), ("d/y", put(file(3)))]),
    )
    .unwrap();
    assert_eq!(same, base());
}

#[test]
fn a_file_at_a_directory_takes_the_place_of_every_file_under_it() {
    let after = check(&base(), &changes([("e/f", put(file(9)))])).unwrap();
    assert_eq!(after[&path("e/f")], file(9));
    assert!(!after.contains_key(&path("e/f/g")));

    // At the top, with directories below.
    let after = check(&base(), &changes([("e", put(file(9)))])).unwrap();
    assert_eq!(after.len(), 4);
    assert_eq!(after[&path("e")], file(9));
}

#[test]
fn a_file_where_there_is_nothing_is_there() {
    let after = check(
        &base(),
        &changes([("d/z", put(file(9))), ("n/m/o", put(file(8)))]),
    )
    .unwrap();
    assert_eq!(after[&path("d/z")], file(9));
    assert_eq!(after[&path("n/m/o")], file(8));
    assert_eq!(after.len(), 7);
}

#[test]
fn a_file_deleted_gives_way_to_a_directory() {
    let after = check(
        &base(),
        &changes([
            ("a", FileChange::Delete),
            ("a/b", put(file(9))),
            ("a/c/d", put(file(8))),
        ]),
    )
    .unwrap();
    assert_eq!(after[&path("a/b")], file(9));
    assert_eq!(after[&path("a/c/d")], file(8));
    assert!(!after.contains_key(&path("a")));
}

#[test]
fn a_directory_emptied_is_gone() {
    let after = check(
        &base(),
        &changes([("e/f/g", FileChange::Delete), ("e/h", FileChange::Delete)]),
    )
    .unwrap();
    assert_eq!(after.len(), 3);
    assert!(after.keys().all(|path| !path.as_str().starts_with('e')));
}

#[test]
fn a_deletion_where_the_first_parent_has_no_file_is_refused() {
    for (deleted, refusal) in [
        // Nothing there.
        ("b", Refusal::DeleteMissing { path: path("b") }),
        ("d/z", Refusal::DeleteMissing { path: path("d/z") }),
        (
            "n/m/o/p",
            Refusal::DeleteMissing {
                path: path("n/m/o/p"),
            },
        ),
        // Below a file.
        ("a/b", Refusal::DeleteMissing { path: path("a/b") }),
        (
            "e/f/g/h/i",
            Refusal::DeleteMissing {
                path: path("e/f/g/h/i"),
            },
        ),
        // A directory.
        ("d", Refusal::DeleteDirectory { path: path("d") }),
        ("e/f", Refusal::DeleteDirectory { path: path("e/f") }),
    ] {
        let refused = check(&base(), &changes([(deleted, FileChange::Delete)]));
        assert_eq!(refused, Err(refusal));
    }
}

#[test]
fn a_file_below_a_file_not_deleted_is_refused() {
    for (written, file_above) in [("a/b", "a"), ("a/b/c", "a"), ("e/f/g/h/i", "e/f/g")] {
        let refused = check(&base(), &changes([(written, put(file(9)))]));
        assert_eq!(
            refused,
            Err(Refusal::BelowFile {
                path: path(written),
                file: path(file_above),
            })
        );
    }
}

#[test]
fn the_first_change_at_fault_is_the_one_named() {
    let refused = check(
        &base(),
        &changes([
            ("a/b", put(file(9))),
            ("b", FileChange::Delete),
            ("d", FileChange::Delete),
        ]),
    );
    assert_eq!(
        refused,
        Err(Refusal::BelowFile {
            path: path("a/b"),
            file: path("a"),
        })
    );
}

#[test]
fn a_changed_path_inside_another_changed_path_is_refused() {
    // Decoding a changeset refuses this pair: given to `apply` directly, it is refused too.
    let changes = changes([("n", put(file(1))), ("n/m", put(file(2)))]);
    let refused = run(apply(
        &MemObjects::new(),
        None,
        &FileChanges::Inline(changes),
    ));
    assert!(
        matches!(
            refused,
            Err(DeriveError::Refused(Refusal::Nested { ref path, ref descendant }))
                if path.as_str() == "n" && descendant.as_str() == "n/m"
        ),
        "{refused:?}"
    );
}

#[test]
fn nested_changes_on_both_sides_of_a_cut_of_a_sharded_list_are_refused() {
    // A list of changes laid out by hand, with the cut rule, so that a node ends with `z…`
    // and the next starts with `z…/inner`: each node decodes alone, and the walk accepts
    // the list.
    let mut paths: Vec<RepoPath> = Vec::new();
    let mut cutter = Cutter::new(MapKind::FileChanges, 0);
    let size = |path: &RepoPath| file_change_size(path, &put(file(1)));
    // Fill the first node up to just below the minimum: no cut yet.
    for n in 0.. {
        let path = path(&format!("a{n:05}"));
        if cutter.size() + size(&path) >= MapKind::FileChanges.minimum() {
            break;
        }
        assert!(!cutter.push(path.as_str().as_bytes(), size(&path)).unwrap());
        paths.push(path);
    }
    // A name of the same length that the cut rule ends the node at: the node then holds
    // the minimum, and the name passes the hash test.
    let outer = (0..100_000)
        .map(|i| path(&format!("z{i:05}")))
        .find(|path| {
            let mut cutter = cutter.clone();
            cutter.push(path.as_str().as_bytes(), size(path)).unwrap()
        })
        .unwrap();
    paths.push(outer.clone());
    let inner = outer.join(&Name::new("inner").unwrap()).unwrap();
    paths.push(inner.clone());
    // Enough after it for the list to be sharded.
    let mut total: usize = paths.iter().map(size).sum();
    let mut i = 0;
    while total <= LIMIT + 4_096 {
        let path = path(&format!("zz{i:05}"));
        total += size(&path);
        paths.push(path);
        i += 1;
    }
    let changes: Changes = paths
        .iter()
        .map(|path| (path.clone(), put(file(1))))
        .collect();
    let (top, nodes) = lay_out(&changes);

    run(async {
        let store = MemObjects::new();
        for node in nodes {
            store.put_object(&node).await.unwrap();
        }
        let result = apply(&store, None, &FileChanges::Sharded(top)).await;
        assert!(
            matches!(
                result,
                Err(DeriveError::Refused(Refusal::Nested { ref path, ref descendant }))
                    if *path == outer && *descendant == inner
            ),
            "{result:?}"
        );
    });
}

/// Lays out `changes` as a sharded list with the cut rule, without the rules of changesets:
/// the top node's id, and every node.
fn lay_out(changes: &Changes) -> (FileChangeListId, Vec<FileChangeList>) {
    let mut all = Vec::new();
    // Level 0.
    let mut level: Vec<FileChangePointer> = Vec::new();
    let mut cutter = Cutter::new(MapKind::FileChanges, 0);
    let mut node = BTreeMap::new();
    let entries: Vec<_> = changes.iter().collect();
    for (i, (path, change)) in entries.iter().enumerate() {
        node.insert((*path).clone(), (*change).clone());
        let size = file_change_size(path, change);
        let ends = cutter.push(path.as_str().as_bytes(), size).unwrap();
        if ends || i + 1 == entries.len() {
            let list = FileChangeList::Changes(std::mem::take(&mut node));
            level.push(pointer(&list));
            all.push(list);
        }
    }
    // The levels above, up to a single node.
    let mut height = 1;
    loop {
        let mut cutter = Cutter::new(MapKind::FileChanges, height);
        let mut above = Vec::new();
        let mut node = Vec::new();
        for (i, pointer) in level.iter().enumerate() {
            node.push(pointer.clone());
            let ends = cutter
                .push(pointer.first.as_str().as_bytes(), pointer.size())
                .unwrap();
            if ends || i + 1 == level.len() {
                let list = FileChangeList::Pointers {
                    level: std::num::NonZeroU8::new(height).unwrap(),
                    pointers: std::mem::take(&mut node),
                };
                above.push(pointer_to(&list));
                all.push(list);
            }
        }
        if above.len() == 1 {
            let top = FileChangeListId::from_hash(above[0].node.hash());
            return (top, all);
        }
        level = above;
        height += 1;
    }
}

/// A pointer to a node of level 0.
fn pointer(list: &FileChangeList) -> FileChangePointer {
    let FileChangeList::Changes(changes) = list else {
        panic!("not a node of changes");
    };
    let (first, _) = changes.first_key_value().unwrap();
    FileChangePointer {
        first: first.clone(),
        node: FileChangeListId::of(&list.to_bytes()),
        count: changes.len() as u64,
        entries_size: changes
            .iter()
            .map(|(path, change)| file_change_size(path, change) as u64)
            .sum(),
    }
}

/// A pointer to a node above level 0.
fn pointer_to(list: &FileChangeList) -> FileChangePointer {
    let FileChangeList::Pointers { pointers, .. } = list else {
        panic!("not a node of pointers");
    };
    FileChangePointer {
        first: pointers[0].first.clone(),
        node: FileChangeListId::of(&list.to_bytes()),
        count: pointers.iter().map(|pointer| pointer.count).sum(),
        entries_size: pointers.iter().map(|pointer| pointer.entries_size).sum(),
    }
}

#[test]
fn a_first_changeset_with_no_file_has_the_empty_tree_stored() {
    run(async {
        let mut history = History::new(MemObjects::new());
        let first = history.commit(&[], &Changes::new()).await;
        let store = history.store;
        let RootTree(id) = derive::<RootTree, _>(&store, first).await.unwrap();
        assert_eq!(id, Tree::default().id());
        let root = store.get_object::<TreeRoot>(id).await.unwrap();
        assert_eq!(root, Some(TreeRoot::Flat(Tree::default())));
    });
}

#[test]
fn a_changeset_with_no_change_has_its_parents_tree_and_writes_only_its_mapping() {
    run(async {
        let mut history = History::new(Counting::new(MemObjects::new()));
        let first = history.commit(&[], &writes(&base())).await;
        let second = history.commit(&[first], &Changes::new()).await;
        let store = history.store;
        let RootTree(parent) = derive::<RootTree, _>(&store, first).await.unwrap();
        store.take();

        let RootTree(id) = derive::<RootTree, _>(&store, second).await.unwrap();
        assert_eq!(id, parent);
        let log = store.take();
        assert_eq!(log.puts, []);
        assert_eq!(log.set_records, 1);
        // The changeset, once; no object of the tree.
        assert_eq!(log.gets, [second.hash()]);
    });
}

#[test]
fn every_file_removed_leaves_the_empty_tree_stored() {
    let base = base();
    let deletions: Changes = base
        .keys()
        .map(|path| (path.clone(), FileChange::Delete))
        .collect();
    assert_eq!(check(&base, &deletions), Ok(Files::new()));
}

/// A directory `big` of `n` files, and a file beside it.
fn big(n: u64) -> Files {
    let mut files: Files = (0..n)
        .map(|i| (path(&format!("big/f{i:05}")), file(i)))
        .collect();
    files.insert(path("top"), file(0));
    files
}

/// The root of the directory `big` of the stored tree of `files`, and a reader of its objects.
fn big_root(files: &Files) -> (TreeRoot, impl Fn(Hash) -> Option<Vec<u8>>) {
    let (id, objects) = common::build(files);
    let read = move |hash: Hash| {
        objects
            .iter()
            .find(|object| object.hash == hash)
            .map(|object| object.bytes.clone())
    };
    let Some(tree::Entry::Dir { tree, .. }) = tree::lookup(id, "big", &read).unwrap() else {
        panic!("no directory `big`");
    };
    let root = TreeRoot::from_bytes(&read(tree.hash()).unwrap()).unwrap();
    (root, read)
}

/// Whether the directory `big` of the stored tree of `files` is sharded.
fn sharded(files: &Files) -> bool {
    matches!(big_root(files).0, TreeRoot::Sharded { .. })
}

/// The path of the file the first node of the sharded directory `big` ends at.
fn first_node_end(files: &Files) -> RepoPath {
    let (TreeRoot::Sharded { pointers, .. }, read) = big_root(files) else {
        panic!("`big` is flat");
    };
    let mut shard = pointers[0].shard;
    loop {
        match TreeShard::from_bytes(&read(shard.hash()).unwrap()).unwrap() {
            TreeShard::Entries(entries) => {
                let (name, _) = entries.last_key_value().unwrap();
                return path(&format!("big/{name}"));
            }
            TreeShard::Pointers { pointers, .. } => shard = pointers[0].shard,
        }
    }
}

#[test]
fn a_directory_crosses_into_a_sharded_layout_by_one_file_and_back() {
    // The most files `big` holds flat: past it, it is sharded.
    let sizes: Vec<u64> = (1..3_000).collect();
    let flat = sizes[sizes.partition_point(|&n| !sharded(&big(n + 1)))];
    assert!(!sharded(&big(flat)));
    assert!(sharded(&big(flat + 1)));

    let one_more = changes([("big/new", put(file(7)))]);
    let after = check(&big(flat), &one_more).unwrap();
    assert!(sharded(&after));

    let one_less = changes([("big/new", FileChange::Delete)]);
    let back = check(&after, &one_less).unwrap();
    assert_eq!(back, big(flat));
    assert!(!sharded(&back));

    // Down by one deletion of an old file, the one its first node ends at, which leaves one
    // node of the rule, and up by its return.
    let end = first_node_end(&big(flat + 1));
    let gone: Changes = [(end.clone(), FileChange::Delete)].into();
    assert!(!sharded(&check(&big(flat + 1), &gone).unwrap()));
    let mut fewer = big(flat + 1);
    let file = fewer.remove(&end).unwrap();
    let again: Changes = [(end, put(file))].into();
    assert_eq!(check(&fewer, &again).unwrap(), big(flat + 1));
}

#[test]
fn many_deletions_in_a_large_directory_find_what_is_there() {
    let mut base = big(3_000);
    base.insert(path("big/g/x"), file(1));
    assert!(sharded(&base));
    let every_third = || {
        (0..3_000_u64)
            .step_by(3)
            .map(|i| (path(&format!("big/f{i:05}")), FileChange::Delete))
    };

    let after = check(&base, &every_third().collect()).unwrap();
    assert_eq!(after.len(), base.len() - 1_000);

    // Among them, a name that is not there, or a directory: the first at fault is named.
    for (extra, refusal) in [
        (
            "big/f01500-gone",
            Refusal::DeleteMissing {
                path: path("big/f01500-gone"),
            },
        ),
        (
            "big/a",
            Refusal::DeleteMissing {
                path: path("big/a"),
            },
        ),
        (
            "big/zz",
            Refusal::DeleteMissing {
                path: path("big/zz"),
            },
        ),
        (
            "big/g",
            Refusal::DeleteDirectory {
                path: path("big/g"),
            },
        ),
    ] {
        let mut changes: Changes = every_third().collect();
        changes.insert(path(extra), FileChange::Delete);
        changes.insert(path("big/zzz"), FileChange::Delete);
        assert_eq!(check(&base, &changes), Err(refusal));
    }
}

#[test]
fn changes_in_a_sharded_list_give_what_they_give_inline() {
    let base = big(3_000);
    let mut changes = Changes::new();
    for i in 0..3_000_u64 {
        let path = path(&format!("big/f{i:05}"));
        match i % 3 {
            0 => {
                changes.insert(path, FileChange::Delete);
            }
            1 => {
                changes.insert(path, put(file(i + 10_000)));
            }
            _ => {}
        }
    }
    for i in 0..500_u64 {
        changes.insert(path(&format!("new/n{i:04}")), put(file(i)));
    }
    changes.insert(path("top"), FileChange::Delete);
    changes.insert(path("top/now-a-directory"), put(file(1)));

    run(async {
        let store = MemObjects::new();
        let (base_id, objects) = common::build(&base);
        put_all(&store, objects).await;

        let inline = apply(&store, Some(base_id), &FileChanges::Inline(changes.clone()))
            .await
            .unwrap();
        let mut nodes = Vec::new();
        let built = FileChanges::build(&[], &changes, |node| nodes.push(node)).unwrap();
        assert!(matches!(built.file_changes, FileChanges::Sharded(_)));
        put_all(&store, nodes).await;
        let sharded = apply(&store, Some(base_id), &built.file_changes)
            .await
            .unwrap();
        assert_eq!(sharded, inline);
        let expected = model(&base, &changes).unwrap();
        assert_eq!(inline, tree_id(&expected));
        assert_eq!(walk(&store, inline).await, expected);
    });
}

#[test]
fn the_mapping_of_one_changeset_is_frozen() {
    run(async {
        let mut history = History::new(MemObjects::new());
        let first = history
            .commit(&[], &changes([("src/hello.txt", put(file(1)))]))
            .await;
        let store = history.store;
        let RootTree(id) = derive::<RootTree, _>(&store, first).await.unwrap();

        let key = mapping_key::<RootTree>(first);
        let value = store.record(&key).await.unwrap().unwrap();
        // The changeset, and its tree, made the same way on every machine.
        assert_eq!(
            first.to_string(),
            "93fc1988a0bd166e9202d5706e90c77bece907f840f49ab5f360c061d7acb176"
        );
        assert_eq!(
            id.to_string(),
            "1db3f4b55a31232d80ce551cc1c9f1ca0b32a7eb718c9f82429d640acbeaba1b"
        );
        // The ASCII bytes `derived/tree/2/`, then the changeset's id.
        assert_eq!(
            hex(&key),
            concat!(
                "646572697665642f747265652f322f",
                "93fc1988a0bd166e9202d5706e90c77bece907f840f49ab5f360c061d7acb176"
            )
        );
        // The tree's id.
        assert_eq!(
            hex(&value),
            "1db3f4b55a31232d80ce551cc1c9f1ca0b32a7eb718c9f82429d640acbeaba1b"
        );
        assert_eq!(
            derived::<RootTree, _>(&store, first).await.unwrap(),
            Some(RootTree(id))
        );
    });
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut hex, byte| {
        write!(hex, "{byte:02x}").unwrap();
        hex
    })
}
