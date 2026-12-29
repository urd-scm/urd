//! The time of building trees and of updating them, in memory, with a map for a store. A
//! measurement, run by hand in release:
//!
//! ```text
//! cargo test --release -p urd-types --test it -- --ignored --nocapture --test-threads 1 \
//!   build_speed::
//! ```
//!
//! - **A flat tree of 1,024 entries**, files and directories with names of 8 to 30 bytes
//!   that pass no hash test, so that the cut rule makes one node of them: built from its
//!   entries, and updated at one entry (the old tree read, decoded and built again, as a
//!   flat tree past the flat limit is).
//! - **A sharded directory of 50,000 entries**, three levels deep: built, and updated at one
//!   entry.
//! - **The tree of a changeset in the shape of git.git**: one file changed in each of the
//!   root (563 files and two directories), `t` (1,204 files) and `Documentation` (292): the
//!   three updates a derivation makes, from the bottom up, and the same with the totals of
//!   the two new directories read from their roots, as the derivation reads them.
//!
//! Each update starts from the same old tree, at another entry each time. The median of the
//! runs is given, with the load of the machine beside each run. `URD_BUILD_RUNS` sets the
//! runs (9 by default).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a measurement, which may panic on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a measurement of the machine's time"
)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{self, Future};
use std::hint::black_box;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use urd_types::Hash;
use urd_types::changeset::FileKind;
use urd_types::id::{ContentId, TreeId};
use urd_types::object::Object;
use urd_types::path::Name;
use urd_types::shard::{Fetch, MapKind, NewObject, boundary_hash};
use urd_types::tree::{self, Entry, Rollup, Tree, TreeRoot};

/// The number of runs: `URD_BUILD_RUNS`, 9 by default.
fn runs() -> usize {
    std::env::var("URD_BUILD_RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(9)
}

/// The load of the machine: the averages over 1, 5 and 15 minutes.
fn load() -> String {
    std::fs::read_to_string("/proc/loadavg").map_or_else(
        |_| "unknown".to_owned(),
        |text| {
            text.split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ")
        },
    )
}

/// The objects of a store, by hash.
#[derive(Default)]
struct Store(BTreeMap<Hash, Vec<u8>>);

impl Store {
    fn put(&mut self, objects: Vec<NewObject>) {
        for object in objects {
            self.0.insert(object.hash, object.bytes);
        }
    }
}

impl Fetch for &Store {
    type Error = Infallible;

    fn fetch(
        &mut self,
        hash: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Infallible>> + Send {
        future::ready(Ok(self.0.get(&hash).cloned()))
    }
}

/// The output of a future that never waits: an update over a store in memory.
fn now<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("a store in memory never waits"),
    }
}

/// The name of entry `i` of a directory, with `prefix`: 8 to 30 bytes, as names of source
/// files are.
fn name(prefix: &str, i: usize) -> Name {
    let stem = [
        "a",
        "main",
        "readme",
        "configuration",
        "test-helper-of-parsing",
    ][i % 5];
    Name::new(format!("{prefix}{stem}-{i:05}.rs")).unwrap()
}

/// File `i`, in its version `version`.
fn file(i: usize, version: u64) -> Entry {
    let n = u64::try_from(i).unwrap();
    Entry::File {
        content: ContentId::of(&[n.to_le_bytes(), version.to_le_bytes()].concat()),
        size: n * 37 + version,
        kind: FileKind::Regular,
    }
}

/// Entry `i`: a file, or every eighth a directory.
fn entry(i: usize) -> Entry {
    let n = u64::try_from(i).unwrap();
    if i % 8 == 7 {
        Entry::Dir {
            tree: TreeId::of(&n.to_le_bytes()),
            rollup: Rollup {
                files: n,
                dirs: n / 3,
                bytes: n * 1_000,
            },
        }
    } else {
        file(i, 0)
    }
}

/// A flat directory of `count` entries whose names pass no hash test, so that the rule makes
/// one node of them; and its names, in order.
fn flat_directory(count: usize) -> (Tree, Vec<Name>) {
    let threshold = |name: &Name| MapKind::Tree.threshold(name.as_str().len()).unwrap();
    let tree = Tree {
        entries: (0..)
            .map(|i| (name("", i), entry(i)))
            .filter(|(name, _)| boundary_hash(0, name.as_str().as_bytes()) >= threshold(name))
            .take(count)
            .collect(),
    };
    let names = tree.entries.keys().cloned().collect();
    (tree, names)
}

/// A directory of `count` entries.
fn directory(prefix: &str, count: usize) -> Tree {
    Tree {
        entries: (0..count).map(|i| (name(prefix, i), entry(i))).collect(),
    }
}

/// The objects of `tree`, and its id.
fn built(tree: &Tree) -> (TreeId, Vec<NewObject>) {
    let mut objects = Vec::new();
    let id = tree.build(|object| objects.push(object));
    (id, objects)
}

/// Updates the tree `root` of `store` with `edits`: the new id, and the objects made.
fn update(
    store: &Store,
    root: TreeId,
    edits: Vec<(Name, Option<Entry>)>,
) -> (TreeId, Vec<NewObject>) {
    let mut made = Vec::new();
    let id = now(tree::update(root, edits, store, |object| made.push(object))).unwrap();
    (id, made)
}

/// Times `work(i)`, `per_run` times a run, `i` counting up: the median time of one, printed
/// whole and divided by `entries`.
fn time(what: &str, per_run: usize, entries: u32, mut work: impl FnMut(usize)) -> Duration {
    let entries = f64::from(entries);
    // One untimed, so that the first run is not the one that warms up.
    work(0);
    let mut each = Vec::new();
    let mut next = 1;
    for run in 0..runs() {
        let start = Instant::now();
        for _ in 0..per_run {
            work(next);
            next += 1;
        }
        let one = start.elapsed() / u32::try_from(per_run).unwrap();
        println!(
            "{what}, run {run}: {:.1} µs, {:.3} µs an entry; load {}",
            one.as_secs_f64() * 1e6,
            one.as_secs_f64() * 1e6 / entries,
            load()
        );
        each.push(one);
    }
    each.sort();
    let median = each[each.len() / 2];
    println!(
        "{what}, median: {:.1} µs, {:.3} µs an entry",
        median.as_secs_f64() * 1e6,
        median.as_secs_f64() * 1e6 / entries
    );
    median
}

/// The edit of entry `i` of a directory of `count` entries, `prefix`, in a version of its own.
fn edit_of(prefix: &str, count: usize, i: usize) -> (Name, Option<Entry>) {
    // Spread over the directory, never the same entry twice in a row.
    let at = i.wrapping_mul(7_919) % count;
    let version = u64::try_from(i).unwrap() + 1;
    (name(prefix, at), Some(file(at, version)))
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_flat_tree_of_1024_entries_built() {
    let (tree, _) = flat_directory(1_024);
    let (_, objects) = built(&tree);
    assert_eq!(objects.len(), 1, "the tree is flat");
    time("a flat tree of 1,024 entries, built", 200, 1_024, |_| {
        black_box(tree.build(|object| {
            black_box(object);
        }));
    });
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_flat_tree_of_1024_entries_updated_at_one_entry() {
    let (tree, names) = flat_directory(1_024);
    let (root, objects) = built(&tree);
    assert_eq!(objects.len(), 1, "the tree is flat");
    let mut store = Store::default();
    store.put(objects);
    time(
        "a flat tree of 1,024 entries, one updated",
        200,
        1_024,
        |i| {
            // Spread over the directory, never the same entry twice in a row.
            let at = i.wrapping_mul(7_919) % names.len();
            let version = u64::try_from(i).unwrap() + 1;
            let edit = (names[at].clone(), Some(file(at, version)));
            let (id, made) = update(&store, root, vec![edit]);
            assert_eq!(made.len(), 1);
            black_box((id, made));
        },
    );
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_sharded_directory_of_50000_entries_built() {
    let tree = directory("", 50_000);
    let (_, objects) = built(&tree);
    assert!(objects.len() > 100, "the directory is sharded");
    time(
        "a sharded directory of 50,000 entries, built",
        5,
        50_000,
        |_| {
            black_box(tree.build(|object| {
                black_box(object);
            }));
        },
    );
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_sharded_directory_of_50000_entries_updated_at_one_entry() {
    let tree = directory("", 50_000);
    let (root, objects) = built(&tree);
    let mut store = Store::default();
    store.put(objects);
    // Per update: it reads and makes about one node per level.
    time(
        "a sharded directory of 50,000 entries, one updated",
        200,
        1,
        |i| {
            let (id, made) = update(&store, root, vec![edit_of("", 50_000, i)]);
            assert_ne!(made.len(), 0);
            black_box((id, made));
        },
    );
}

/// The three directories of the shape of git.git, stored: the ids of `t`, `Documentation`
/// and the root.
fn git_shape(store: &mut Store) -> [TreeId; 3] {
    let t = directory("t", 1_204);
    let documentation = directory("d", 292);
    let (t_id, objects) = built(&t);
    store.put(objects);
    let (documentation_id, objects) = built(&documentation);
    store.put(objects);
    let mut root = directory("r", 563);
    root.entries.insert(
        Name::new("t").unwrap(),
        Entry::Dir {
            tree: t_id,
            rollup: t.rollup(),
        },
    );
    root.entries.insert(
        Name::new("Documentation").unwrap(),
        Entry::Dir {
            tree: documentation_id,
            rollup: documentation.rollup(),
        },
    );
    let (root_id, objects) = built(&root);
    store.put(objects);
    [t_id, documentation_id, root_id]
}

/// The tree of a changeset that changes one file in each of the three directories, in its
/// version `i`, from the bottom up. With `totals`, the totals of the two new directories are
/// read from their roots, as a derivation reads them; else they are made up.
fn git_shape_changeset(
    store: &Store,
    [t, documentation, root]: [TreeId; 3],
    i: usize,
    totals: bool,
) {
    let rollup = |id: TreeId, made: &[NewObject]| {
        if totals {
            let root = made.iter().rev().find(|object| object.hash == id.hash());
            TreeRoot::from_bytes(&root.unwrap().bytes).unwrap().rollup()
        } else {
            Rollup::default()
        }
    };
    let (t_new, t_made) = update(store, t, vec![edit_of("t", 1_204, i)]);
    let t_rollup = rollup(t_new, &t_made);
    let (documentation_new, documentation_made) =
        update(store, documentation, vec![edit_of("d", 292, i)]);
    let documentation_rollup = rollup(documentation_new, &documentation_made);
    let mut edits = vec![
        (
            Name::new("Documentation").unwrap(),
            Some(Entry::Dir {
                tree: documentation_new,
                rollup: documentation_rollup,
            }),
        ),
        edit_of("r", 563, i),
        (
            Name::new("t").unwrap(),
            Some(Entry::Dir {
                tree: t_new,
                rollup: t_rollup,
            }),
        ),
    ];
    edits.sort_by(|a, b| a.0.cmp(&b.0));
    let (root_new, root_made) = update(store, root, edits);
    black_box((root_new, t_made, documentation_made, root_made));
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn the_tree_of_a_changeset_in_the_shape_of_git_git() {
    let mut store = Store::default();
    let ids = git_shape(&mut store);
    time(
        "the shape of git.git, three updates a changeset",
        200,
        1,
        |i| git_shape_changeset(&store, ids, i, false),
    );
    time(
        "the shape of git.git, three updates and two totals read a changeset",
        200,
        1,
        |i| git_shape_changeset(&store, ids, i, true),
    );
}
