//! Readers that start after a key, with the real constants: [`tree::entries_after`],
//! [`changeset::file_changes_after`], [`tree::diff_after`] and [`tree::diff_files_after`], and
//! their `async` forms. What finding their place costs in large maps, paging through the
//! differences of two large trees, failures on the way to the place, and the place in the
//! layout of the nodes read on the way.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::num::NonZeroU8;
use std::pin::{Pin, pin};
use std::task::{Context, Poll, Waker};

use urd_types::Hash;
use urd_types::changeset::{
    self, FileChange, FileChangeList, FileChangePointer, FileChanges, FileKind,
};
use urd_types::id::{ContentId, FileChangeListId, TreeId};
use urd_types::object::Object;
use urd_types::path::{Name, RepoPath};
use urd_types::shard::{
    Change, DiffError, Fetch, FetchError, LayoutError, MapKind, ReadError, Side, boundary_hash,
};
use urd_types::tree::{self, Entry, File, Rollup, Tree, TreePointer, TreeRoot, TreeShard};

// A store that counts what it is asked for, and may fail or wait.

/// Why the store failed: at which fetch, counted from 0.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Failed(usize);

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the store failed at fetch {}", self.0)
    }
}

impl std::error::Error for Failed {}

type Objects = BTreeMap<Hash, Vec<u8>>;

#[derive(Clone, Default)]
struct Store {
    objects: Objects,
    /// The hashes asked for, in order.
    asked: Vec<Hash>,
    /// The fetch that fails, counted from 0.
    fail_at: Option<usize>,
    /// Whether each fetch waits once.
    wait: bool,
}

impl Store {
    fn of(objects: &Objects) -> Self {
        Self {
            objects: objects.clone(),
            ..Self::default()
        }
    }

    fn failing_at(objects: &Objects, n: usize) -> Self {
        Self {
            fail_at: Some(n),
            ..Self::of(objects)
        }
    }

    fn waiting(objects: &Objects) -> Self {
        Self {
            wait: true,
            ..Self::of(objects)
        }
    }

    /// The store without the object `hash`.
    fn without(objects: &Objects, hash: Hash) -> Self {
        let mut store = Self::of(objects);
        store.objects.remove(&hash);
        store
    }

    /// The store with the object `hash` damaged.
    fn damaged(objects: &Objects, hash: Hash) -> Self {
        let mut store = Self::of(objects);
        store.objects.get_mut(&hash).unwrap()[3] ^= 1;
        store
    }
}

impl Fetch for Store {
    type Error = Failed;

    fn fetch(
        &mut self,
        hash: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Failed>> + Send {
        let n = self.asked.len();
        self.asked.push(hash);
        let result = if self.fail_at == Some(n) {
            Err(Failed(n))
        } else {
            Ok(self.objects.get(&hash).cloned())
        };
        Later {
            value: Some(result),
            wait: self.wait,
        }
    }
}

/// A future that, if `wait`, is not ready at its first poll, and is at the next.
struct Later<T> {
    value: Option<T>,
    wait: bool,
}

impl<T: Unpin> Future for Later<T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        if self.wait {
            self.wait = false;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        Poll::Ready(self.value.take().unwrap())
    }
}

/// Runs a future to its end, and returns its output and the number of times it waited.
fn run<T>(future: impl Future<Output = T>) -> (T, usize) {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    for waits in 0..10_000_000 {
        if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return (value, waits);
        }
    }
    panic!("the future never ended");
}

/// The items a reader gives, at most `take` of them, the error it ends with, if any, and the
/// number of times it waited. After an error, it must give nothing more.
macro_rules! drain {
    ($reader:expr, $take:expr) => {{
        let mut reader = $reader;
        let (mut items, mut error, mut waits) = (Vec::new(), None, 0);
        while items.len() < $take {
            let (item, waited) = run(reader.next());
            waits += waited;
            match item {
                Some(Ok(item)) => items.push(item),
                Some(Err(failure)) => {
                    assert!(run(reader.next()).0.is_none(), "an item after an error");
                    error = Some(failure);
                    break;
                }
                None => break,
            }
        }
        (items, error, waits)
    }};
}

// Directories.

fn name(s: &str) -> Name {
    Name::new(s).unwrap()
}

fn path(s: &str) -> RepoPath {
    RepoPath::new(s).unwrap()
}

/// The entry of the `i`-th name of the generated directories.
fn nth_entry(i: u32) -> Entry {
    Entry::File {
        content: ContentId::of(&i.to_le_bytes()),
        size: u64::from(i),
        kind: FileKind::Regular,
    }
}

/// A directory of `n` files named from a counter: `f0`, `f1`, ...
fn generated(n: u32) -> Tree {
    Tree {
        entries: (0..n)
            .map(|i| (name(&format!("f{i}")), nth_entry(i)))
            .collect(),
    }
}

/// A tree, and a store that holds it.
#[derive(Clone)]
struct Stored {
    tree: Tree,
    id: TreeId,
    objects: Objects,
}

fn stored(tree: Tree) -> Stored {
    let mut objects = Objects::new();
    let id = tree.build(|object| {
        objects.insert(object.hash, object.bytes);
    });
    Stored { tree, id, objects }
}

/// `old` with the entries `names` changed to others of the same size.
fn changed(old: &Stored, names: &[&str]) -> Stored {
    let mut tree = old.tree.clone();
    for at in names {
        let Entry::File {
            content,
            size,
            kind,
        } = tree.entries[*at]
        else {
            panic!("the generated directories hold files");
        };
        let entry = Entry::File {
            content: ContentId::of(content.hash().as_bytes()),
            size,
            kind,
        };
        tree.entries.insert(name(at), entry);
    }
    stored(tree)
}

/// A directory of 100,000 entries, three levels deep.
fn large() -> Stored {
    let old = stored(generated(100_000));
    assert_eq!(depth(&old), 3);
    old
}

/// The number of levels of a stored tree: 1 if it is flat.
fn depth(stored: &Stored) -> usize {
    let root = TreeRoot::from_bytes(&stored.objects[&stored.id.hash()]).unwrap();
    usize::from(root.level()) + 1
}

/// The nodes on the path from the root of a stored tree to the place of `key`: at each level,
/// the node that holds it, the last whose first name is not after `key`.
fn path_to(id: TreeId, objects: &Objects, key: &Name) -> Vec<Hash> {
    let mut path = vec![id.hash()];
    let mut pointers = match TreeRoot::from_bytes(&objects[&id.hash()]).unwrap() {
        TreeRoot::Flat(_) => return path,
        TreeRoot::Sharded { pointers, .. } => pointers,
    };
    loop {
        let at = pointers
            .partition_point(|pointer| pointer.first <= *key)
            .saturating_sub(1);
        let shard = pointers[at].shard.hash();
        path.push(shard);
        match TreeShard::from_bytes(&objects[&shard]).unwrap() {
            TreeShard::Entries(_) => return path,
            TreeShard::Pointers {
                pointers: below, ..
            } => pointers = below,
        }
    }
}

/// The pointers of a sharded root.
fn root_pointers(stored: &Stored) -> Vec<TreePointer> {
    match TreeRoot::from_bytes(&stored.objects[&stored.id.hash()]).unwrap() {
        TreeRoot::Sharded { pointers, .. } => pointers,
        TreeRoot::Flat(_) => panic!("expected a sharded root"),
    }
}

/// The names of each node of level 0 of a stored tree, in order.
fn leaves(stored: &Stored) -> Vec<Vec<Name>> {
    let mut leaves = Vec::new();
    let mut shards: Vec<_> = root_pointers(stored)
        .into_iter()
        .rev()
        .map(|p| p.shard)
        .collect();
    while let Some(shard) = shards.pop() {
        match TreeShard::from_bytes(&stored.objects[&shard.hash()]).unwrap() {
            TreeShard::Entries(entries) => leaves.push(entries.into_keys().collect()),
            TreeShard::Pointers { pointers, .. } => {
                shards.extend(pointers.into_iter().rev().map(|pointer| pointer.shard));
            }
        }
    }
    leaves
}

/// What comparing two maps gives: an item for each key whose value differs or is on one side
/// only, in the order of keys.
fn compare_maps<K: Ord + Clone, V: Copy + PartialEq>(
    before: &BTreeMap<K, V>,
    after: &BTreeMap<K, V>,
) -> Vec<(K, Change<V>)> {
    let keys: BTreeSet<&K> = before.keys().chain(after.keys()).collect();
    keys.into_iter()
        .filter_map(|key| {
            let change = match (before.get(key), after.get(key)) {
                (Some(a), Some(b)) if a == b => return None,
                (Some(&a), Some(&b)) => Change::Changed {
                    before: a,
                    after: b,
                },
                (Some(&a), None) => Change::Removed(a),
                (None, Some(&b)) => Change::Added(b),
                (None, None) => return None,
            };
            Some((key.clone(), change))
        })
        .collect()
}

/// The items after `key`.
fn after<K: Ord, V>(items: Vec<(K, V)>, key: &K) -> Vec<(K, V)> {
    items.into_iter().filter(|(k, _)| k > key).collect()
}

// Walks of a directory after a name.

#[test]
fn the_first_entry_after_a_name_reads_one_node_per_level() {
    let old = large();
    let leaves = leaves(&old);
    let middle = &leaves[leaves.len() / 2];
    let inside = middle[middle.len() / 2].clone();
    let cases = [
        ("a name in the middle of a node", inside.clone()),
        ("a name between two names", name(&format!("{inside}!"))),
        ("the first name of a node", middle[0].clone()),
        ("before the first name", name("a")),
        ("after the last name", name("z")),
    ];
    let all: Vec<(Name, Entry)> = old.tree.entries.clone().into_iter().collect();
    for (case, key) in cases {
        let expected = after(all.clone(), &key);
        // The first entry reads the path to the place, one node per level.
        let mut store = Store::of(&old.objects);
        let (first, error, _) = drain!(tree::entries_after_async(old.id, &key, &mut store), 1);
        assert_eq!((first.first(), error), (expected.first(), None), "{case}");
        println!(
            "{case}: {} objects read for the first entry",
            store.asked.len()
        );
        assert_eq!(store.asked, path_to(old.id, &old.objects, &key), "{case}");
        assert!(store.asked.len() <= 3);

        // All the entries after it, as the function form gives them, each node read once,
        // waiting as long as the store makes it.
        let mut store = Store::waiting(&old.objects);
        let (items, error, waits) = drain!(
            tree::entries_after_async(old.id, &key, &mut store),
            usize::MAX
        );
        assert_eq!((&items, error), (&expected, None), "{case}");
        assert_eq!(waits, store.asked.len());
        let read: BTreeSet<Hash> = store.asked.iter().copied().collect();
        assert_eq!(read.len(), store.asked.len(), "{case}: a node read twice");
        let function: Result<Vec<_>, _> =
            tree::entries_after(old.id, &key, |hash| old.objects.get(&hash).cloned()).collect();
        assert_eq!(function, Ok(expected), "{case}");
    }
}

#[test]
fn a_directory_read_in_pages_costs_its_whole_read_and_a_path_per_page() {
    let old = large();
    let mut whole = 0;
    let all: Vec<(Name, Entry)> = tree::entries(old.id, |hash| {
        whole += 1;
        old.objects.get(&hash).cloned()
    })
    .collect::<Result<_, _>>()
    .unwrap();
    let mut pages: Vec<(Name, Entry)> = Vec::new();
    let (mut reads, mut count) = (0, 0);
    loop {
        let read = |hash| {
            reads += 1;
            old.objects.get(&hash).cloned()
        };
        let page: Result<Vec<(Name, Entry)>, _> = match pages.last() {
            None => tree::entries(old.id, read).take(1_000).collect(),
            Some((last, _)) => tree::entries_after(old.id, last, read)
                .take(1_000)
                .collect(),
        };
        let page = page.unwrap();
        if page.is_empty() {
            break;
        }
        if let (Some((last, _)), Some((first, _))) = (pages.last(), page.first()) {
            assert!(
                first > last,
                "a page starts at or before the end of the one before"
            );
        }
        count += 1;
        pages.extend(page);
    }
    assert_eq!(pages, all);
    println!("100,000 entries in {count} pages: {reads} objects read, {whole} for the whole");
    assert!(reads <= whole + count * depth(&old));
}

// Walks of a list of file changes after a path.

type Changes = BTreeMap<RepoPath, FileChange>;

/// A list of 100,000 changes, three levels deep: `src/dir<i / 1000>/file<i>.rs`.
fn large_changes() -> (Changes, FileChangeListId, Objects) {
    let changes: Changes = (0..100_000u32)
        .map(|i| {
            let change = FileChange::Change {
                content: ContentId::of(&i.to_le_bytes()),
                size: u64::from(i),
                kind: FileKind::Regular,
                copy_from: None,
            };
            (
                path(&format!("src/dir{:03}/file{i:06}.rs", i / 1_000)),
                change,
            )
        })
        .collect();
    let mut objects = Objects::new();
    let built = FileChanges::build(&[], &changes, |object| {
        objects.insert(object.hash, object.bytes);
    })
    .unwrap();
    let FileChanges::Sharded(top) = built.file_changes else {
        panic!("expected a sharded list");
    };
    let FileChangeList::Pointers { level, .. } =
        FileChangeList::from_bytes(&objects[&top.hash()]).unwrap()
    else {
        panic!("expected a top node of pointers");
    };
    assert_eq!(level.get(), 2);
    (changes, top, objects)
}

/// The nodes on the path from the top node of a list to the place of `key`.
fn list_path_to(top: FileChangeListId, objects: &Objects, key: &RepoPath) -> Vec<Hash> {
    let mut path = vec![top.hash()];
    let mut node = FileChangeList::from_bytes(&objects[&top.hash()]).unwrap();
    while let FileChangeList::Pointers { pointers, .. } = node {
        let at = pointers
            .partition_point(|pointer| pointer.first <= *key)
            .saturating_sub(1);
        let hash = pointers[at].node.hash();
        path.push(hash);
        node = FileChangeList::from_bytes(&objects[&hash]).unwrap();
    }
    path
}

#[test]
fn the_first_change_after_a_path_reads_one_node_per_level() {
    let (changes, top, objects) = large_changes();
    let all: Vec<(RepoPath, FileChange)> = changes.clone().into_iter().collect();
    for key in [
        path("src/dir050/file050000.rs"),
        path("src/dir050/file050000.rs/below"),
        path("src/dir050"),
        path("src/dir050.rs"),
        path("a"),
        path("z"),
    ] {
        let expected = after(all.clone(), &key);
        let mut store = Store::of(&objects);
        let (first, error, _) = drain!(
            changeset::file_changes_after_async(top, &key, &mut store),
            1
        );
        assert_eq!((first.first(), error), (expected.first(), None), "{key}");
        assert_eq!(store.asked, list_path_to(top, &objects, &key), "{key}");
        assert!(store.asked.len() <= 3);

        let mut store = Store::waiting(&objects);
        let (items, error, waits) = drain!(
            changeset::file_changes_after_async(top, &key, &mut store),
            usize::MAX
        );
        assert_eq!((&items, error), (&expected, None), "{key}");
        assert_eq!(waits, store.asked.len());
        let function: Result<Vec<_>, _> =
            changeset::file_changes_after(top, &key, |hash| objects.get(&hash).cloned()).collect();
        assert_eq!(function, Ok(expected), "{key}");
    }
}

// Failures on the way to the place.

#[test]
fn a_walk_after_a_key_fails_at_any_fetch_on_the_way_and_names_what_is_wrong() {
    let old = large();
    let key = name("f50000");
    let on_way = path_to(old.id, &old.objects, &key);
    assert_eq!(on_way.len(), 3);
    for (n, &hash) in on_way.iter().enumerate() {
        let mut store = Store::failing_at(&old.objects, n);
        let (items, error, _) = drain!(tree::entries_after_async(old.id, &key, &mut store), 1);
        assert_eq!((items, error), (vec![], Some(FetchError::Fetch(Failed(n)))));
        assert_eq!(store.asked.len(), n + 1, "nothing is read after a failure");

        let mut store = Store::without(&old.objects, hash);
        let (_, error, _) = drain!(tree::entries_after_async(old.id, &key, &mut store), 1);
        assert_eq!(error, Some(FetchError::Read(ReadError::Missing(hash))));
        let mut store = Store::damaged(&old.objects, hash);
        let (_, error, _) = drain!(tree::entries_after_async(old.id, &key, &mut store), 1);
        assert_eq!(error, Some(FetchError::Read(ReadError::WrongHash(hash))));
    }

    let (_, top, objects) = large_changes();
    let key = path("src/dir050/file050000.rs");
    let on_way = list_path_to(top, &objects, &key);
    assert_eq!(on_way.len(), 3);
    for (n, &hash) in on_way.iter().enumerate() {
        let mut store = Store::failing_at(&objects, n);
        let (items, error, _) = drain!(
            changeset::file_changes_after_async(top, &key, &mut store),
            1
        );
        assert_eq!((items, error), (vec![], Some(FetchError::Fetch(Failed(n)))));
        assert_eq!(store.asked.len(), n + 1, "nothing is read after a failure");

        let mut store = Store::without(&objects, hash);
        let (_, error, _) = drain!(
            changeset::file_changes_after_async(top, &key, &mut store),
            1
        );
        assert_eq!(error, Some(FetchError::Read(ReadError::Missing(hash))));
        let mut store = Store::damaged(&objects, hash);
        let (_, error, _) = drain!(
            changeset::file_changes_after_async(top, &key, &mut store),
            1
        );
        assert_eq!(error, Some(FetchError::Read(ReadError::WrongHash(hash))));
    }
}

// Comparisons of two directories after a name.

/// Every item a comparison after `key` gives, and the error it ends with.
type Outcome = (Vec<(Name, Change<Entry>)>, Option<DiffError<Failed>>);

fn diff_after(
    before: Option<TreeId>,
    after_tree: Option<TreeId>,
    key: &Name,
    store: &mut Store,
) -> Outcome {
    let (items, error, _) = drain!(
        tree::diff_after_async(before, after_tree, key, store),
        usize::MAX
    );
    (items, error)
}

/// What comparing the two directories gives after `key`.
fn lists_after(before: &Stored, after_tree: &Stored, key: &Name) -> Vec<(Name, Change<Entry>)> {
    after(
        compare_maps(&before.tree.entries, &after_tree.tree.entries),
        key,
    )
}

#[test]
fn the_first_difference_after_a_name_reads_one_node_per_level_and_side() {
    let old = large();
    // Changes everywhere, and next to the place.
    let names: Vec<String> = (0..100).map(|i| format!("f{}", i * 1_000 + 7)).collect();
    let mut names: Vec<&str> = names.iter().map(String::as_str).collect();
    names.push("f50001");
    let new = changed(&old, &names);
    let mut objects = old.objects.clone();
    objects.extend(new.objects.clone());
    let key = name("f50000");
    for (a, b) in [(&old, &new), (&new, &old)] {
        let expected = lists_after(a, b, &key);
        assert_eq!(expected[0].0, name("f50001"));
        let mut store = Store::of(&objects);
        let (first, error, _) = drain!(
            tree::diff_after_async(Some(a.id), Some(b.id), &key, &mut store),
            1
        );
        assert_eq!((first.first(), error), (expected.first(), None));
        println!(
            "the first difference after a name: {} objects read",
            store.asked.len()
        );
        let paths: BTreeSet<Hash> = path_to(a.id, &objects, &key)
            .into_iter()
            .chain(path_to(b.id, &objects, &key))
            .collect();
        assert_eq!(store.asked.iter().copied().collect::<BTreeSet<_>>(), paths);
        assert_eq!(store.asked.len(), 2 * depth(&old));

        let mut store = Store::waiting(&objects);
        let (items, error, waits) = drain!(
            tree::diff_after_async(Some(a.id), Some(b.id), &key, &mut store),
            usize::MAX
        );
        assert_eq!((&items, error), (&expected, None));
        assert_eq!(waits, store.asked.len());
        let read: BTreeSet<Hash> = store.asked.iter().copied().collect();
        assert_eq!(read.len(), store.asked.len(), "a node read twice");
        let function: Result<Vec<_>, _> = tree::diff_after(Some(a.id), Some(b.id), &key, |hash| {
            objects.get(&hash).cloned()
        })
        .collect();
        assert_eq!(function, Ok(expected));
    }
}

#[test]
fn the_same_node_on_both_sides_over_the_place_is_passed_over() {
    // The two differ at their last entry only: the nodes over the place but the roots are
    // the same on both sides, and are not read. What is read is what the whole comparison
    // reads: the path to the last entry on each side.
    let old = large();
    let new = changed(&old, &["f99999"]);
    let mut objects = old.objects.clone();
    objects.extend(new.objects.clone());
    let key = name("f50000");
    let mut whole = Store::of(&objects);
    let (all, error, _) = drain!(
        tree::diff_async(Some(old.id), Some(new.id), &mut whole),
        usize::MAX
    );
    assert_eq!((all.len(), error), (1, None));
    let mut store = Store::of(&objects);
    assert_eq!(
        diff_after(Some(old.id), Some(new.id), &key, &mut store),
        (all, None)
    );
    assert_eq!(store.asked, whole.asked);
    let over: Vec<Hash> = path_to(old.id, &objects, &key);
    assert_eq!(over[1..], path_to(new.id, &objects, &key)[1..]);
    assert!(over[1..].iter().all(|hash| !store.asked.contains(hash)));

    // Equal roots read nothing.
    let mut store = Store::of(&objects);
    assert_eq!(
        diff_after(Some(old.id), Some(old.id), &key, &mut store),
        (vec![], None)
    );
    assert_eq!(diff_after(None, None, &key, &mut store), (vec![], None));
    assert_eq!(store.asked, []);
}

#[test]
fn a_comparison_after_a_name_fails_on_the_way_with_the_side_of_what_is_wrong() {
    let old = large();
    let key = name("f50000");
    let new = changed(&old, &["f50001"]);
    let mut objects = old.objects.clone();
    objects.extend(new.objects.clone());
    let reads = {
        let mut store = Store::of(&objects);
        drain!(
            tree::diff_after_async(Some(old.id), Some(new.id), &key, &mut store),
            1
        );
        store.asked.len()
    };
    assert_eq!(reads, 6);
    for n in 0..reads {
        let mut store = Store::failing_at(&objects, n);
        let (items, error) = diff_after(Some(old.id), Some(new.id), &key, &mut store);
        assert_eq!((items, error), (vec![], Some(DiffError::Fetch(Failed(n)))));
        assert_eq!(store.asked.len(), n + 1, "nothing is read after a failure");
    }
    for (side, id) in [(Side::Before, old.id), (Side::After, new.id)] {
        for hash in path_to(id, &objects, &key) {
            for (mut store, error) in [
                (Store::without(&objects, hash), ReadError::Missing(hash)),
                (Store::damaged(&objects, hash), ReadError::WrongHash(hash)),
            ] {
                let (_, found) = diff_after(Some(old.id), Some(new.id), &key, &mut store);
                assert_eq!(found, Some(DiffError::Read { side, error }));
            }
        }
    }
}

// Comparisons of two trees after a path.

type Files = BTreeMap<RepoPath, File>;

/// The file of the `i`-th path of the generated trees.
fn nth_file(i: u32) -> File {
    File {
        content: ContentId::of(&i.to_le_bytes()),
        size: u64::from(i),
        kind: FileKind::Regular,
    }
}

/// Stores the tree of `files` in `objects`, and returns its id and totals.
fn store_files(files: &Files, objects: &mut Objects) -> (TreeId, Rollup) {
    let mut below: BTreeMap<Name, Files> = BTreeMap::new();
    let mut tree = Tree::default();
    for (at, file) in files {
        match at.as_str().split_once('/') {
            None => {
                let entry = Entry::File {
                    content: file.content,
                    size: file.size,
                    kind: file.kind,
                };
                tree.entries.insert(name(at.as_str()), entry);
            }
            Some((first, rest)) => {
                let files = below.entry(name(first)).or_default();
                files.insert(path(rest), *file);
            }
        }
    }
    for (name, files) in below {
        let (tree_id, rollup) = store_files(&files, objects);
        tree.entries.insert(
            name,
            Entry::Dir {
                tree: tree_id,
                rollup,
            },
        );
    }
    let id = tree.build(|object| {
        objects.insert(object.hash, object.bytes);
    });
    (id, tree.rollup())
}

/// Every item a comparison of trees gives, and the error it ends with.
type FileOutcome = (Vec<(RepoPath, Change<File>)>, Option<DiffError<Failed>>);

fn diff_files_after(
    before: Option<TreeId>,
    after_tree: Option<TreeId>,
    key: &RepoPath,
    store: &mut Store,
) -> FileOutcome {
    let (items, error, _) = drain!(
        tree::diff_files_after_async(before, after_tree, key, store),
        usize::MAX
    );
    (items, error)
}

/// 100,000 files in 1,000 directories of 100: `dir000/f00000` to `dir999/f99999`.
fn hundred_thousand_files() -> Files {
    (0..100_000)
        .map(|i| (path(&format!("dir{:03}/f{i:05}", i / 100)), nth_file(i)))
        .collect()
}

/// `files` with the files at `paths` changed.
fn with_changes(files: &Files, paths: impl IntoIterator<Item = RepoPath>) -> Files {
    let mut files = files.clone();
    for at in paths {
        let file = files.get_mut(&at).unwrap();
        file.content = ContentId::of(file.content.hash().as_bytes());
    }
    files
}

#[test]
fn two_large_trees_compared_in_pages() {
    // 1,000 files changed, one in each directory: pages of 100 differences.
    let before = hundred_thousand_files();
    let after_files = with_changes(
        &before,
        (0..1_000).map(|d| path(&format!("dir{d:03}/f{:05}", d * 100 + d % 100))),
    );
    let mut objects = Objects::new();
    let (a, _) = store_files(&before, &mut objects);
    let (b, _) = store_files(&after_files, &mut objects);
    for (x, y, expected) in [
        (a, b, compare_maps(&before, &after_files)),
        (b, a, compare_maps(&after_files, &before)),
    ] {
        assert_eq!(expected.len(), 1_000);
        let mut whole = Store::of(&objects);
        let (items, error, _) = drain!(
            tree::diff_files_async(Some(x), Some(y), &mut whole),
            usize::MAX
        );
        assert_eq!((&items, error), (&expected, None));
        let mut pages: Vec<(RepoPath, Change<File>)> = Vec::new();
        let (mut reads, mut count) = (0, 0);
        loop {
            let mut store = Store::of(&objects);
            let (page, error, _) = match pages.last() {
                None => drain!(tree::diff_files_async(Some(x), Some(y), &mut store), 100),
                Some((last, _)) => drain!(
                    tree::diff_files_after_async(Some(x), Some(y), last, &mut store),
                    100
                ),
            };
            assert_eq!(error, None);
            reads += store.asked.len();
            if page.is_empty() {
                break;
            }
            if let (Some((last, _)), Some((first, _))) = (pages.last(), page.first()) {
                assert!(
                    first > last,
                    "a page starts at or before the end of the one before"
                );
            }
            count += 1;
            pages.extend(page);
        }
        assert_eq!(pages, expected);
        println!(
            "1,000 differences of two trees of 100,000 files in {count} pages: {reads} objects \
             read, {} for the whole",
            whole.asked.len()
        );
        // The whole comparison reads, on each side, every node of the top directory, since
        // each of its entries changed, and in each directory the nodes on the path to its
        // changed file: no node the two sides share.
        let mut read = 0;
        let mut deepest = (0, 0);
        for top in [x, y] {
            let nodes = nodes_of(top, &objects);
            read += nodes.len();
            deepest.0 = deepest.0.max(path_to(top, &objects, &name("dir999")).len());
            for d in 0..1_000 {
                let dir = match tree::lookup(top, &format!("dir{d:03}"), |hash| {
                    objects.get(&hash).cloned()
                }) {
                    Ok(Some(Entry::Dir { tree, .. })) => tree,
                    other => panic!("{other:?}"),
                };
                let file = name(&format!("f{:05}", d * 100 + d % 100));
                let path = path_to(dir, &objects, &file);
                deepest.1 = deepest.1.max(path.len());
                read += path.len();
            }
        }
        assert_eq!(whole.asked.len(), read);
        // Each page after the first finds its place in the two top directories and in the
        // two directories of the last file of the page before: a path in each.
        assert!(reads <= whole.asked.len() + count * 2 * (deepest.0 + deepest.1));
    }
}

/// Every node of a stored tree: its root, and the shards below it.
fn nodes_of(id: TreeId, objects: &Objects) -> Vec<Hash> {
    let mut nodes = vec![id.hash()];
    let mut shards = match TreeRoot::from_bytes(&objects[&id.hash()]).unwrap() {
        TreeRoot::Flat(_) => Vec::new(),
        TreeRoot::Sharded { pointers, .. } => pointers,
    };
    while let Some(pointer) = shards.pop() {
        nodes.push(pointer.shard.hash());
        if let TreeShard::Pointers { pointers, .. } =
            TreeShard::from_bytes(&objects[&pointer.shard.hash()]).unwrap()
        {
            shards.extend(pointers);
        }
    }
    nodes
}

#[test]
fn after_a_path_come_the_files_below_it_and_not_the_directories_above() {
    let file = nth_file(1);
    let before: Files = [("a", file), ("a.b", file), ("c/d", file), ("e/f/g", file)]
        .into_iter()
        .map(|(at, file)| (path(at), file))
        .collect();
    let after_files: Files = [
        ("a/x", file),
        ("a/z", file),
        ("a.b", file),
        ("c", file),
        ("e", file),
    ]
    .into_iter()
    .map(|(at, file)| (path(at), file))
    .collect();
    let mut objects = Objects::new();
    let (a, _) = store_files(&before, &mut objects);
    let (b, _) = store_files(&after_files, &mut objects);
    let all = compare_maps(&before, &after_files);
    for key in [
        "a", "a/x", "a/y", "a/z/w", "a.b", "b", "c", "c/d", "c/a", "e/f", "e/f/g", "0", "z",
    ] {
        let key = path(key);
        let mut store = Store::of(&objects);
        assert_eq!(
            diff_files_after(Some(a), Some(b), &key, &mut store),
            (after(all.clone(), &key), None),
            "after {key}"
        );
        let function: Result<Vec<_>, _> =
            tree::diff_files_after(Some(a), Some(b), &key, |hash| objects.get(&hash).cloned())
                .collect();
        assert_eq!(function, Ok(after(all.clone(), &key)));
    }
    // After `a`, the files below the directory `a`; after `a/x`, not the file `a`.
    let mut store = Store::of(&objects);
    let (items, _) = diff_files_after(Some(a), Some(b), &path("a"), &mut store);
    assert_eq!(items[0], (path("a/x"), Change::Added(file)));
    let (items, _) = diff_files_after(Some(a), Some(b), &path("a/x"), &mut store);
    assert_eq!(items[0], (path("a/z"), Change::Added(file)));

    // A skip before any item skips the rest of the tree, unread; after an item, the rest of
    // its directory.
    let mut asked = 0;
    let mut diff = tree::diff_files_after(Some(a), Some(b), &path("a"), |hash| {
        asked += 1;
        objects.get(&hash).cloned()
    });
    diff.skip_directory();
    assert!(diff.next().is_none());
    drop(diff);
    assert_eq!(asked, 0);
    let mut diff = tree::diff_files_after(Some(a), Some(b), &path("a"), |hash| {
        objects.get(&hash).cloned()
    });
    assert_eq!(diff.next().unwrap().unwrap().0, path("a/x"));
    diff.skip_directory();
    assert_eq!(diff.next().unwrap().unwrap().0, path("c"));

    // Equal roots read nothing.
    let mut store = Store::of(&objects);
    assert_eq!(
        diff_files_after(Some(a), Some(a), &path("c"), &mut store),
        (vec![], None)
    );
    assert_eq!(store.asked, []);
}

#[test]
fn a_comparison_of_trees_after_a_path_fails_on_the_way_with_the_side_of_what_is_wrong() {
    let before = hundred_thousand_files();
    let after_files = with_changes(&before, [path("dir500/f50001")]);
    let mut objects = Objects::new();
    let (a, _) = store_files(&before, &mut objects);
    let (b, _) = store_files(&after_files, &mut objects);
    let key = path("dir500/f50000");
    let middle = |id: TreeId| match tree::lookup(id, "dir500", |hash| objects.get(&hash).cloned()) {
        Ok(Some(Entry::Dir { tree, .. })) => tree,
        other => panic!("{other:?}"),
    };
    // The nodes on the way, a level at a time, the side before first: the paths to `dir500`
    // in the two top directories, then to `f50000` in the two directories `dir500`.
    let mut way: Vec<(Side, Hash)> = Vec::new();
    for (x, y, key) in [(a, b, "dir500"), (middle(a), middle(b), "f50000")] {
        let before = path_to(x, &objects, &name(key));
        let after_way = path_to(y, &objects, &name(key));
        assert_eq!(before.len(), after_way.len());
        for (x, y) in before.into_iter().zip(after_way) {
            way.extend([(Side::Before, x), (Side::After, y)]);
        }
    }
    assert!(
        way.len() > 4,
        "the top directories and `dir500` are sharded"
    );
    let mut store = Store::of(&objects);
    let (first, error, _) = drain!(
        tree::diff_files_after_async(Some(a), Some(b), &key, &mut store),
        1
    );
    assert_eq!(error, None);
    assert_eq!(first[0].0, path("dir500/f50001"));
    let hashes: Vec<Hash> = way.iter().map(|&(_, hash)| hash).collect();
    assert_eq!(store.asked, hashes);
    for n in 0..way.len() {
        let mut store = Store::failing_at(&objects, n);
        assert_eq!(
            diff_files_after(Some(a), Some(b), &key, &mut store),
            (vec![], Some(DiffError::Fetch(Failed(n))))
        );
        assert_eq!(store.asked.len(), n + 1, "nothing is read after a failure");
    }
    for (side, hash) in way {
        for (mut store, error) in [
            (Store::without(&objects, hash), ReadError::Missing(hash)),
            (Store::damaged(&objects, hash), ReadError::WrongHash(hash)),
        ] {
            let (_, found) = diff_files_after(Some(a), Some(b), &key, &mut store);
            assert_eq!(found, Some(DiffError::Read { side, error }));
        }
    }
}

// The place in the layout of the nodes read on the way: a node that is the last of its parent
// but not of its level must end at a cut, and stay before the next node of its level, which
// is below another parent.

/// The entries of a node of level 0.
fn shard_entries(objects: &Objects, pointer: &TreePointer) -> BTreeMap<Name, Entry> {
    match TreeShard::from_bytes(&objects[&pointer.shard.hash()]).unwrap() {
        TreeShard::Entries(entries) => entries,
        TreeShard::Pointers { .. } => panic!("expected a node of level 0"),
    }
}

/// Stores a node of level 0 holding `entries`, and returns the pointer to it, with its
/// totals.
fn put_shard(objects: &mut Objects, entries: BTreeMap<Name, Entry>) -> TreePointer {
    let tree = Tree { entries };
    let shard = TreeShard::Entries(tree.entries.clone());
    objects.insert(shard.id().hash(), shard.to_bytes());
    TreePointer {
        first: tree.entries.keys().next().unwrap().clone(),
        shard: shard.id(),
        rollup: tree.rollup(),
        count: tree.entries.len() as u64,
        entries_size: tree
            .entries
            .iter()
            .map(|(name, entry)| tree::entry_size(name, entry) as u64)
            .sum(),
    }
}

/// Stores a node of level 1 with `pointers`, and returns the pointer to it, with its totals.
fn put_inner(objects: &mut Objects, pointers: Vec<TreePointer>) -> TreePointer {
    let first = pointers[0].first.clone();
    let rollup = Rollup {
        files: pointers.iter().map(|pointer| pointer.rollup.files).sum(),
        dirs: pointers.iter().map(|pointer| pointer.rollup.dirs).sum(),
        bytes: pointers.iter().map(|pointer| pointer.rollup.bytes).sum(),
    };
    let count = pointers.iter().map(|pointer| pointer.count).sum();
    let entries_size = pointers.iter().map(|pointer| pointer.entries_size).sum();
    let shard = TreeShard::Pointers {
        level: NonZeroU8::MIN,
        pointers,
    };
    objects.insert(shard.id().hash(), shard.to_bytes());
    TreePointer {
        first,
        shard: shard.id(),
        rollup,
        count,
        entries_size,
    }
}

/// A key right after `after`, before any key that follows it, that passes the hash test of
/// level 0 of a map of `kind`: put last in a node that holds the minimum, it ends the node at a
/// cut.
fn passing_after(kind: MapKind, after: &str) -> String {
    (0..u32::MAX)
        .map(|i| format!("{after}!{i}"))
        .find(|key| boundary_hash(0, key.as_bytes()) < kind.threshold(key.len()).unwrap())
        .unwrap()
}

/// A tree of three levels laid out wrong at one node, the last node of level 0 below the
/// first node of level 1: cut short of its last entry, so that it does not end at a cut, or
/// with its last entry renamed past the first name of the next node of its level.
struct Misplaced {
    /// The tree laid out wrong.
    wrong: TreeId,
    /// The tree it was made from, with that node changed, so that a comparison reads it.
    other: Stored,
    objects: Objects,
    /// The node laid out wrong, and the error of a reader that reads it.
    error: ReadError,
    /// The first name of that node: its place.
    first: Name,
}

fn misplaced(old: &Stored, too_far: bool) -> Misplaced {
    let top = root_pointers(old);
    assert!(top.len() > 1, "several nodes of level 1");
    let TreeShard::Pointers {
        pointers: below, ..
    } = TreeShard::from_bytes(&old.objects[&top[0].shard.hash()]).unwrap()
    else {
        panic!("expected a node of level 1");
    };
    let last = below.last().unwrap().clone();
    let other = changed(old, &[last.first.as_str()]);
    let mut objects = old.objects.clone();
    objects.extend(other.objects.clone());

    let mut entries = shard_entries(&objects, &last);
    let (_, entry) = entries.pop_last().unwrap();
    if too_far {
        entries.insert(
            name(&passing_after(MapKind::Tree, top[1].first.as_str())),
            entry,
        );
    }
    let node = put_shard(&mut objects, entries);
    let error = ReadError::Layout {
        hash: node.shard.hash(),
        error: if too_far {
            LayoutError::OutOfOrder
        } else {
            LayoutError::NotClosed
        },
    };
    let mut tampered = below;
    *tampered.last_mut().unwrap() = node;
    let mut pointers = top;
    pointers[0] = put_inner(&mut objects, tampered);
    let root = TreeRoot::Sharded {
        level: NonZeroU8::new(2).unwrap(),
        pointers,
    };
    objects.insert(root.id().hash(), root.to_bytes());
    Misplaced {
        wrong: root.id(),
        other,
        objects,
        error,
        first: last.first,
    }
}

#[test]
fn a_node_that_ends_its_parent_is_checked_by_the_readers_of_trees_that_start_at_it() {
    let old = large();
    for too_far in [false, true] {
        let case = misplaced(&old, too_far);
        let key = &case.first;
        let mut store = Store::of(&case.objects);
        let (_, error, _) = drain!(tree::entries_after_async(case.wrong, key, &mut store), 1);
        assert_eq!(error, Some(FetchError::Read(case.error.clone())));

        let wrong = (Side::Before, Some(case.wrong), Some(case.other.id));
        let reversed = (Side::After, Some(case.other.id), Some(case.wrong));
        for (side, before, after_tree) in [wrong, reversed] {
            let refused = Some(DiffError::Read {
                side,
                error: case.error.clone(),
            });
            let mut store = Store::of(&case.objects);
            assert_eq!(diff_after(before, after_tree, key, &mut store).1, refused);
            let mut store = Store::of(&case.objects);
            let key = RepoPath::from(key.clone());
            assert_eq!(
                diff_files_after(before, after_tree, &key, &mut store).1,
                refused
            );
        }
    }
}

#[test]
fn a_node_that_ends_its_parent_is_checked_by_a_walk_of_file_changes_that_starts_at_it() {
    let (_, top, objects) = large_changes();
    let FileChangeList::Pointers {
        level,
        pointers: top_pointers,
    } = FileChangeList::from_bytes(&objects[&top.hash()]).unwrap()
    else {
        panic!("expected a top node of pointers");
    };
    assert!(top_pointers.len() > 1, "several nodes of level 1");
    let FileChangeList::Pointers {
        pointers: below, ..
    } = FileChangeList::from_bytes(&objects[&top_pointers[0].node.hash()]).unwrap()
    else {
        panic!("expected a node of level 1");
    };
    let last = below.last().unwrap().clone();
    let FileChangeList::Changes(changes) =
        FileChangeList::from_bytes(&objects[&last.node.hash()]).unwrap()
    else {
        panic!("expected a node of level 0");
    };
    for too_far in [false, true] {
        let mut objects = objects.clone();
        let mut changes = changes.clone();
        let (_, change) = changes.pop_last().unwrap();
        if too_far {
            changes.insert(
                path(&passing_after(
                    MapKind::FileChanges,
                    top_pointers[1].first.as_str(),
                )),
                change,
            );
        }
        let node = put_list(&mut objects, &FileChangeList::Changes(changes));
        let error = ReadError::Layout {
            hash: node.node.hash(),
            error: if too_far {
                LayoutError::OutOfOrder
            } else {
                LayoutError::NotClosed
            },
        };
        let mut tampered = below.clone();
        *tampered.last_mut().unwrap() = node;
        let inner = FileChangeList::Pointers {
            level: NonZeroU8::MIN,
            pointers: tampered,
        };
        let mut pointers = top_pointers.clone();
        pointers[0] = put_list(&mut objects, &inner);
        let wrong = put_list(&mut objects, &FileChangeList::Pointers { level, pointers }).node;

        let mut store = Store::of(&objects);
        let (_, found, _) = drain!(
            changeset::file_changes_after_async(wrong, &last.first, &mut store),
            1
        );
        assert_eq!(found, Some(FetchError::Read(error)));
    }
}

/// Stores a node of a list of changes, and returns the pointer to it, with its totals.
fn put_list(objects: &mut Objects, node: &FileChangeList) -> FileChangePointer {
    let (first, count, entries_size) = match node {
        FileChangeList::Changes(changes) => (
            changes.keys().next().unwrap().clone(),
            changes.len() as u64,
            changes
                .iter()
                .map(|(at, change)| changeset::file_change_size(at, change) as u64)
                .sum(),
        ),
        FileChangeList::Pointers { pointers, .. } => (
            pointers[0].first.clone(),
            pointers.iter().map(|pointer| pointer.count).sum(),
            pointers.iter().map(|pointer| pointer.entries_size).sum(),
        ),
    };
    objects.insert(node.id().hash(), node.to_bytes());
    FileChangePointer {
        first,
        node: node.id(),
        count,
        entries_size,
    }
}
