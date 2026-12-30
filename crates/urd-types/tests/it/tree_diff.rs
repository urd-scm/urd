//! Comparing stored trees ([`tree::diff`], [`tree::diff_async`]): the items are what comparing
//! the lists of entries gives, the objects read are exactly the nodes of each layout that the
//! other does not hold, and errors say on which side an object is wrong. Comparing them file by
//! file ([`tree::diff_files`], [`tree::diff_files_async`]): the items are what comparing the
//! sets of files gives, and only the directories that differ are read.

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
use urd_types::changeset::FileKind;
use urd_types::id::{ContentId, TreeId};
use urd_types::object::Object;
use urd_types::path::{Name, PathError, RepoPath};
use urd_types::shard::{
    Change, Cutter, DiffError, Fetch, LayoutError, MapKind, ReadError, Side, boundary_hash,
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

// Trees.

fn name(s: &str) -> Name {
    Name::new(s).unwrap()
}

/// The entry of the `i`-th name of the generated directories.
fn nth_entry(i: u32) -> Entry {
    Entry::File {
        content: ContentId::of(&i.to_le_bytes()),
        size: u64::from(i),
        kind: FileKind::Regular,
    }
}

/// Another entry, of the same size as `entry`.
fn same_size(entry: &Entry) -> Entry {
    match *entry {
        Entry::File {
            content,
            size,
            kind,
        } => Entry::File {
            content: ContentId::of(content.hash().as_bytes()),
            size,
            kind,
        },
        Entry::Dir { .. } | Entry::Conflict { .. } => {
            panic!("the generated directories hold files")
        }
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

/// `old` with the entries `edits` puts or removes, stored.
fn edited(old: &Stored, edits: &[(Name, Option<Entry>)]) -> Stored {
    let mut tree = old.tree.clone();
    for (name, entry) in edits {
        match entry {
            Some(entry) => tree.entries.insert(name.clone(), *entry),
            None => tree.entries.remove(name),
        };
    }
    stored(tree)
}

/// `old` with the entries `names` changed to others of the same size.
fn changed_all(old: &Stored, names: &[String]) -> Stored {
    let mut edits: Vec<(Name, Option<Entry>)> = names
        .iter()
        .map(|name| {
            let entry = same_size(&old.tree.entries[name.as_str()]);
            (self::name(name), Some(entry))
        })
        .collect();
    edits.sort_by(|(a, _), (b, _)| a.cmp(b));
    edited(old, &edits)
}

/// `old` with the entry `name` changed to another of the same size.
fn changed(old: &Stored, name: &str) -> Stored {
    changed_all(old, &[name.to_owned()])
}

/// The names of ten entries far apart in [`large`].
fn spread() -> Vec<String> {
    (0..10)
        .map(|i| format!("f{}", i * 10_000 + 5_000))
        .collect()
}

/// The nodes of a stored tree, its root included.
fn nodes(id: TreeId, objects: &Objects) -> BTreeSet<Hash> {
    let mut nodes = BTreeSet::from([id.hash()]);
    let mut level = match TreeRoot::from_bytes(&objects[&id.hash()]).unwrap() {
        TreeRoot::Flat(_) => return nodes,
        TreeRoot::Sharded { pointers, .. } => pointers,
    };
    while !level.is_empty() {
        let mut below = Vec::new();
        for pointer in &level {
            nodes.insert(pointer.shard.hash());
            if let TreeShard::Pointers { pointers, .. } =
                TreeShard::from_bytes(&objects[&pointer.shard.hash()]).unwrap()
            {
                below.extend(pointers);
            }
        }
        level = below;
    }
    nodes
}

/// The number of levels of a stored tree: 1 if it is flat.
fn depth(stored: &Stored) -> usize {
    let root = TreeRoot::from_bytes(&stored.objects[&stored.id.hash()]).unwrap();
    usize::from(root.level()) + 1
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

/// What comparing two lists of entries gives.
fn compare_lists(before: &Tree, after: &Tree) -> Vec<(Name, Change<Entry>)> {
    compare_maps(&before.entries, &after.entries)
}

/// Every item a comparison gives, and the error it ends with, if any.
type Outcome = (Vec<(Name, Change<Entry>)>, Option<DiffError<Failed>>);

/// Compares `before` and `after` with `store`, to the end or the first error.
fn diff(before: Option<TreeId>, after: Option<TreeId>, store: &mut Store) -> Outcome {
    let mut diff = tree::diff_async(before, after, store);
    let mut items = Vec::new();
    loop {
        match run(diff.next()).0 {
            Some(Ok(item)) => items.push(item),
            Some(Err(error)) => {
                // After an error, a comparison gives nothing more.
                assert!(run(diff.next()).0.is_none());
                return (items, Some(error));
            }
            None => return (items, None),
        }
    }
}

/// Compares two stored trees both ways, and checks the laws: the items are what comparing the
/// two lists gives, the function form gives what the `async` one gives, and the objects read
/// are exactly the nodes of each layout that the other does not hold, each once. Returns the
/// number of objects read.
fn check(before: &Stored, after: &Stored) -> usize {
    let mut objects = before.objects.clone();
    objects.extend(after.objects.clone());
    let expected: BTreeSet<Hash> = if before.id == after.id {
        BTreeSet::new()
    } else {
        let (a, b) = (nodes(before.id, &objects), nodes(after.id, &objects));
        a.symmetric_difference(&b).copied().collect()
    };
    let mut reads = None;
    for (a, b) in [(before, after), (after, before)] {
        let mut store = Store::of(&objects);
        let (items, error) = diff(Some(a.id), Some(b.id), &mut store);
        assert_eq!(error, None);
        assert_eq!(items, compare_lists(&a.tree, &b.tree));
        let read: BTreeSet<Hash> = store.asked.iter().copied().collect();
        assert_eq!(read.len(), store.asked.len(), "an object read twice");
        assert_eq!(
            read, expected,
            "not exactly the nodes one layout holds and the other does not"
        );
        let function: Result<Vec<_>, _> =
            tree::diff(Some(a.id), Some(b.id), |hash| objects.get(&hash).cloned()).collect();
        assert_eq!(function, Ok(items));
        reads = Some(store.asked.len());
    }
    reads.unwrap()
}

/// A put of a new entry at `name`.
fn put(s: &str, i: u32) -> (Name, Option<Entry>) {
    (name(s), Some(nth_entry(i)))
}

// The law, case by case.

#[test]
fn equal_trees_read_nothing() {
    for n in [0, 100, 5_000, 100_000] {
        let stored = stored(generated(n));
        assert_eq!(check(&stored, &stored), 0);
    }
    // Nothing against nothing.
    let mut store = Store::default();
    assert_eq!(diff(None, None, &mut store), (Vec::new(), None));
    assert_eq!(store.asked, []);
}

#[test]
fn nothing_against_a_directory_and_back() {
    for n in [0, 100, 5_000, 20_000] {
        let stored = stored(generated(n));
        let all: Vec<(Name, Change<Entry>)> = stored
            .tree
            .entries
            .iter()
            .map(|(name, entry)| (name.clone(), Change::Added(*entry)))
            .collect();
        let mut store = Store::of(&stored.objects);
        assert_eq!(diff(None, Some(stored.id), &mut store), (all, None));
        let read: BTreeSet<Hash> = store.asked.iter().copied().collect();
        assert_eq!(read, nodes(stored.id, &stored.objects));
        assert_eq!(read.len(), store.asked.len());
        let mut store = Store::of(&stored.objects);
        let (items, error) = diff(Some(stored.id), None, &mut store);
        assert_eq!(error, None);
        assert!(
            items
                .iter()
                .all(|(name, change)| *change == Change::Removed(stored.tree.entries[name]))
        );
        assert_eq!(items.len(), stored.tree.entries.len());
    }
}

#[test]
fn a_flat_directory_against_a_sharded_one() {
    // 49 files, within the flat limit.
    let flat = stored(generated(49));
    assert_eq!(depth(&flat), 1);
    for n in [5_000, 20_000] {
        let sharded = stored(generated(n));
        assert!(depth(&sharded) > 1);
        check(&flat, &sharded);
        // The same names, other entries: everything differs.
        let mut other = flat.tree.clone();
        for entry in other.entries.values_mut() {
            *entry = same_size(entry);
        }
        check(&stored(other), &sharded);
    }
}

/// A directory of 100,000 entries, three levels deep.
fn large() -> Stored {
    let old = stored(generated(100_000));
    assert_eq!(depth(&old), 3);
    old
}

/// The names of each node of level 0 of a stored tree, in order.
fn leaves(stored: &Stored) -> Vec<Vec<Name>> {
    let mut leaves = Vec::new();
    let TreeRoot::Sharded { pointers, .. } =
        TreeRoot::from_bytes(&stored.objects[&stored.id.hash()]).unwrap()
    else {
        panic!("expected a sharded root");
    };
    let mut shards: Vec<_> = pointers.into_iter().rev().map(|p| p.shard).collect();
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

/// A name right after `after`, before any name that follows it, that passes the hash test of
/// level 0: put in a node that holds the minimum before it, it cuts the node in two.
fn passing_after(after: &Name) -> Name {
    (0..u32::MAX)
        .map(|i| format!("{after}!{i}"))
        .find(|name| {
            boundary_hash(0, name.as_bytes()) < MapKind::Tree.threshold(name.len()).unwrap()
        })
        .map(|name| Name::new(name).unwrap())
        .unwrap()
}

/// The position of the first of `items`, names with the sizes of their entries, at which the
/// cut rule ends a node of level 0.
fn first_cut<'a>(items: impl IntoIterator<Item = (&'a Name, usize)>) -> Option<usize> {
    let mut cutter = Cutter::new(MapKind::Tree, 0);
    items
        .into_iter()
        .position(|(name, size)| cutter.push(name.as_str().as_bytes(), size).unwrap())
}

#[test]
fn one_difference_in_a_large_directory_reads_a_node_per_level_and_side() {
    let old = large();
    let d = depth(&old);
    let leaves = leaves(&old);
    let sized = |names: &'_ [Name]| -> Vec<(Name, usize)> {
        names
            .iter()
            .map(|name| {
                (
                    name.clone(),
                    tree::entry_size(name, &old.tree.entries[name]),
                )
            })
            .collect()
    };
    let ends = |items: &[(Name, usize)]| {
        first_cut(items.iter().map(|(name, size)| (name, *size))) == Some(items.len() - 1)
    };
    // From the middle, the first node whose last name, removed, joins it to the next: the
    // rule makes one node of the rest of it and the next, which ends at a cut.
    let joined = (leaves.len() / 2..leaves.len() - 2)
        .find(|&i| {
            let mut items = sized(&leaves[i][..leaves[i].len() - 1]);
            items.extend(sized(&leaves[i + 1]));
            ends(&items)
        })
        .unwrap();
    let cut = leaves[joined].last().unwrap().clone();
    // From the middle, the first name after which a name that passes the hash test cuts its
    // node in two: what comes before it ends there, and the rest of the node still ends at
    // its last name.
    let split = leaves[leaves.len() / 2..leaves.len() - 1]
        .iter()
        .find_map(|node| {
            (0..node.len() - 1).find_map(|k| {
                let split = passing_after(&node[k]);
                let mut before = sized(&node[..=k]);
                before.push((split.clone(), tree::entry_size(&split, &nth_entry(1))));
                (ends(&before) && ends(&sized(&node[k + 1..]))).then_some(split)
            })
        })
        .unwrap();
    let cases: Vec<(&str, Stored)> = vec![
        ("a change of the first entry", changed(&old, "f0")),
        ("a change in the middle", changed(&old, "f50000")),
        ("a change of the last entry", changed(&old, "f99999")),
        ("a put before the first name", edited(&old, &[put("a", 1)])),
        ("a put after the last name", edited(&old, &[put("z", 1)])),
        (
            "a removal in the middle",
            edited(&old, &[(name("f50000"), None)]),
        ),
        ("a put in the middle", edited(&old, &[put("f50000!", 1)])),
        (
            "a removal of a node's last name, which joins two nodes",
            edited(&old, &[(cut, None)]),
        ),
        (
            "a put that cuts a node in two",
            edited(&old, &[(split, Some(nth_entry(1)))]),
        ),
    ];
    for (i, (case, new)) in cases.iter().enumerate() {
        let reads = check(&old, new);
        println!("{case}: {reads} objects read");
        // An entry of the same size changes one node per level: the path to it on each side.
        if i < 3 {
            assert_eq!(reads, 2 * d, "{case}");
        }
        // And one more node on a side where a cut moved.
        assert!(reads <= 2 * d + 2, "{case}: {reads} objects read");
    }
    // The two edits that move a cut do.
    assert_eq!(self::leaves(&cases[7].1).len(), leaves.len() - 1);
    assert_eq!(self::leaves(&cases[8].1).len(), leaves.len() + 1);
}

#[test]
fn ten_differences_read_a_node_per_level_side_and_difference_at_most() {
    let old = large();
    let d = depth(&old);
    let names = spread();
    let mut removals: Vec<_> = names.iter().map(|at| (name(at), None)).collect();
    let mut puts: Vec<_> = (0..)
        .zip(&names)
        .map(|(i, at)| put(&format!("{at}!"), i))
        .collect();
    removals.sort_by(|(a, _), (b, _)| a.cmp(b));
    puts.sort_by(|(a, _), (b, _)| a.cmp(b));
    for (case, new) in [
        ("ten changes", changed_all(&old, &names)),
        ("ten removals", edited(&old, &removals)),
        ("ten puts", edited(&old, &puts)),
    ] {
        let reads = check(&old, &new);
        println!("{case} far apart: {reads} objects read");
        assert!(reads <= 10 * 2 * d, "{case}: {reads} objects read");
    }
    // Side by side, they share their nodes.
    let mut side_by_side: Vec<_> = (0..10)
        .map(|i| (name(&format!("f5000{i}")), None))
        .collect();
    side_by_side.sort_by(|(a, _), (b, _)| a.cmp(b));
    let reads = check(&old, &edited(&old, &side_by_side));
    println!("ten removals side by side: {reads} objects read");
    assert!(reads <= 2 * d + 2);
}

#[test]
fn the_last_node_of_a_level_differs() {
    // Two levels, then three: the last entry changed, and an entry put after the last name.
    for n in [5_000, 20_000] {
        let old = stored(generated(n));
        let last = old.tree.entries.keys().next_back().unwrap().clone();
        let d = depth(&old);
        for new in [
            changed(&old, last.as_str()),
            edited(&old, &[(last, None)]),
            edited(&old, &[put("z", 1)]),
        ] {
            let reads = check(&old, &new);
            assert!(reads <= 2 * d + 2, "{reads} objects read");
        }
    }
}

#[test]
fn two_directories_that_share_no_node_are_read_whole() {
    let old = stored(generated(20_000));
    let mut other = old.tree.clone();
    for entry in other.entries.values_mut() {
        *entry = same_size(entry);
    }
    let new = stored(other);
    let all = nodes(old.id, &old.objects).len() + nodes(new.id, &new.objects).len();
    assert_eq!(check(&old, &new), all);
}

// Directories whose names defeat the rule.

/// `n` names of eight bytes, from a counter, that pass the hash test of level 0 or don't.
fn names_that(pass: bool, n: usize) -> Vec<Name> {
    let threshold = MapKind::Tree.threshold(8).unwrap();
    (0..u32::MAX)
        .map(|i| format!("p{i:07}"))
        .filter(|name| (boundary_hash(0, name.as_bytes()) < threshold) == pass)
        .take(n)
        .map(|name| Name::new(name).unwrap())
        .collect()
}

/// A directory of `names`, all with the same entry.
fn same_entries(names: &[Name]) -> Tree {
    Tree {
        entries: names
            .iter()
            .map(|name| (name.clone(), nth_entry(0)))
            .collect(),
    }
}

#[test]
fn directories_whose_cuts_never_fall_in_step_again_are_compared_right() {
    // No natural cut, so that an entry put near the start moves every forced cut after it;
    // and every name passing the hash test, with entries of one size, so that every node ends
    // at the minimum and one entry more or less moves every cut after it.
    for names in [names_that(false, 4_000), names_that(true, 1_500)] {
        let old = stored(same_entries(&names));
        assert!(depth(&old) > 1);
        let after = Name::new(format!("{}!", names[3])).unwrap();
        for new in [
            edited(&old, &[(after.clone(), Some(nth_entry(0)))]),
            edited(&old, &[(names[3].clone(), None)]),
        ] {
            // The two share no node: both are read whole, each node once.
            let whole = nodes(old.id, &old.objects).len() + nodes(new.id, &new.objects).len();
            let reads = check(&old, &new);
            println!(
                "{} entries, one edit near the start: {reads} of {whole} objects read",
                names.len(),
            );
            assert_eq!(reads, whole);
        }
    }
}

// Failures.

#[test]
fn a_missing_or_damaged_object_is_refused_on_its_side() {
    let old = stored(generated(20_000));
    let new = changed(&old, "f12345");
    let mut objects = old.objects.clone();
    objects.extend(new.objects.clone());
    let only = |a: &Stored, b: &Stored| -> Vec<Hash> {
        let (a, b) = (nodes(a.id, &a.objects), nodes(b.id, &b.objects));
        a.difference(&b).copied().collect()
    };
    for (side, hashes) in [
        (Side::Before, only(&old, &new)),
        (Side::After, only(&new, &old)),
    ] {
        // The root and the nodes below it where the two differ.
        assert_eq!(hashes.len(), depth(&old));
        for hash in hashes {
            let mut missing = Store::of(&objects);
            missing.objects.remove(&hash);
            let (_, error) = diff(Some(old.id), Some(new.id), &mut missing);
            assert_eq!(
                error,
                Some(DiffError::Read {
                    side,
                    error: ReadError::Missing(hash)
                })
            );
            let mut damaged = Store::of(&objects);
            damaged.objects.get_mut(&hash).unwrap()[3] ^= 1;
            let (_, error) = diff(Some(old.id), Some(new.id), &mut damaged);
            assert_eq!(
                error,
                Some(DiffError::Read {
                    side,
                    error: ReadError::WrongHash(hash)
                })
            );
        }
    }
}

#[test]
fn damage_where_the_two_are_equal_is_not_seen() {
    // The contract: a comparison checks what it reads, as a reader does, and reads only the
    // nodes one layout holds and the other does not. A node both hold is passed over, unread,
    // damaged or not: the store vouches for what it holds, and a whole read or a check of the
    // layout finds it.
    let old = stored(generated(20_000));
    let new = changed(&old, "f12345");
    let mut objects = old.objects.clone();
    objects.extend(new.objects.clone());
    let (a, b) = (nodes(old.id, &objects), nodes(new.id, &objects));
    let shared: Vec<Hash> = a.intersection(&b).copied().collect();
    assert!(shared.len() > 10);
    let mut store = Store::of(&objects);
    for hash in &shared {
        store.objects.get_mut(hash).unwrap()[3] ^= 1;
    }
    let (items, error) = diff(Some(old.id), Some(new.id), &mut store);
    assert_eq!(error, None);
    assert_eq!(items, compare_lists(&old.tree, &new.tree));
}

#[test]
fn a_store_that_fails_at_any_fetch_gives_its_error_and_nothing_else() {
    let old = large();
    let new = changed_all(&old, &spread());
    let mut objects = old.objects.clone();
    objects.extend(new.objects.clone());
    let reads = check(&old, &new);
    let all = compare_lists(&old.tree, &new.tree);
    for n in 0..reads {
        let mut store = Store {
            fail_at: Some(n),
            ..Store::of(&objects)
        };
        let (items, error) = diff(Some(old.id), Some(new.id), &mut store);
        assert_eq!(error, Some(DiffError::Fetch(Failed(n))));
        assert_eq!(store.asked.len(), n + 1, "nothing is read after a failure");
        assert_eq!(items[..], all[..items.len()]);
    }
}

#[test]
fn a_comparison_waits_as_long_as_the_store_makes_it() {
    let old = large();
    let new = changed(&old, "f50000");
    let mut objects = old.objects.clone();
    objects.extend(new.objects.clone());
    let reads = check(&old, &new);
    let mut store = Store {
        wait: true,
        ..Store::of(&objects)
    };
    let mut comparison = tree::diff_async(Some(old.id), Some(new.id), &mut store);
    let mut items = Vec::new();
    let mut waits = 0;
    loop {
        let (item, waited) = run(comparison.next());
        waits += waited;
        match item {
            Some(item) => items.push(item.unwrap()),
            None => break,
        }
    }
    assert_eq!(items, compare_lists(&old.tree, &new.tree));
    assert_eq!(waits, reads);
}

#[test]
fn the_future_of_a_comparison_is_send_when_the_store_is() {
    fn is_send<T: Send>(_: &T) {}
    let stored = stored(generated(100));
    let mut comparison = tree::diff_async(None, Some(stored.id), Store::of(&stored.objects));
    is_send(&comparison.next());
}

#[test]
fn the_errors_of_a_comparison_say_where_they_come_from() {
    use std::error::Error;

    let hash = Hash::from_bytes([0; 32]);
    let cases: [(DiffError<Failed>, &str); 3] = [
        (
            DiffError::Fetch(Failed(3)),
            "fetching an object: the store failed at fetch 3",
        ),
        (
            DiffError::Read {
                side: Side::Before,
                error: ReadError::Missing(hash),
            },
            "before: object 0000000000000000000000000000000000000000000000000000000000000000 \
             is missing",
        ),
        (
            DiffError::Read {
                side: Side::After,
                error: ReadError::WrongHash(hash),
            },
            "after: the bytes given for object \
             0000000000000000000000000000000000000000000000000000000000000000 don't hash to it",
        ),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
        assert!(error.source().is_some());
    }
}

/// The pointers of a sharded root.
fn root_pointers(stored: &Stored) -> Vec<TreePointer> {
    match TreeRoot::from_bytes(&stored.objects[&stored.id.hash()]).unwrap() {
        TreeRoot::Sharded { pointers, .. } => pointers,
        TreeRoot::Flat(_) => panic!("expected a sharded root"),
    }
}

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

/// Stores a root of level 1 with `pointers`, and returns its id.
fn put_root(objects: &mut Objects, pointers: Vec<TreePointer>) -> TreeId {
    let root = TreeRoot::Sharded {
        level: NonZeroU8::MIN,
        pointers,
    };
    objects.insert(root.id().hash(), root.to_bytes());
    root.id()
}

#[test]
fn a_node_out_of_its_layout_where_the_two_differ_is_refused_on_its_side() {
    let old = stored(generated(2_000));
    assert_eq!(depth(&old), 2);
    let pointers = root_pointers(&old);
    // The other tree differs from the old one in the second node of level 0 only.
    let other = changed(&old, pointers[1].first.as_str());
    let mut objects = old.objects.clone();
    objects.extend(other.objects.clone());

    // A pointer that does not carry the totals of its node, against a node that differs.
    let mut tampered = pointers.clone();
    tampered[1].count += 1;
    let wrong_totals = (
        put_root(&mut objects, tampered),
        other.id,
        pointers[1].shard.hash(),
        LayoutError::Totals,
    );

    // A node that is not the last of its level, and does not end at a cut: its last entry
    // moved to the next node.
    let mut first = shard_entries(&objects, &pointers[1]);
    let mut second = shard_entries(&objects, &pointers[2]);
    let (moved, entry) = first.pop_last().unwrap();
    second.insert(moved, entry);
    let mut tampered = pointers.clone();
    tampered[1] = put_shard(&mut objects, first);
    tampered[2] = put_shard(&mut objects, second);
    let not_closed = (
        put_root(&mut objects, tampered.clone()),
        other.id,
        tampered[1].shard.hash(),
        LayoutError::NotClosed,
    );

    // A pointer to the node the old tree has there, under another first key: the two
    // pointers name the same node, but not at the same place, so it is read, and refused.
    let entries = shard_entries(&objects, &pointers[1]);
    let mut tampered = pointers.clone();
    tampered[1].first = entries.keys().nth(1).unwrap().clone();
    let first_key = (
        put_root(&mut objects, tampered),
        old.id,
        pointers[1].shard.hash(),
        LayoutError::FirstKey,
    );

    for (wrong, against, hash, error) in [wrong_totals, not_closed, first_key] {
        let error = ReadError::Layout { hash, error };
        let mut store = Store::of(&objects);
        let refused = DiffError::Read {
            side: Side::Before,
            error: error.clone(),
        };
        assert_eq!(
            diff(Some(wrong), Some(against), &mut store).1,
            Some(refused)
        );
        let mut store = Store::of(&objects);
        let refused = DiffError::Read {
            side: Side::After,
            error,
        };
        assert_eq!(
            diff(Some(against), Some(wrong), &mut store).1,
            Some(refused)
        );
    }
}

/// Stores a node of level 1 with `pointers`, and returns the pointer to it, with its totals.
fn put_inner(objects: &mut Objects, pointers: Vec<TreePointer>) -> TreePointer {
    let pointer = TreePointer {
        first: pointers[0].first.clone(),
        shard: TreeShard::Entries(BTreeMap::new()).id(),
        rollup: Rollup {
            files: pointers.iter().map(|pointer| pointer.rollup.files).sum(),
            dirs: pointers.iter().map(|pointer| pointer.rollup.dirs).sum(),
            bytes: pointers.iter().map(|pointer| pointer.rollup.bytes).sum(),
        },
        count: pointers.iter().map(|pointer| pointer.count).sum(),
        entries_size: pointers.iter().map(|pointer| pointer.entries_size).sum(),
    };
    let shard = TreeShard::Pointers {
        level: NonZeroU8::MIN,
        pointers,
    };
    objects.insert(shard.id().hash(), shard.to_bytes());
    TreePointer {
        shard: shard.id(),
        ..pointer
    }
}

#[test]
fn a_node_that_ends_its_parent_but_not_its_level_must_end_at_a_cut() {
    let old = large();
    let top = root_pointers(&old);
    assert!(top.len() > 1, "several nodes of level 1");
    // The last node of level 0 below the first node of level 1: the last of its parent, and
    // not the last of its level.
    let TreeShard::Pointers {
        pointers: below, ..
    } = TreeShard::from_bytes(&old.objects[&top[0].shard.hash()]).unwrap()
    else {
        panic!("expected a node of level 1");
    };
    let last = below.last().unwrap().clone();
    // The other tree differs from the old one in that node only.
    let other = changed(&old, last.first.as_str());
    let mut objects = old.objects.clone();
    objects.extend(other.objects.clone());

    // Without its last entry, the node does not end at a cut.
    let mut entries = shard_entries(&objects, &last);
    entries.pop_last();
    let cut_short = put_shard(&mut objects, entries);
    let hash = cut_short.shard.hash();
    let mut tampered = below;
    *tampered.last_mut().unwrap() = cut_short;
    let mut pointers = top;
    pointers[0] = put_inner(&mut objects, tampered);
    let root = TreeRoot::Sharded {
        level: NonZeroU8::new(2).unwrap(),
        pointers,
    };
    objects.insert(root.id().hash(), root.to_bytes());
    let wrong = root.id();

    let error = ReadError::Layout {
        hash,
        error: LayoutError::NotClosed,
    };
    let mut store = Store::of(&objects);
    let refused = DiffError::Read {
        side: Side::Before,
        error: error.clone(),
    };
    assert_eq!(
        diff(Some(wrong), Some(other.id), &mut store).1,
        Some(refused)
    );
    let mut store = Store::of(&objects);
    let refused = DiffError::Read {
        side: Side::After,
        error,
    };
    assert_eq!(
        diff(Some(other.id), Some(wrong), &mut store).1,
        Some(refused)
    );
}

#[test]
fn a_node_that_ends_its_parent_must_stay_before_the_next_node_of_its_level() {
    let old = large();
    let top = root_pointers(&old);
    assert!(top.len() > 1, "several nodes of level 1");
    // The last node of level 0 below the first node of level 1. The node that follows it on
    // its level is below another parent: its first name is that parent's.
    let TreeShard::Pointers {
        pointers: below, ..
    } = TreeShard::from_bytes(&old.objects[&top[0].shard.hash()]).unwrap()
    else {
        panic!("expected a node of level 1");
    };
    let last = below.last().unwrap().clone();
    let next_first = top[1].first.clone();
    // The other tree differs from the old one in that node only.
    let other = changed(&old, last.first.as_str());
    let mut objects = old.objects.clone();
    objects.extend(other.objects.clone());

    // Its last entry under a name that comes after the first name of the next node, and
    // that still ends the node at a cut: alone, the node is right.
    let mut entries = shard_entries(&objects, &last);
    let (_, entry) = entries.pop_last().unwrap();
    entries.insert(passing_after(&next_first), entry);
    let too_far = put_shard(&mut objects, entries);
    let hash = too_far.shard.hash();
    let mut tampered = below;
    *tampered.last_mut().unwrap() = too_far;
    let mut pointers = top;
    pointers[0] = put_inner(&mut objects, tampered);
    let root = TreeRoot::Sharded {
        level: NonZeroU8::new(2).unwrap(),
        pointers,
    };
    objects.insert(root.id().hash(), root.to_bytes());
    let wrong = root.id();

    let error = ReadError::Layout {
        hash,
        error: LayoutError::OutOfOrder,
    };
    let mut store = Store::of(&objects);
    let refused = DiffError::Read {
        side: Side::Before,
        error: error.clone(),
    };
    assert_eq!(
        diff(Some(wrong), Some(other.id), &mut store).1,
        Some(refused)
    );
    let mut store = Store::of(&objects);
    let refused = DiffError::Read {
        side: Side::After,
        error,
    };
    assert_eq!(
        diff(Some(other.id), Some(wrong), &mut store).1,
        Some(refused)
    );
}

// Trees to any depth.

/// A tree as its set of files.
type Files = BTreeMap<RepoPath, File>;

fn path(s: &str) -> RepoPath {
    RepoPath::new(s).unwrap()
}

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
    for (path, file) in files {
        match path.as_str().split_once('/') {
            None => {
                let entry = Entry::File {
                    content: file.content,
                    size: file.size,
                    kind: file.kind,
                };
                tree.entries.insert(name(path.as_str()), entry);
            }
            Some((first, rest)) => {
                let files = below.entry(name(first)).or_default();
                files.insert(self::path(rest), *file);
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

/// Every item a comparison of whole trees gives, and the error it ends with, if any.
type FileOutcome = (Vec<(RepoPath, Change<File>)>, Option<DiffError<Failed>>);

/// Compares the trees `before` and `after` file by file with `store`, to the end or the
/// first error.
fn diff_files(before: Option<TreeId>, after: Option<TreeId>, store: &mut Store) -> FileOutcome {
    let mut diff = tree::diff_files_async(before, after, store);
    let mut items = Vec::new();
    loop {
        match run(diff.next()).0 {
            Some(Ok(item)) => items.push(item),
            Some(Err(error)) => {
                assert!(run(diff.next()).0.is_none());
                return (items, Some(error));
            }
            None => return (items, None),
        }
    }
}

/// Stores two trees, compares them file by file both ways, and checks the law: the items are
/// what comparing the two sets of files gives, and the function form gives them too. Returns
/// the store, the two ids and the hashes the first comparison read.
fn check_files(before: &Files, after: &Files) -> (Objects, TreeId, TreeId, Vec<Hash>) {
    let mut objects = Objects::new();
    let (a, _) = store_files(before, &mut objects);
    let (b, _) = store_files(after, &mut objects);
    let mut read = None;
    for ((x, files_x), (y, files_y)) in [((a, before), (b, after)), ((b, after), (a, before))] {
        let mut store = Store::of(&objects);
        let (items, error) = diff_files(Some(x), Some(y), &mut store);
        assert_eq!(error, None);
        assert_eq!(items, compare_maps(files_x, files_y));
        let function: Result<Vec<_>, _> =
            tree::diff_files(Some(x), Some(y), |hash| objects.get(&hash).cloned()).collect();
        assert_eq!(function, Ok(items));
        read.get_or_insert(store.asked);
    }
    (objects, a, b, read.unwrap())
}

/// 100,000 files in 1,000 directories of 100: `dir000/f00000` to `dir999/f99999`.
fn hundred_thousand_files() -> Files {
    (0..100_000)
        .map(|i| (path(&format!("dir{:03}/f{i:05}", i / 100)), nth_file(i)))
        .collect()
}

/// `files` with the file at `at` changed.
fn with_change(files: &Files, at: &str) -> Files {
    let mut files = files.clone();
    let file = files.get_mut(&path(at)).unwrap();
    file.content = ContentId::of(file.content.hash().as_bytes());
    files
}

#[test]
fn one_file_changed_in_a_large_tree_reads_only_the_path_to_it() {
    let before = hundred_thousand_files();
    let after = with_change(&before, "dir500/f50000");
    let (objects, a, b, read) = check_files(&before, &after);
    // The nodes on the path to the entry of `dir500` in the two top directories, and on the
    // path to the file in the two trees of `dir500`: the nodes of each that the other does
    // not hold. Each of the four is sharded, in two levels.
    let middle = |id: TreeId| match tree::lookup(id, "dir500", |hash| objects.get(&hash).cloned()) {
        Ok(Some(Entry::Dir { tree, .. })) => tree,
        other => panic!("{other:?}"),
    };
    let differing = |x: TreeId, y: TreeId| -> BTreeSet<Hash> {
        nodes(x, &objects)
            .symmetric_difference(&nodes(y, &objects))
            .copied()
            .collect()
    };
    let mut expected = differing(a, b);
    assert_eq!(expected.len(), 4);
    expected.extend(differing(middle(a), middle(b)));
    println!(
        "one file of 100,000 in 1,000 directories: {} objects read",
        read.len()
    );
    assert_eq!(read.iter().copied().collect::<BTreeSet<_>>(), expected);
    assert_eq!(read.len(), 8);

    // The same, with a directory of 20,000 files on the path: three levels on each side.
    let mut before = before;
    before.extend((0..20_000).map(|i| (path(&format!("big/f{i}")), nth_file(i))));
    let after = with_change(&before, "big/f12345");
    let (objects, a, b, read) = check_files(&before, &after);
    let big = |id: TreeId| match tree::lookup(id, "big", |hash| objects.get(&hash).cloned()) {
        Ok(Some(Entry::Dir { tree, .. })) => tree,
        other => panic!("{other:?}"),
    };
    let differing = |x: TreeId, y: TreeId| -> BTreeSet<Hash> {
        nodes(x, &objects)
            .symmetric_difference(&nodes(y, &objects))
            .copied()
            .collect()
    };
    let mut expected = differing(big(a), big(b));
    assert_eq!(expected.len(), 6);
    // And the path to `big` in the two top directories, of two levels.
    let top = differing(a, b);
    assert_eq!(top.len(), 4);
    expected.extend(top);
    println!(
        "one file in a directory of 20,000: {} objects read",
        read.len()
    );
    assert_eq!(read.iter().copied().collect::<BTreeSet<_>>(), expected);
    assert_eq!(read.len(), 10);
}

#[test]
fn files_that_become_directories_and_back() {
    let file = nth_file(1);
    let before: Files = [("a", file), ("a.b", file), ("c/d", file)]
        .into_iter()
        .map(|(at, file)| (path(at), file))
        .collect();
    let after: Files = [("a/z", file), ("a.b", file), ("c", file)]
        .into_iter()
        .map(|(at, file)| (path(at), file))
        .collect();
    let (objects, a, b, _) = check_files(&before, &after);
    // The file comes before the files of the directory at its name, and these come before
    // `a.b`, though `.` sorts before `/`.
    let mut store = Store::of(&objects);
    let expected = vec![
        (path("a"), Change::Removed(file)),
        (path("a/z"), Change::Added(file)),
        (path("c"), Change::Added(file)),
        (path("c/d"), Change::Removed(file)),
    ];
    assert_eq!(diff_files(Some(a), Some(b), &mut store), (expected, None));

    // A file that becomes a large directory, and back.
    let before: Files = [(path("x"), file), (path("y"), file)].into();
    let mut after: Files = (0..20_000)
        .map(|i| (path(&format!("x/f{i}")), nth_file(i)))
        .collect();
    after.insert(path("y"), file);
    check_files(&before, &after);
}

#[test]
fn equal_trees_and_directories_with_one_tree_read_nothing_below() {
    let files = hundred_thousand_files();
    let mut objects = Objects::new();
    let (id, _) = store_files(&files, &mut objects);
    let mut store = Store::of(&objects);
    assert_eq!(
        diff_files(Some(id), Some(id), &mut store),
        (Vec::new(), None)
    );
    assert_eq!(diff_files(None, None, &mut store), (Vec::new(), None));
    assert_eq!(store.asked, []);

    // Two entries with the same tree are the same, whatever their totals say: a comparison
    // of entries tells them apart, one of files does not go into them. The tree is not even
    // in the store.
    let inside = TreeId::of(b"not stored");
    let entry = |files| Entry::Dir {
        tree: inside,
        rollup: Rollup {
            files,
            dirs: 0,
            bytes: 0,
        },
    };
    let a = stored(Tree {
        entries: [(name("d"), entry(1))].into(),
    });
    let b = stored(Tree {
        entries: [(name("d"), entry(2))].into(),
    });
    let mut objects = a.objects.clone();
    objects.extend(b.objects.clone());
    let mut store = Store::of(&objects);
    let (items, error) = diff(Some(a.id), Some(b.id), &mut store);
    assert_eq!((items.len(), error), (1, None));
    let mut store = Store::of(&objects);
    assert_eq!(
        diff_files(Some(a.id), Some(b.id), &mut store),
        (Vec::new(), None)
    );
    assert_eq!(store.asked, [a.id.hash(), b.id.hash()]);
}

#[test]
fn skipping_a_directory_reads_no_more_of_it() {
    let mut before: Files = (0..20_000)
        .map(|i| (path(&format!("big/f{i:05}")), nth_file(i)))
        .collect();
    before.insert(path("z"), nth_file(0));
    let after = with_change(
        &with_change(&with_change(&before, "big/f00000"), "big/f19999"),
        "z",
    );
    let (objects, a, b, read) = check_files(&before, &after);
    let mut store = Store::of(&objects);
    let mut diff = tree::diff_files_async(Some(a), Some(b), &mut store);
    let (first, _) = run(diff.next()).0.unwrap().unwrap();
    assert_eq!(first, path("big/f00000"));
    diff.skip_directory();
    let (next, _) = run(diff.next()).0.unwrap().unwrap();
    assert_eq!(next, path("z"));
    assert!(run(diff.next()).0.is_none());
    // The nodes of `big` that hold its last entries were not read.
    assert!(store.asked.len() < read.len());
    println!(
        "{} objects read instead of {}",
        store.asked.len(),
        read.len()
    );

    // A skip before any item skips the whole tree, unread.
    let mut asked = 0;
    let mut diff = tree::diff_files(Some(a), Some(b), |hash| {
        asked += 1;
        objects.get(&hash).cloned()
    });
    diff.skip_directory();
    assert!(diff.next().is_none());
    drop(diff);
    assert_eq!(asked, 0);
}

#[test]
fn a_file_whose_path_is_too_long_is_an_error() {
    // Directories of 250-byte names, 17 deep: a file at the bottom has a path of more than
    // 4,096 bytes, which no changeset can make; an empty directory there is no file.
    let long = name(&"x".repeat(250));
    for bottom in [
        Tree {
            entries: [(
                name("f"),
                Entry::File {
                    content: ContentId::of(b"f"),
                    size: 1,
                    kind: FileKind::Regular,
                },
            )]
            .into(),
        },
        Tree::default(),
    ] {
        let mut objects = Objects::new();
        let mut top = bottom.clone();
        let mut id = top.build(|object| {
            objects.insert(object.hash, object.bytes);
        });
        for _ in 0..17 {
            let rollup = top.rollup();
            top = Tree {
                entries: [(long.clone(), Entry::Dir { tree: id, rollup })].into(),
            };
            id = top.build(|object| {
                objects.insert(object.hash, object.bytes);
            });
        }
        let mut store = Store::of(&objects);
        let (items, error) = diff_files(None, Some(id), &mut store);
        assert_eq!(items, []);
        if bottom.entries.is_empty() {
            assert_eq!(error, None);
        } else {
            assert_eq!(
                error,
                Some(DiffError::Path(PathError::TooLong { len: 17 * 251 - 1 }))
            );
        }
    }
}

#[test]
fn a_missing_directory_is_refused_on_its_side() {
    let before = hundred_thousand_files();
    let after = with_change(&before, "dir500/f50000");
    let (objects, a, b, _) = check_files(&before, &after);
    let middle = |id: TreeId| match tree::lookup(id, "dir500", |hash| objects.get(&hash).cloned()) {
        Ok(Some(Entry::Dir { tree, .. })) => tree.hash(),
        other => panic!("{other:?}"),
    };
    for (side, hash) in [(Side::Before, middle(a)), (Side::After, middle(b))] {
        let mut store = Store::of(&objects);
        store.objects.remove(&hash);
        let (_, error) = diff_files(Some(a), Some(b), &mut store);
        assert_eq!(
            error,
            Some(DiffError::Read {
                side,
                error: ReadError::Missing(hash)
            })
        );
    }
}

#[test]
fn a_comparison_of_trees_fails_at_any_fetch_and_waits_as_the_store_makes_it() {
    let mut before = hundred_thousand_files();
    before.extend((0..20_000).map(|i| (path(&format!("big/f{i}")), nth_file(i))));
    let mut after = with_change(&before, "big/f12345");
    after = with_change(&after, "dir123/f12345");
    after.insert(path("dir500/new"), nth_file(1));
    after.remove(&path("dir999/f99999"));
    let (objects, a, b, read) = check_files(&before, &after);
    let all = compare_maps(&before, &after);
    for n in 0..read.len() {
        let mut store = Store {
            fail_at: Some(n),
            ..Store::of(&objects)
        };
        let (items, error) = diff_files(Some(a), Some(b), &mut store);
        assert_eq!(error, Some(DiffError::Fetch(Failed(n))));
        assert_eq!(store.asked.len(), n + 1, "nothing is read after a failure");
        assert_eq!(items[..], all[..items.len()]);
    }
    let mut store = Store {
        wait: true,
        ..Store::of(&objects)
    };
    let mut comparison = tree::diff_files_async(Some(a), Some(b), &mut store);
    let (mut items, mut waits) = (Vec::new(), 0);
    loop {
        let (item, waited) = run(comparison.next());
        waits += waited;
        match item {
            Some(item) => items.push(item.unwrap()),
            None => break,
        }
    }
    assert_eq!(items, all);
    assert_eq!(waits, read.len());
}

#[test]
fn the_future_of_a_comparison_of_trees_is_send_when_the_store_is() {
    fn is_send<T: Send>(_: &T) {}
    let stored = stored(generated(100));
    let mut comparison = tree::diff_files_async(None, Some(stored.id), Store::of(&stored.objects));
    is_send(&comparison.next());
}

// Conflicts.

fn conflict_entry(byte: u8) -> Entry {
    Entry::Conflict {
        conflict: urd_types::id::ConflictId::from_hash(Hash::from_bytes([byte; 32])),
    }
}

fn leaf(entry: Entry) -> tree::Leaf {
    match entry {
        Entry::File {
            content,
            size,
            kind,
        } => tree::Leaf::File(File {
            content,
            size,
            kind,
        }),
        Entry::Conflict { conflict } => tree::Leaf::Conflict(conflict),
        Entry::Dir { .. } => panic!("a directory is no leaf"),
    }
}

/// A directory of `entries`, stored into `objects`: its entry.
fn dir_of(entries: Vec<(&str, Entry)>, objects: &mut Objects) -> Entry {
    let tree = Tree {
        entries: entries.into_iter().map(|(n, e)| (name(n), e)).collect(),
    };
    let rollup = tree.rollup();
    let id = tree.build(|object| {
        objects.insert(object.hash, object.bytes);
    });
    Entry::Dir { tree: id, rollup }
}

#[test]
fn a_comparison_of_leaves_gives_conflicts_where_one_of_files_passes_them_by() {
    let mut objects = Objects::new();
    let before_dir = dir_of(vec![("y", nth_entry(7))], &mut objects);
    let after_dir = dir_of(
        vec![("x", conflict_entry(9)), ("y", nth_entry(7))],
        &mut objects,
    );
    let g_dir = dir_of(vec![("z", conflict_entry(10))], &mut objects);
    let Entry::Dir { tree: before, .. } = dir_of(
        vec![
            ("a", nth_entry(1)),
            ("b", conflict_entry(1)),
            ("c", conflict_entry(2)),
            ("dir", before_dir),
            ("e", conflict_entry(4)),
            ("f", conflict_entry(5)),
            ("g", nth_entry(2)),
        ],
        &mut objects,
    ) else {
        unreachable!()
    };
    let Entry::Dir { tree: after, .. } = dir_of(
        vec![
            ("a", conflict_entry(6)),
            ("b", nth_entry(3)),
            ("c", conflict_entry(3)),
            ("d", conflict_entry(8)),
            ("dir", after_dir),
            ("f", conflict_entry(5)),
            ("g", g_dir),
        ],
        &mut objects,
    ) else {
        unreachable!()
    };

    let mut leaves = Vec::new();
    let mut comparison = tree::diff_leaves_async(Some(before), Some(after), Store::of(&objects));
    while let Some(item) = run(comparison.next()).0 {
        leaves.push(item.unwrap());
    }
    let changed = |b, a| Change::Changed {
        before: leaf(b),
        after: leaf(a),
    };
    assert_eq!(
        leaves,
        vec![
            (path("a"), changed(nth_entry(1), conflict_entry(6))),
            (path("b"), changed(conflict_entry(1), nth_entry(3))),
            (path("c"), changed(conflict_entry(2), conflict_entry(3))),
            (path("d"), Change::Added(leaf(conflict_entry(8)))),
            (path("dir/x"), Change::Added(leaf(conflict_entry(9)))),
            (path("e"), Change::Removed(leaf(conflict_entry(4)))),
            (path("g"), Change::Removed(leaf(nth_entry(2)))),
            (path("g/z"), Change::Added(leaf(conflict_entry(10)))),
        ]
    );

    // File by file, a conflict is no file.
    let files: Vec<_> = tree::diff_files(Some(before), Some(after), |hash| {
        objects.get(&hash).cloned()
    })
    .map(Result::unwrap)
    .collect();
    let file = |entry| match leaf(entry) {
        tree::Leaf::File(file) => file,
        tree::Leaf::Conflict(_) => unreachable!(),
    };
    assert_eq!(
        files,
        vec![
            (path("a"), Change::Removed(file(nth_entry(1)))),
            (path("b"), Change::Added(file(nth_entry(3)))),
            (path("g"), Change::Removed(file(nth_entry(2)))),
        ]
    );

    // From a path on, as a page that starts after it.
    let mut comparison =
        tree::diff_leaves_after_async(Some(before), Some(after), &path("d"), Store::of(&objects));
    let mut rest = Vec::new();
    while let Some(item) = run(comparison.next()).0 {
        rest.push(item.unwrap().0);
    }
    assert_eq!(rest, [path("dir/x"), path("e"), path("g"), path("g/z")]);
}
