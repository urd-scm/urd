//! Large maps with the real constants: names chosen against the hash test, and a directory
//! and a list of file changes of a hundred thousand entries.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::collections::BTreeMap;

use urd_types::Hash;
use urd_types::changeset::{
    self, FileChange, FileChangeList, FileChangePointer, FileChanges, FileKind,
};
use urd_types::id::{ContentId, FileChangeListId, TreeId, TreeShardId};
use urd_types::object::Object;
use urd_types::path::{Name, RepoPath};
use urd_types::shard::{LIMIT, MapKind, NewObject, boundary_hash};
use urd_types::tree::{self, Entry, Tree, TreePointer, TreeRoot, TreeShard};

type Store = BTreeMap<Hash, Vec<u8>>;

fn store_of(objects: &[NewObject]) -> Store {
    objects
        .iter()
        .map(|object| (object.hash, object.bytes.clone()))
        .collect()
}

fn reader(store: &Store) -> impl FnMut(Hash) -> Option<Vec<u8>> + '_ {
    |hash| store.get(&hash).cloned()
}

fn file(i: u32) -> Entry {
    Entry::File {
        content: ContentId::of(&i.to_le_bytes()),
        size: u64::from(i),
        kind: FileKind::Regular,
    }
}

fn change(i: u32) -> FileChange {
    FileChange::Change {
        content: ContentId::of(&i.to_le_bytes()),
        size: u64::from(i),
        kind: FileKind::Regular,
        copy_from: None,
    }
}

/// Whether `key` passes the hash test of a natural cut at `level`, in a map of `kind`.
fn passes(kind: MapKind, level: u8, key: &str) -> bool {
    boundary_hash(level, key.as_bytes()) < kind.threshold(key.len()).unwrap()
}

/// The first `count` texts made from a counter, padded to `len` bytes with `pad`, that
/// `keep` accepts.
fn texts_where(count: usize, len: usize, pad: &str, keep: impl Fn(&str) -> bool) -> Vec<String> {
    let texts: Vec<String> = (0u32..10_000_000)
        .map(|i| {
            let head = format!("{i:08}");
            let mut text = head + pad;
            text.truncate(len);
            text
        })
        .filter(|text| keep(text))
        .take(count)
        .collect();
    assert_eq!(texts.len(), count);
    texts
}

// What a stored layout looks like.

/// The nodes of a stored tree, level by level from the root, as their sizes in items.
struct Shape {
    /// For each level from the root down: the size of the items of each node, in order.
    levels: Vec<Vec<usize>>,
    /// The number of objects.
    objects: usize,
    /// The mean size of an object, in bytes.
    mean: usize,
}

impl Shape {
    fn depth(&self) -> usize {
        self.levels.len()
    }

    /// The sizes of the nodes of level 0.
    fn leaves(&self) -> &[usize] {
        self.levels.last().unwrap()
    }

    fn print(&self, what: &str) {
        let nodes: Vec<usize> = self.levels.iter().map(Vec::len).collect();
        println!(
            "{what}: {} objects, {} levels (nodes per level from the root: {nodes:?}), mean \
             object size {} bytes",
            self.objects,
            self.depth(),
            self.mean
        );
    }
}

fn mean_size(objects: &[NewObject]) -> usize {
    objects
        .iter()
        .map(|object| object.bytes.len())
        .sum::<usize>()
        / objects.len()
}

fn tree_shape(id: TreeId, objects: &[NewObject]) -> Shape {
    let store = store_of(objects);
    let mut levels = Vec::new();
    let mut current: Vec<(usize, Vec<TreeShardId>)> = Vec::new();
    match TreeRoot::from_bytes(&store[&id.hash()]).unwrap() {
        TreeRoot::Flat(tree) => {
            let size = tree
                .entries
                .iter()
                .map(|(n, e)| tree::entry_size(n, e))
                .sum();
            levels.push(vec![size]);
        }
        TreeRoot::Sharded { pointers, .. } => {
            let size = pointers.iter().map(TreePointer::size).sum();
            current.push((size, pointers.iter().map(|p| p.shard).collect()));
        }
    }
    while !current.is_empty() {
        levels.push(current.iter().map(|(size, _)| *size).collect());
        let children: Vec<TreeShardId> = current.into_iter().flat_map(|(_, c)| c).collect();
        current = Vec::new();
        let mut sizes = Vec::new();
        for child in children {
            match TreeShard::from_bytes(&store[&child.hash()]).unwrap() {
                TreeShard::Entries(entries) => {
                    sizes.push(entries.iter().map(|(n, e)| tree::entry_size(n, e)).sum());
                }
                TreeShard::Pointers { pointers, .. } => {
                    let size = pointers.iter().map(TreePointer::size).sum();
                    current.push((size, pointers.iter().map(|p| p.shard).collect()));
                }
            }
        }
        if !sizes.is_empty() {
            levels.push(sizes);
        }
    }
    Shape {
        levels,
        objects: objects.len(),
        mean: mean_size(objects),
    }
}

fn file_change_shape(top: FileChangeListId, objects: &[NewObject]) -> Shape {
    let store = store_of(objects);
    let mut levels = Vec::new();
    let mut current = vec![top];
    while !current.is_empty() {
        let mut sizes = Vec::new();
        let mut below = Vec::new();
        for id in current {
            match FileChangeList::from_bytes(&store[&id.hash()]).unwrap() {
                FileChangeList::Changes(changes) => sizes.push(
                    changes
                        .iter()
                        .map(|(p, c)| changeset::file_change_size(p, c))
                        .sum(),
                ),
                FileChangeList::Pointers { pointers, .. } => {
                    sizes.push(pointers.iter().map(FileChangePointer::size).sum());
                    below.extend(pointers.iter().map(|p| p.node));
                }
            }
        }
        levels.push(sizes);
        current = below;
    }
    Shape {
        levels,
        objects: objects.len(),
        mean: mean_size(objects),
    }
}

/// Builds `tree`, checks what every layout must be, and returns its shape.
fn check_tree(tree: &Tree) -> Shape {
    let mut objects = Vec::new();
    let id = tree.build(|object| objects.push(object));
    let store = store_of(&objects);
    for object in &objects {
        assert!(object.bytes.len() <= 65_536);
    }
    let read: Vec<(Name, Entry)> = tree::entries(id, reader(&store))
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(read.iter().map(|(n, e)| (n, e)).eq(tree.entries.iter()));
    for (name, entry) in tree.entries.iter().step_by(997) {
        assert_eq!(
            tree::lookup(id, name.as_str(), reader(&store)),
            Ok(Some(*entry))
        );
    }
    assert_eq!(tree::check_layout(id, reader(&store)), Ok(()));
    tree_shape(id, &objects)
}

/// Builds `changes`, checks what every layout must be, and returns its shape.
fn check_file_changes(changes: &BTreeMap<RepoPath, FileChange>) -> Shape {
    let mut objects = Vec::new();
    let built = FileChanges::build(&[], changes, |object| objects.push(object)).unwrap();
    let FileChanges::Sharded(top) = built.file_changes else {
        panic!("expected a sharded list");
    };
    let store = store_of(&objects);
    for object in &objects {
        assert!(object.bytes.len() <= 65_536);
    }
    let read: Vec<(RepoPath, FileChange)> = changeset::file_changes(top, reader(&store))
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(read.iter().map(|(p, c)| (p, c)).eq(changes.iter()));
    for (path, change) in changes.iter().step_by(997) {
        assert_eq!(
            changeset::lookup_file_change(top, path, reader(&store)),
            Ok(Some(change.clone()))
        );
    }
    assert_eq!(
        changeset::check_file_changes(&[], top, reader(&store)),
        Ok(())
    );
    file_change_shape(top, &objects)
}

// Names chosen against the hash test. Long names pass it more often (the threshold grows
// with the key), which makes them cheap to find.

#[test]
fn names_that_all_pass_the_hash_test_give_small_nodes() {
    let pad = "x".repeat(250);
    let names = texts_where(2_000, 250, &pad, |name| passes(MapKind::Tree, 0, name));
    let tree = Tree {
        entries: names
            .iter()
            .zip(0..)
            .map(|(name, i)| (Name::new(name.clone()).unwrap(), file(i)))
            .collect(),
    };
    let shape = check_tree(&tree);
    shape.print("2,000 names that all pass at level 0");
    // Every node of level 0 ends as soon as it holds the minimum: at the first entry that
    // reaches it.
    let largest = tree::entry_size(tree.entries.keys().next().unwrap(), &file(1_999_999));
    let minimum = MapKind::Tree.minimum();
    let leaves = shape.leaves();
    for &size in &leaves[..leaves.len() - 1] {
        assert!((minimum..minimum + largest).contains(&size), "{size}");
    }
    // Two entries to a node of level 0, 1,000 nodes, under pointers of about 300 bytes: a
    // node above holds the minimum in two of them.
    assert!(shape.depth() <= 5);
}

#[test]
fn names_that_never_pass_the_hash_test_give_full_nodes() {
    let pad = "x".repeat(250);
    let names = texts_where(2_000, 250, &pad, |name| {
        (0..4).all(|level| !passes(MapKind::Tree, level, name))
    });
    let tree = Tree {
        entries: names
            .iter()
            .zip(0..)
            .map(|(name, i)| (Name::new(name.clone()).unwrap(), file(i)))
            .collect(),
    };
    let shape = check_tree(&tree);
    shape.print("2,000 names that pass at no level");
    // Every node of level 0 ends at a forced cut.
    let leaves = shape.leaves();
    assert!(leaves.len() >= 2);
    for &size in &leaves[..leaves.len() - 1] {
        assert!(size > LIMIT - MapKind::Tree.largest_item(), "{size}");
    }
    assert!(shape.depth() <= 3);
}

/// Paths of 200 bytes from a counter: `<counter>/xxx...`.
fn long_paths(count: usize, keep: impl Fn(&str) -> bool) -> Vec<String> {
    let pad = format!("/{}", "x".repeat(250));
    texts_where(count, 200, &pad, keep)
}

#[test]
fn paths_that_all_pass_the_hash_test_give_small_nodes() {
    let paths = long_paths(2_000, |path| passes(MapKind::FileChanges, 0, path));
    let changes: BTreeMap<RepoPath, FileChange> = paths
        .iter()
        .zip(0..)
        .map(|(path, i)| (RepoPath::new(path.clone()).unwrap(), change(i)))
        .collect();
    let shape = check_file_changes(&changes);
    shape.print("2,000 paths that all pass at level 0");
    let first = changes.keys().next().unwrap();
    let largest = changeset::file_change_size(first, &change(1_999_999));
    let minimum = MapKind::FileChanges.minimum();
    let leaves = shape.leaves();
    for &size in &leaves[..leaves.len() - 1] {
        assert!((minimum..minimum + largest).contains(&size), "{size}");
    }
    assert!(shape.depth() <= 4);
}

#[test]
fn paths_that_never_pass_the_hash_test_give_full_nodes() {
    let paths = long_paths(2_000, |path| {
        (0..4).all(|level| !passes(MapKind::FileChanges, level, path))
    });
    let changes: BTreeMap<RepoPath, FileChange> = paths
        .iter()
        .zip(0..)
        .map(|(path, i)| (RepoPath::new(path.clone()).unwrap(), change(i)))
        .collect();
    let shape = check_file_changes(&changes);
    shape.print("2,000 paths that pass at no level");
    let leaves = shape.leaves();
    assert!(leaves.len() >= 2);
    for &size in &leaves[..leaves.len() - 1] {
        assert!(size > LIMIT - MapKind::FileChanges.largest_item(), "{size}");
    }
    assert!(shape.depth() <= 3);
}

// A hundred thousand entries.

#[test]
fn a_directory_of_a_hundred_thousand_entries() {
    let tree = Tree {
        entries: (0..100_000)
            .map(|i| (Name::new(format!("file{i:06}.rs")).unwrap(), file(i)))
            .collect(),
    };
    let shape = check_tree(&tree);
    shape.print("100,000 entries");
    assert_eq!(shape.depth(), 4);
    assert!((MapKind::Tree.minimum()..LIMIT).contains(&shape.mean));
}

#[test]
fn a_list_of_a_hundred_thousand_changes() {
    let changes: BTreeMap<RepoPath, FileChange> = (0..100_000)
        .map(|i| {
            let path = format!("src/m{:03}/file{i:06}.rs", i / 1_000);
            (RepoPath::new(path).unwrap(), change(i))
        })
        .collect();
    let shape = check_file_changes(&changes);
    shape.print("100,000 changes");
    assert_eq!(shape.depth(), 3);
    assert!((MapKind::FileChanges.minimum()..LIMIT).contains(&shape.mean));
}
