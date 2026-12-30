//! Updating a stored tree in place ([`tree::update`]): the update gives the id that a build of
//! the new entries gives, gives the sink only objects of that build, reads and makes about one
//! object per level for each edit, and fails whole, giving nothing, on edits or objects it
//! refuses.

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
use urd_types::id::{ContentId, TreeId, TreeShardId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::Name;
use urd_types::shard::{
    Cutter, Fetch, LayoutError, MapKind, NewObject, ReadError, UpdateError, boundary_hash,
};
use urd_types::tree::{self, Entry, Rollup, Tree, TreePointer, TreeRoot, TreeShard};

/// An edit: the entry to put at a name, or `None` to remove it.
type Edit = (Name, Option<Entry>);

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

/// The entries of `tree` with `edits` applied.
fn edited(tree: &Tree, edits: &[Edit]) -> Tree {
    let mut tree = tree.clone();
    for (name, entry) in edits {
        match entry {
            Some(entry) => tree.entries.insert(name.clone(), *entry),
            None => tree.entries.remove(name),
        };
    }
    tree
}

/// The range of a node: from its first key (none for the first node of its level, and the
/// root) to the first key of the next node of its level (none for the last).
type Range = (Option<Name>, Option<Name>);

fn in_range(name: &Name, (lower, upper): &Range) -> bool {
    lower.as_ref().is_none_or(|lower| name >= lower)
        && upper.as_ref().is_none_or(|upper| name < upper)
}

/// The nodes of a stored tree, its root included, each with its range.
fn layout(id: TreeId, objects: &Objects) -> BTreeMap<Hash, Range> {
    let mut nodes = BTreeMap::from([(id.hash(), (None, None))]);
    let mut level = match TreeRoot::from_bytes(&objects[&id.hash()]).unwrap() {
        TreeRoot::Flat(_) => return nodes,
        TreeRoot::Sharded { pointers, .. } => pointers,
    };
    while !level.is_empty() {
        let mut below = Vec::new();
        for (i, pointer) in level.iter().enumerate() {
            let lower = (i > 0).then(|| pointer.first.clone());
            let upper = level.get(i + 1).map(|next| next.first.clone());
            nodes.insert(pointer.shard.hash(), (lower, upper));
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

/// The level of a stored tree's root: 0 if it is flat.
fn root_level(stored: &Stored) -> u8 {
    TreeRoot::from_bytes(&stored.objects[&stored.id.hash()])
        .unwrap()
        .level()
}

/// The pointers of a sharded root.
fn root_pointers(stored: &Stored) -> Vec<TreePointer> {
    match TreeRoot::from_bytes(&stored.objects[&stored.id.hash()]).unwrap() {
        TreeRoot::Sharded { pointers, .. } => pointers,
        TreeRoot::Flat(_) => panic!("expected a sharded root"),
    }
}

/// The entries below a pointer.
fn entries_below(stored: &Stored, pointer: &TreePointer) -> Vec<Name> {
    let mut names = Vec::new();
    let mut nodes = vec![pointer.shard];
    while let Some(shard) = nodes.pop() {
        match TreeShard::from_bytes(&stored.objects[&shard.hash()]).unwrap() {
            TreeShard::Entries(entries) => names.extend(entries.into_keys()),
            TreeShard::Pointers { pointers, .. } => {
                nodes.extend(pointers.into_iter().rev().map(|pointer| pointer.shard));
            }
        }
    }
    names
}

/// What an update did.
struct Updated {
    /// The new tree, and a store holding the old objects and the new ones.
    stored: Stored,
    /// The objects given to the sink.
    given: Vec<NewObject>,
    /// The hashes the update asked the store for, in order.
    read: Vec<Hash>,
}

/// Updates `old` with `edits`, and checks the law: the id of a fresh build, only objects of
/// that build given, each once, none of the old layout, the root last; each object read
/// once, and a node kept whole read only if an edit falls in its range.
fn update(old: &Stored, edits: &[Edit]) -> Updated {
    let new = edited(&old.tree, edits);
    let mut fresh = Objects::new();
    let fresh_id = new.build(|object| {
        fresh.insert(object.hash, object.bytes);
    });

    let mut store = Store::of(&old.objects);
    let mut given = Vec::new();
    let (id, _) = run(tree::update(old.id, edits.to_vec(), &mut store, |object| {
        given.push(object);
    }));
    let id = id.unwrap();

    assert_eq!(id, fresh_id, "another id than a fresh build's");
    let old_layout = layout(old.id, &old.objects);
    let mut seen = BTreeSet::new();
    for object in &given {
        assert_eq!(
            fresh.get(&object.hash),
            Some(&object.bytes),
            "an object not in the new layout"
        );
        assert!(
            !old_layout.contains_key(&object.hash),
            "an object of the old layout given again"
        );
        assert!(seen.insert(object.hash), "an object given twice");
    }
    if !old_layout.contains_key(&id.hash()) {
        assert_eq!(given.last().map(|object| object.hash), Some(id.hash()));
    }
    // Every object of the new layout is given or in the old one: with the id of a fresh
    // build, the new tree is whole and right.
    for hash in fresh.keys() {
        assert!(
            old_layout.contains_key(hash) || seen.contains(hash),
            "an object of the new layout is not given"
        );
    }
    let mut objects = old.objects.clone();
    objects.extend(
        given
            .iter()
            .map(|object| (object.hash, object.bytes.clone())),
    );

    let read = store.asked;
    for hash in &read {
        assert!(
            old_layout.contains_key(hash),
            "an object read off the old layout"
        );
    }
    let flat = matches!(
        TreeRoot::from_bytes(&fresh[&id.hash()]),
        Ok(TreeRoot::Flat(_))
    );
    if !flat {
        let distinct: BTreeSet<&Hash> = read.iter().collect();
        assert_eq!(distinct.len(), read.len(), "an object read twice");
        for hash in &read {
            if *hash != old.id.hash() && fresh.contains_key(hash) {
                assert!(
                    edits
                        .iter()
                        .any(|(name, _)| in_range(name, &old_layout[hash])),
                    "a node kept whole was read, though no edit falls in it"
                );
            }
        }
    }
    Updated {
        stored: Stored {
            tree: new,
            id,
            objects,
        },
        given,
        read,
    }
}

/// A put of a new entry at `name`.
fn put(s: &str, i: u32) -> Edit {
    (name(s), Some(nth_entry(i)))
}

/// A change of the entry at `name` to one of the same size.
fn change(tree: &Tree, s: &str) -> Edit {
    let name = name(s);
    let entry = same_size(&tree.entries[&name]);
    (name, Some(entry))
}

fn remove(s: &str) -> Edit {
    (name(s), None)
}

/// Sorts edits by name.
fn sorted(mut edits: Vec<Edit>) -> Vec<Edit> {
    edits.sort_by(|(a, _), (b, _)| a.cmp(b));
    edits
}

// The law, case by case.

/// A tree of two levels, the root above the leaves, with a few leaves: 2,000 files, in 40
/// leaves.
fn two_levels() -> Stored {
    let old = stored(generated(2_000));
    assert_eq!(
        root_level(&old),
        1,
        "the tests below expect a root above the leaves"
    );
    assert!(root_pointers(&old).len() >= 4);
    old
}

#[test]
fn an_edit_anywhere_gives_the_layout_of_a_fresh_build() {
    let old = two_levels();
    let pointers = root_pointers(&old);
    let last_of = |i: usize| entries_below(&old, &pointers[i]).pop().unwrap();
    let last = old.tree.entries.keys().next_back().unwrap().clone();
    let cases: Vec<Vec<Edit>> = vec![
        // Before the first name, after the last.
        vec![put("a", 1)],
        vec![put("z", 1)],
        // In the last node.
        vec![change(&old.tree, last.as_str())],
        vec![remove(last.as_str())],
        // The last name of a node and the first of the next.
        vec![
            change(&old.tree, last_of(1).as_str()),
            change(&old.tree, pointers[2].first.as_str()),
        ],
        vec![
            remove(last_of(1).as_str()),
            remove(pointers[2].first.as_str()),
        ],
        // Just after the last name of a node, before the first of the next.
        vec![put(&format!("{}!", last_of(1)), 1)],
        vec![put(&format!("{}!", last_of(0)), 1)],
        // The first name of the first node.
        vec![remove(old.tree.entries.keys().next().unwrap().as_str())],
        // One edit of each kind in the middle.
        vec![put("f1000!", 7)],
        vec![remove("f1000")],
        vec![change(&old.tree, "f1000")],
        // An edit in every node.
        sorted(
            (0..2_000)
                .step_by(20)
                .map(|i| change(&old.tree, &format!("f{i}")))
                .collect(),
        ),
        // Every other name removed: the tree shrinks, and every node changes.
        sorted(
            (0..2_000)
                .step_by(2)
                .map(|i| remove(&format!("f{i}")))
                .collect(),
        ),
    ];
    for edits in cases {
        update(&old, &edits);
    }
}

#[test]
fn every_entry_removed_gives_the_empty_tree() {
    for n in [10, 5_000] {
        let old = stored(generated(n));
        let edits = sorted((0..n).map(|i| remove(&format!("f{i}"))).collect());
        let updated = update(&old, &edits);
        assert_eq!(updated.stored.id, Tree::default().id());
    }
}

#[test]
fn entries_added_to_the_empty_tree_give_a_fresh_build() {
    let empty = stored(Tree::default());
    for n in [1, 10, 5_000] {
        let edits = sorted((0..n).map(|i| put(&format!("f{i}"), i)).collect());
        update(&empty, &edits);
    }
}

/// The smallest generated directory too large to be flat: the first names of 100 files, in
/// order, until they pass the flat limit with a cut of the rule before the last. (The first
/// cut, at `f45`, comes before the flat limit: so one entry less, anywhere, is flat.)
fn just_sharded() -> Stored {
    let tree = generated(100);
    let mut cutter = Cutter::new(MapKind::Tree, 0);
    let (mut size, mut cut) = (0, false);
    let mut entries = BTreeMap::new();
    for (name, entry) in tree.entries {
        let entry_size = tree::entry_size(&name, &entry);
        size += entry_size;
        entries.insert(name.clone(), entry);
        if size > MapKind::Tree.flat_limit() && cut {
            break;
        }
        cut |= cutter.push(name.as_str().as_bytes(), entry_size).unwrap();
    }
    let old = stored(Tree { entries });
    assert_eq!(root_level(&old), 1);
    old
}

#[test]
fn one_entry_turns_a_tree_flat_or_sharded() {
    let old = just_sharded();
    let last = old.tree.entries.keys().next_back().unwrap().clone();
    // One entry less: flat.
    let flat = update(&old, &[(last.clone(), None)]).stored;
    assert_eq!(root_level(&flat), 0);
    // One entry more: sharded again, the same tree.
    let entry = old.tree.entries[&last];
    let sharded = update(&flat, &[(last, Some(entry))]).stored;
    assert_eq!(sharded.id, old.id);
    // A removal in the middle, and a put of a larger entry there: flat, then sharded.
    let middle = old
        .tree
        .entries
        .keys()
        .nth(old.tree.entries.len() / 2)
        .unwrap()
        .clone();
    let flat = update(&old, &[(middle.clone(), None)]).stored;
    assert_eq!(root_level(&flat), 0);
    update(&flat, &[(middle, Some(nth_entry(u32::MAX)))]);
}

#[test]
fn edits_that_change_nothing_give_the_old_tree_and_no_object() {
    for old in [
        stored(generated(49)),
        two_levels(),
        stored(generated(20_000)),
    ] {
        // No edit: the root alone is read.
        let updated = update(&old, &[]);
        assert_eq!(updated.stored.id, old.id);
        assert_eq!(updated.given, []);
        assert_eq!(updated.read, [old.id.hash()]);
        // Entries put again as they are.
        let edits: Vec<_> = old
            .tree
            .entries
            .iter()
            .step_by(37)
            .map(|(name, entry)| (name.clone(), Some(*entry)))
            .collect();
        let updated = update(&old, &edits);
        assert_eq!(updated.stored.id, old.id);
        assert_eq!(updated.given, []);
    }
}

#[test]
fn a_tree_grows_and_shrinks_by_levels() {
    let small = two_levels();
    let edits: Vec<_> = sorted((2_000..20_000).map(|i| put(&format!("f{i}"), i)).collect());
    let large = update(&small, &edits).stored;
    assert_eq!(root_level(&large), 2);
    assert_eq!(large.id, stored(generated(20_000)).id);
    let edits: Vec<_> = sorted((2_000..20_000).map(|i| remove(&format!("f{i}"))).collect());
    let back = update(&large, &edits).stored;
    assert_eq!(back.id, small.id);
}

#[test]
fn a_node_kept_whole_becomes_the_root() {
    // Everything outside one node of level 1 removed: that node is the new root, made from
    // the bytes of the old node, and the only object given.
    let old = stored(generated(20_000));
    assert_eq!(root_level(&old), 2);
    let pointers = root_pointers(&old);
    let names: Vec<Name> = old.tree.entries.keys().cloned().collect();
    for pointer in &pointers {
        let kept = entries_below(&old, pointer);
        let kept: BTreeSet<&Name> = kept.iter().collect();
        let edits: Vec<_> = names
            .iter()
            .filter(|name| !kept.contains(name))
            .map(|name| (name.clone(), None))
            .collect();
        let updated = update(&old, &edits);
        let TreeShard::Pointers {
            pointers: below, ..
        } = TreeShard::from_bytes(&old.objects[&pointer.shard.hash()]).unwrap()
        else {
            panic!("expected a shard of pointers");
        };
        if below.len() >= 2 {
            assert_eq!(root_level(&updated.stored), 1);
            assert_eq!(updated.given.len(), 1, "the root alone is new");
            assert!(updated.read.contains(&pointer.shard.hash()));
        }
    }
}

// What an update costs.

/// A directory of 100,000 entries, three levels deep.
fn large() -> Stored {
    let old = stored(generated(100_000));
    assert_eq!(root_level(&old), 2);
    old
}

/// The names of each node of level 0 of a stored tree, in order.
fn leaves(stored: &Stored) -> Vec<Vec<Name>> {
    let mut leaves = Vec::new();
    let mut nodes: Vec<TreeShardId> = root_pointers(stored)
        .into_iter()
        .rev()
        .map(|pointer| pointer.shard)
        .collect();
    while let Some(shard) = nodes.pop() {
        match TreeShard::from_bytes(&stored.objects[&shard.hash()]).unwrap() {
            TreeShard::Entries(entries) => leaves.push(entries.into_keys().collect()),
            TreeShard::Pointers { pointers, .. } => {
                nodes.extend(pointers.into_iter().rev().map(|pointer| pointer.shard));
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
fn an_update_reads_and_makes_about_one_object_per_level_and_edit() {
    let old = large();
    let depth = usize::from(root_level(&old)) + 1;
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
    let cut = leaves[joined].last().unwrap();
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
    let spread =
        |edit: &dyn Fn(u32) -> Edit| sorted((0..10).map(|i| edit(i * 10_000 + 5_000)).collect());
    let cases: Vec<(&str, Vec<Edit>)> = vec![
        ("a put before the first name", vec![put("a", 1)]),
        ("a put after the last name", vec![put("z", 1)]),
        ("a change of the first entry", vec![change(&old.tree, "f0")]),
        (
            "a change of the last entry",
            vec![change(&old.tree, "f99999")],
        ),
        ("a change in the middle", vec![change(&old.tree, "f50000")]),
        ("a removal in the middle", vec![remove("f50000")]),
        ("a put in the middle", vec![put("f50000!", 1)]),
        ("a removal of a node's last name", vec![(cut.clone(), None)]),
        (
            "a put that cuts a node in two",
            vec![(split.clone(), Some(nth_entry(1)))],
        ),
        (
            "ten changes spread",
            spread(&|i| change(&old.tree, &format!("f{i}"))),
        ),
        ("ten removals spread", spread(&|i| remove(&format!("f{i}")))),
        ("ten puts spread", spread(&|i| put(&format!("f{i}!"), i))),
        (
            "ten removals side by side",
            sorted((0..10).map(|i| remove(&format!("f5000{i}"))).collect()),
        ),
    ];
    for (case, edits) in &cases {
        let updated = update(&old, edits);
        let (read, given) = (updated.read.len(), updated.given.len());
        let bound = 2 * depth * edits.len();
        assert!(read <= bound, "{case}: {read} objects read");
        assert!(given <= bound, "{case}: {given} objects given");
    }
    // The two edits that move a cut do.
    let after = |edits: &[Edit]| leaves_of(&update(&old, edits).stored);
    assert_eq!(after(&[(cut.clone(), None)]), leaves.len() - 1);
    assert_eq!(after(&[(split, Some(nth_entry(1)))]), leaves.len() + 1);
}

fn leaves_of(stored: &Stored) -> usize {
    leaves(stored).len()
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
fn a_directory_with_no_natural_cut_still_updates_right() {
    // Forced cuts only: an entry put near the start moves every cut after it.
    let names = names_that(false, 4_000);
    let old = stored(same_entries(&names));
    assert!(root_level(&old) >= 1);
    let nodes = layout(old.id, &old.objects).len();
    for edits in [
        vec![(
            Name::new(format!("{}!", names[3])).unwrap(),
            Some(nth_entry(0)),
        )],
        vec![(names[3].clone(), None)],
    ] {
        let updated = update(&old, &edits);
        // Each node read once at most, but every node of level 0 made again.
        assert!(updated.read.len() <= nodes);
        assert!(updated.given.len() > leaves(&old).len());
    }
}

#[test]
fn a_directory_whose_cuts_never_meet_again_still_updates_right() {
    // Every name passes the hash test, and every entry has the same size: each node ends at
    // the minimum, so one entry more or less near the start moves every cut after it.
    let names = names_that(true, 1_500);
    let old = stored(same_entries(&names));
    assert!(root_level(&old) >= 1);
    let nodes = layout(old.id, &old.objects).len();
    let all = names_that(false, 1);
    for edits in [
        vec![(all[0].clone(), Some(nth_entry(0)))],
        vec![(names[3].clone(), None)],
    ] {
        let updated = update(&old, &sorted(edits));
        // Each node read once at most, but every node of level 0 made again.
        assert!(updated.read.len() <= nodes);
        assert!(updated.given.len() > leaves(&old).len());
    }
}

// Failures: nothing reaches the sink.

/// Runs an update that must fail, and returns its error and the hashes it read.
fn failed(id: TreeId, edits: Vec<Edit>, mut store: Store) -> (UpdateError<Failed>, Vec<Hash>) {
    let (result, _) = run(tree::update(id, edits, &mut store, |object| {
        panic!("{} reached the sink of a failed update", object.hash)
    }));
    (result.unwrap_err(), store.asked)
}

#[test]
fn edits_out_of_order_are_refused_before_reading() {
    let old = two_levels();
    for edits in [
        vec![put("f2", 1), put("f1", 1)],
        vec![put("f1", 1), remove("f1")],
    ] {
        let (error, read) = failed(old.id, edits.clone(), Store::of(&old.objects));
        assert_eq!(
            error,
            UpdateError::OutOfOrder {
                previous: edits[0].0.to_string(),
                key: edits[1].0.to_string(),
            }
        );
        assert_eq!(read, []);
    }
}

#[test]
fn removing_a_name_that_is_not_there_fails_whole() {
    for old in [stored(Tree::default()), stored(generated(10)), two_levels()] {
        for edits in [
            vec![remove("f0!")],
            vec![put("a", 1), remove("f0!"), put("z", 1)],
        ] {
            let (error, _) = failed(old.id, edits, Store::of(&old.objects));
            assert_eq!(
                error,
                UpdateError::Absent {
                    key: "f0!".to_owned()
                }
            );
        }
    }
}

#[test]
fn a_store_that_fails_at_any_fetch_gives_its_error_and_nothing_else() {
    let old = large();
    let edits: Vec<_> = (0..10)
        .map(|i| change(&old.tree, &format!("f{}", i * 10_000 + 5_000)))
        .collect();
    let edits = sorted(edits);
    let reads = update(&old, &edits).read.len();
    for n in 0..reads {
        let store = Store {
            fail_at: Some(n),
            ..Store::of(&old.objects)
        };
        let (error, read) = failed(old.id, edits.clone(), store);
        assert_eq!(error, UpdateError::Fetch(Failed(n)));
        assert_eq!(read.len(), n + 1, "nothing is read after a failure");
    }
}

#[test]
fn an_update_waits_as_long_as_the_store_makes_it() {
    let old = two_levels();
    let edits = vec![change(&old.tree, "f1000")];
    let expected = update(&old, &edits);
    let mut store = Store {
        wait: true,
        ..Store::of(&old.objects)
    };
    let mut given = Vec::new();
    let (id, waits) = run(tree::update(old.id, edits, &mut store, |object| {
        given.push(object);
    }));
    assert_eq!(id, Ok(expected.stored.id));
    assert_eq!(given, expected.given);
    assert_eq!(waits, expected.read.len());
}

#[test]
fn a_missing_or_damaged_object_on_the_path_is_refused() {
    let old = two_levels();
    let pointers = root_pointers(&old);
    let on_path = pointers[1].shard.hash();
    let edits = vec![change(&old.tree, pointers[1].first.as_str())];
    for hash in [old.id.hash(), on_path] {
        let mut missing = Store::of(&old.objects);
        missing.objects.remove(&hash);
        let (error, _) = failed(old.id, edits.clone(), missing);
        assert_eq!(error, UpdateError::Read(ReadError::Missing(hash)));

        let mut damaged = Store::of(&old.objects);
        damaged.objects.get_mut(&hash).unwrap()[3] ^= 1;
        let (error, _) = failed(old.id, edits.clone(), damaged);
        assert_eq!(error, UpdateError::Read(ReadError::WrongHash(hash)));
    }
}

/// Stores a shard of level 0 holding `entries`, and returns the pointer to it.
fn put_shard(objects: &mut Objects, entries: BTreeMap<Name, Entry>) -> TreePointer {
    let tree = Tree {
        entries: entries.clone(),
    };
    let bytes = TreeShard::Entries(entries).to_bytes();
    let hash = ObjectType::TreeShard.hash(&bytes);
    objects.insert(hash, bytes);
    TreePointer {
        first: tree.entries.keys().next().unwrap().clone(),
        shard: TreeShardId::from_hash(hash),
        rollup: tree.rollup(),
        count: tree.entries.len() as u64,
        entries_size: tree
            .entries
            .iter()
            .map(|(name, entry)| tree::entry_size(name, entry) as u64)
            .sum(),
    }
}

/// Stores a shard of `level`, above 0, holding `pointers`, and returns the pointer to it.
fn put_pointers(objects: &mut Objects, level: u8, pointers: Vec<TreePointer>) -> TreePointer {
    let first = pointers[0].first.clone();
    let mut rollup = Rollup::default();
    let (mut count, mut entries_size) = (0, 0);
    for pointer in &pointers {
        rollup.files += pointer.rollup.files;
        rollup.dirs += pointer.rollup.dirs;
        rollup.bytes += pointer.rollup.bytes;
        count += pointer.count;
        entries_size += pointer.entries_size;
    }
    let bytes = TreeShard::Pointers {
        level: NonZeroU8::new(level).unwrap(),
        pointers,
    }
    .to_bytes();
    let hash = ObjectType::TreeShard.hash(&bytes);
    objects.insert(hash, bytes);
    TreePointer {
        first,
        shard: TreeShardId::from_hash(hash),
        rollup,
        count,
        entries_size,
    }
}

/// The pointers of a shard above level 0.
fn shard_pointers(objects: &Objects, pointer: &TreePointer) -> Vec<TreePointer> {
    match TreeShard::from_bytes(&objects[&pointer.shard.hash()]).unwrap() {
        TreeShard::Pointers { pointers, .. } => pointers,
        TreeShard::Entries(_) => panic!("expected a shard of pointers"),
    }
}

/// Stores a root of `level` with `pointers`, and returns its id.
fn put_root(objects: &mut Objects, level: u8, pointers: Vec<TreePointer>) -> TreeId {
    let bytes = TreeRoot::Sharded {
        level: NonZeroU8::new(level).unwrap(),
        pointers,
    }
    .to_bytes();
    let hash = ObjectType::Tree.hash(&bytes);
    objects.insert(hash, bytes);
    TreeId::from_hash(hash)
}

/// The entries of a shard of level 0.
fn shard_entries(objects: &Objects, pointer: &TreePointer) -> BTreeMap<Name, Entry> {
    match TreeShard::from_bytes(&objects[&pointer.shard.hash()]).unwrap() {
        TreeShard::Entries(entries) => entries,
        TreeShard::Pointers { .. } => panic!("expected a shard of level 0"),
    }
}

#[test]
fn a_wrong_node_on_the_path_is_refused_as_a_reader_refuses_it() {
    let old = two_levels();
    let pointers = root_pointers(&old);
    let edit_in = |pointer: &TreePointer| vec![change(&old.tree, pointer.first.as_str())];

    // A pointer that does not carry the totals of its node.
    let mut objects = old.objects.clone();
    let mut tampered = pointers.clone();
    tampered[1].count += 1;
    let id = put_root(&mut objects, 1, tampered);
    let (error, _) = failed(id, edit_in(&pointers[1]), Store::of(&objects));
    assert_eq!(
        error,
        UpdateError::Read(ReadError::Layout {
            hash: pointers[1].shard.hash(),
            error: LayoutError::Totals,
        })
    );

    // A node that is not the last of its level, but does not end at a cut.
    let mut objects = old.objects.clone();
    let mut first = shard_entries(&objects, &pointers[1]);
    let mut second = shard_entries(&objects, &pointers[2]);
    let (moved, entry) = first.pop_last().unwrap();
    second.insert(moved, entry);
    let mut tampered = pointers.clone();
    tampered[1] = put_shard(&mut objects, first);
    tampered[2] = put_shard(&mut objects, second);
    let id = put_root(&mut objects, 1, tampered.clone());
    let (error, _) = failed(id, edit_in(&tampered[1]), Store::of(&objects));
    assert_eq!(
        error,
        UpdateError::Read(ReadError::Layout {
            hash: tampered[1].shard.hash(),
            error: LayoutError::NotClosed,
        })
    );
}

#[test]
fn a_node_that_ends_its_parent_but_not_its_level_must_be_closed() {
    // Three levels: the last entry of the last node of level 0 below the first node of
    // level 1 moved to the next node of level 0, the first below the second node of level 1.
    // The node it left is the last of its parent, not of its level: it must end at a cut.
    let old = stored(generated(20_000));
    assert_eq!(root_level(&old), 2);
    let roots = root_pointers(&old);
    let mut objects = old.objects.clone();
    let mut left = shard_pointers(&objects, &roots[0]);
    let mut right = shard_pointers(&objects, &roots[1]);
    let (Some(before), Some(after)) = (left.last_mut(), right.first_mut()) else {
        panic!("nodes of pointers are never empty");
    };
    let mut first = shard_entries(&objects, before);
    let mut second = shard_entries(&objects, after);
    let (moved, entry) = first.pop_last().unwrap();
    second.insert(moved, entry);
    *before = put_shard(&mut objects, first);
    *after = put_shard(&mut objects, second);
    let not_closed = before.shard.hash();
    let edits = vec![change(&old.tree, before.first.as_str())];
    let mut tampered = roots.clone();
    tampered[0] = put_pointers(&mut objects, 1, left);
    tampered[1] = put_pointers(&mut objects, 1, right);
    let id = put_root(&mut objects, 2, tampered);
    let (error, _) = failed(id, edits, Store::of(&objects));
    assert_eq!(
        error,
        UpdateError::Read(ReadError::Layout {
            hash: not_closed,
            error: LayoutError::NotClosed,
        })
    );
}

#[test]
fn a_wrong_node_off_the_path_is_not_read_so_not_checked() {
    // The contract: an update checks what it reads, as a reader does, and reads only the
    // nodes edits fall in. A node no edit falls in is kept whole, unread, wrong or not: the
    // store vouches for what it holds, and a whole read or a check of the layout finds it.
    let old = two_levels();
    let pointers = root_pointers(&old);
    let mut objects = old.objects.clone();
    let mut tampered = pointers.clone();
    tampered[1].count += 1;
    let id = put_root(&mut objects, 1, tampered);
    let edits = vec![change(&old.tree, pointers[3].first.as_str())];
    let mut store = Store::of(&objects);
    let (result, _) = run(tree::update(id, edits, &mut store, |_| {}));
    let new = result.unwrap();
    assert!(!store.asked.contains(&pointers[1].shard.hash()));
    // The wrong pointer is in the new tree too.
    assert!(tree::check_layout(new, |hash| store.objects.get(&hash).cloned()).is_err());
}

#[test]
fn the_future_of_an_update_is_send_when_the_store_and_the_sink_are() {
    fn is_send<T: Send>(_: &T) {}
    let old = two_levels();
    let mut given = Vec::new();
    let future = tree::update(
        old.id,
        vec![put("a", 1)],
        Store::of(&old.objects),
        |object| given.push(object),
    );
    is_send(&future);
}

#[test]
fn the_errors_of_an_update_say_what_went_wrong() {
    let cases: [(UpdateError<Failed>, &str); 4] = [
        (
            UpdateError::Fetch(Failed(3)),
            "fetching an object: the store failed at fetch 3",
        ),
        (
            UpdateError::Absent {
                key: "a".to_owned(),
            },
            "`a` is removed, but is not there",
        ),
        (
            UpdateError::OutOfOrder {
                previous: "b".to_owned(),
                key: "a".to_owned(),
            },
            "the edit of `a` comes after the edit of `b`, not before",
        ),
        (
            UpdateError::Read(ReadError::Missing(Hash::from_bytes([0; 32]))),
            "object 0000000000000000000000000000000000000000000000000000000000000000 is missing",
        ),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
    }
}
