//! The time of reading the nodes of stored trees, in memory, against the time of hashing
//! the same bytes, which every reader pays to check them. A measurement, run by hand in
//! release:
//!
//! ```text
//! cargo test --release -p urd-types --test it -- --ignored --nocapture --test-threads 1 \
//!   read_speed::
//! ```
//!
//! - **A lookup over 1, 2 and 3 levels of nodes**: in a flat directory of 25 files, in a
//!   directory of 1,000 files (a root and shards, each about 1.2 KB), and in one of 20,000
//!   files (three levels). Each lookup reads the nodes on its path from a map, as a store in
//!   memory gives them (copied), and checks them against their ids. Beside it, the hashing
//!   of the nodes each lookup reads. Then the same lookups through a store that remembers
//!   the nodes checked ([`Fetch::checked`]): every node new to it, as a first read finds
//!   them; and every node checked once before, as the second and later reads of a directory
//!   find them.
//! - **Decoding one node**: a flat tree of about 64 KiB, whose names pass no hash test, so
//!   that the cut rule is checked at every entry past the minimum; and a shard of about
//!   2 KiB. Beside each, its bytes hashed, the cut rule alone over its keys and sizes, and the
//!   hash test alone of each key.
//! - **A comparison of two directories of 1,000 files that differ in one**: what a move of
//!   a workspace runs for each directory it goes into; then again through a store that
//!   remembers the nodes checked, every node checked once before.
//!
//! Each line gives the median of the runs, with the load of the machine beside each run. A
//! run is timed by the time its thread spent on a processor, where the system tells it
//! (Linux), so that a loaded machine measures the work and not the waiting; elsewhere by the
//! clock. `URD_READ_RUNS` sets the runs (9 by default).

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
#![allow(clippy::cast_precision_loss, reason = "times, for a person to read")]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{self, Future};
use std::hint::black_box;
use std::pin::pin;
use std::sync::LazyLock;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use urd_types::Hash;
use urd_types::changeset::FileKind;
use urd_types::id::{ContentId, TreeId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::Name;
use urd_types::shard::{Checked, CheckedNodes, Cutter, Fetch, MapKind, boundary_hash};
use urd_types::tree::{self, Entry, Rollup, Tree, TreeRoot, TreeShard};

/// The number of runs: `URD_READ_RUNS`, 9 by default.
fn runs() -> usize {
    std::env::var("URD_READ_RUNS")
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

/// The time this thread has spent on a processor, where the system tells it (Linux); else
/// the time since the first call.
fn now() -> Duration {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    std::fs::read_to_string("/proc/thread-self/schedstat")
        .ok()
        .and_then(|text| text.split_whitespace().next()?.parse().ok())
        .map_or_else(|| START.elapsed(), Duration::from_nanos)
}

/// Times `work(i)`, `per_run` times a run, `i` counting up: the median time of one.
fn time(what: &str, per_run: usize, mut work: impl FnMut(usize)) -> Duration {
    // One untimed, so that the first run is not the one that warms up.
    work(0);
    let mut each = Vec::new();
    let mut next = 1;
    for run in 0..runs() {
        let start = now();
        for _ in 0..per_run {
            work(next);
            next += 1;
        }
        let one = now().saturating_sub(start) / u32::try_from(per_run).unwrap();
        println!(
            "{what}, run {run}: {:.2} µs; load {}",
            one.as_secs_f64() * 1e6,
            load()
        );
        each.push(one);
    }
    each.sort();
    let median = each[each.len() / 2];
    println!("{what}, median: {:.2} µs", median.as_secs_f64() * 1e6);
    median
}

/// Prints how many times longer `work` takes than hashing.
fn ratio(what: &str, work: Duration, hashing: Duration) {
    println!(
        "{what}: {:.1} times the hashing of its bytes",
        work.as_secs_f64() / hashing.as_secs_f64()
    );
}

/// The objects of a store in memory, by hash.
#[derive(Default)]
struct Store(BTreeMap<Hash, Vec<u8>>);

impl Store {
    /// Builds `tree` into the store: its id.
    fn put(&mut self, tree: &Tree) -> TreeId {
        tree.build(|object| {
            self.0.insert(object.hash, object.bytes);
        })
    }

    /// The bytes of `hash`, copied, as a store in memory gives them.
    fn read(&self, hash: Hash) -> Option<Vec<u8>> {
        self.0.get(&hash).cloned()
    }
}

/// A store in memory, read through, that remembers the nodes checked.
struct Remembering<'a> {
    store: &'a Store,
    memory: CheckedNodes,
}

impl Fetch for Remembering<'_> {
    type Error = Infallible;

    fn fetch(
        &mut self,
        hash: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Infallible>> + Send {
        future::ready(Ok(self.store.read(hash)))
    }

    fn checked(&mut self, hash: Hash) -> Option<Checked> {
        self.memory.get(hash)
    }

    fn note_checked(&mut self, hash: Hash, checked: Checked) {
        self.memory.insert(hash, checked);
    }
}

/// The output of `future`, which a store in memory makes ready at its first poll.
fn ready<T>(future: impl Future<Output = T>) -> T {
    match pin!(future)
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("a store in memory made a reader wait"),
    }
}

/// The name of file `i` of a directory: `file0000`, as in a workspace's tests.
fn file_name(i: usize) -> Name {
    Name::new(format!("file{i:04}")).unwrap()
}

/// File `i`, in its version `version`: a few dozen bytes.
fn file(i: usize, version: u64) -> Entry {
    let n = u64::try_from(i).unwrap();
    Entry::File {
        content: ContentId::of(&[n.to_le_bytes(), version.to_le_bytes()].concat()),
        size: 30 + n % 7,
        kind: FileKind::Regular,
    }
}

/// A directory of `count` files, `file0000` on, file `changed` in version 1 if any.
fn directory(count: usize, changed: Option<usize>) -> Tree {
    Tree {
        entries: (0..count)
            .map(|i| {
                let version = u64::from(changed == Some(i));
                (file_name(i), file(i, version))
            })
            .collect(),
    }
}

/// The objects read by `read`, in order, run once against `store`, with their types: the
/// first is the root of a tree, the others its shards.
fn nodes_read(store: &Store, read: impl FnOnce(&dyn Fn(Hash) -> Option<Vec<u8>>)) -> Vec<Hash> {
    let asked = RefCell::new(Vec::new());
    read(&|hash| {
        asked.borrow_mut().push(hash);
        store.read(hash)
    });
    asked.into_inner()
}

/// Times the hashing of the objects `hashes` of `store`, roots in `roots`, as a reader checks
/// them: the median time of all of them, once.
fn time_hashing(
    what: &str,
    store: &Store,
    hashes: &[Hash],
    roots: &[Hash],
    per_run: usize,
) -> Duration {
    let objects: Vec<(ObjectType, &[u8])> = hashes
        .iter()
        .map(|hash| {
            let ty = if roots.contains(hash) {
                ObjectType::Tree
            } else {
                ObjectType::TreeShard
            };
            (ty, store.0[hash].as_slice())
        })
        .collect();
    for (ty, bytes) in &objects {
        assert!(
            store.0.contains_key(&ty.hash(bytes)),
            "the bytes hash to their id"
        );
    }
    let bytes: usize = objects.iter().map(|(_, bytes)| bytes.len()).sum();
    time(
        &format!("{what}: hashing its {} nodes, {bytes} bytes", objects.len()),
        per_run,
        |_| {
            for (ty, bytes) in &objects {
                black_box(ty.hash(black_box(bytes)));
            }
        },
    )
}

/// Times lookups in the directory `tree`, `levels` deep, of a thousand of its names in turn,
/// against the hashing of the nodes each of those lookups reads: a lookup of a random name
/// reads a large shard more often than a small one, since a large shard holds more names.
fn lookups(what: &str, tree: &Tree, levels: usize) {
    let mut store = Store::default();
    let root = store.put(tree);
    let all: Vec<&Name> = tree.entries.keys().collect();
    let names: Vec<&Name> = (0..1_000).map(|i| all[i * 7_919 % all.len()]).collect();
    let paths: Vec<Vec<(ObjectType, &[u8])>> = names
        .iter()
        .map(|name| {
            let path = nodes_read(&store, |read| {
                assert!(tree::lookup(root, name.as_str(), read).unwrap().is_some());
            });
            assert_eq!(path.len(), levels, "{what}: the levels read");
            path.iter()
                .map(|hash| {
                    let ty = if *hash == root.hash() {
                        ObjectType::Tree
                    } else {
                        ObjectType::TreeShard
                    };
                    (ty, store.0[hash].as_slice())
                })
                .collect()
        })
        .collect();
    let bytes: usize = paths.iter().flatten().map(|(_, bytes)| bytes.len()).sum();
    let hashing = time(
        &format!(
            "{what}: hashing the {levels} nodes of a lookup, {} bytes on average",
            bytes / paths.len()
        ),
        2_000,
        |i| {
            for (ty, bytes) in &paths[i % paths.len()] {
                black_box(ty.hash(black_box(bytes)));
            }
        },
    );
    let looked_up = time(&format!("{what}: a lookup"), 2_000, |i| {
        let name = names[i % names.len()];
        let found = tree::lookup(root, black_box(name.as_str()), |hash| store.read(hash));
        assert!(found.unwrap().is_some());
    });
    ratio(&format!("{what}: a lookup"), looked_up, hashing);
    // A memory of one node, made for each lookup: every node is new to it.
    let new_nodes = time(
        &format!("{what}: a lookup, its nodes new to a store that remembers"),
        2_000,
        |i| {
            let name = names[i % names.len()];
            let mut fetch = Remembering {
                store: &store,
                memory: CheckedNodes::new(1),
            };
            let found = ready(tree::lookup_async(
                root,
                black_box(name.as_str()),
                &mut fetch,
            ));
            assert!(found.unwrap().is_some());
        },
    );
    ratio(
        &format!("{what}: a lookup, its nodes new to a store that remembers"),
        new_nodes,
        hashing,
    );
    // Every node of the directory checked once before.
    let mut fetch = Remembering {
        store: &store,
        memory: CheckedNodes::new(16_384),
    };
    assert_eq!(ready(Tree::read_async(root, &mut fetch)).unwrap(), *tree);
    let again = time(
        &format!("{what}: a lookup, its nodes checked once before"),
        2_000,
        |i| {
            let name = names[i % names.len()];
            let found = ready(tree::lookup_async(
                root,
                black_box(name.as_str()),
                &mut fetch,
            ));
            assert!(found.unwrap().is_some());
        },
    );
    ratio(
        &format!("{what}: a lookup, its nodes checked once before"),
        again,
        hashing,
    );
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_lookup_over_one_two_and_three_levels() {
    lookups("a flat directory of 25 files", &directory(25, None), 1);
    lookups("a directory of 1,000 files", &directory(1_000, None), 2);
    lookups("a directory of 20,000 files", &directory(20_000, None), 3);
}

/// Whether a key of level 0 passes the hash test of a tree, and so may end a node.
fn passes(key: &str) -> bool {
    boundary_hash(0, key.as_bytes()) < MapKind::Tree.threshold(key.len()).unwrap()
}

/// Times decoding the node `bytes` of type `ty` with `decode`, beside hashing it, the cut
/// rule alone over its items, and the hash test alone of its keys.
fn decoding(what: &str, ty: ObjectType, bytes: &[u8], entries: &BTreeMap<Name, Entry>) {
    let per_run = (2_000_000 / bytes.len()).max(10);
    let hashing = time(
        &format!("{what} ({} bytes): hashing", bytes.len()),
        per_run,
        |_| {
            black_box(ty.hash(black_box(bytes)));
        },
    );
    let decoded = time(&format!("{what}: decoding"), per_run, |_| match ty {
        ObjectType::Tree => assert!(TreeRoot::from_bytes(black_box(bytes)).is_ok()),
        _ => assert!(TreeShard::from_bytes(black_box(bytes)).is_ok()),
    });
    ratio(&format!("{what}: decoding"), decoded, hashing);
    let items: Vec<(&[u8], usize)> = entries
        .iter()
        .map(|(name, entry)| (name.as_str().as_bytes(), tree::entry_size(name, entry)))
        .collect();
    time(&format!("{what}: the cut rule alone"), per_run, |_| {
        let mut cutter = Cutter::new(MapKind::Tree, 0);
        for &(key, size) in &items {
            black_box(cutter.push(black_box(key), size).unwrap());
        }
    });
    time(
        &format!("{what}: the hash test of each key alone"),
        per_run,
        |_| {
            for &(key, _) in &items {
                black_box(boundary_hash(0, black_box(key)));
            }
        },
    );
    if ty == ObjectType::Tree {
        let id = TreeId::from_hash(ty.hash(bytes));
        let read = time(
            &format!("{what}: read as a reader reads it"),
            per_run,
            |_| {
                let read = tree::entries(id, |_| Some(bytes.to_vec()));
                assert_eq!(read.map(Result::unwrap).count(), entries.len());
            },
        );
        ratio(&format!("{what}: read as a reader reads it"), read, hashing);
    }
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn decoding_a_node_of_64_kib_and_one_of_2_kib() {
    // Names that pass no hash test: no natural cut. Entries up to about 64 KiB, under the
    // forced cut: a flat tree, one node of the rule.
    let mut entries = BTreeMap::new();
    let mut size = 0;
    for name in (0..)
        .map(|i| format!("source-file-{i:06}.rs"))
        .filter(|name| !passes(name))
    {
        let name = Name::new(name).unwrap();
        let entry = file(entries.len(), 0);
        let item = tree::entry_size(&name, &entry);
        if size + item > 64_000 {
            break;
        }
        size += item;
        entries.insert(name, entry);
    }
    let tree = Tree { entries };
    let mut store = Store::default();
    let root = store.put(&tree);
    assert_eq!(store.0.len(), 1, "the tree is flat");
    let bytes = store.0[&root.hash()].clone();
    decoding(
        &format!("a flat tree of {} files", tree.entries.len()),
        ObjectType::Tree,
        &bytes,
        &tree.entries,
    );

    // The shard of level 0 of a directory of 1,000 files nearest to 2 KiB.
    let tree = directory(1_000, None);
    let mut store = Store::default();
    let root = store.put(&tree);
    let bytes = store
        .0
        .iter()
        .filter(|(hash, _)| **hash != root.hash())
        .map(|(_, bytes)| bytes)
        .min_by_key(|bytes| bytes.len().abs_diff(2_048))
        .unwrap()
        .clone();
    let TreeShard::Entries(entries) = TreeShard::from_bytes(&bytes).unwrap() else {
        panic!("a shard of a directory of 1,000 files holds entries");
    };
    decoding(
        &format!("a shard of {} files", entries.len()),
        ObjectType::TreeShard,
        &bytes,
        &entries,
    );
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_comparison_of_two_directories_of_1000_files_that_differ_in_one() {
    let mut store = Store::default();
    let before = store.put(&directory(1_000, None));
    let after = store.put(&directory(1_000, Some(500)));
    let read = nodes_read(&store, |read| {
        let items: Vec<_> = tree::diff(Some(before), Some(after), read)
            .map(Result::unwrap)
            .collect();
        assert_eq!(items.len(), 1);
    });
    let what = "two directories of 1,000 files compared";
    let hashing = time_hashing(what, &store, &read, &[before.hash(), after.hash()], 2_000);
    let compared = time(&format!("{what}: the comparison"), 2_000, |_| {
        let mut items = tree::diff(Some(before), Some(after), |hash| store.read(hash));
        assert!(items.next().unwrap().is_ok());
        assert!(items.next().is_none());
    });
    ratio(&format!("{what}: the comparison"), compared, hashing);
    let mut fetch = Remembering {
        store: &store,
        memory: CheckedNodes::new(16_384),
    };
    let compare = |fetch: &mut Remembering<'_>| {
        let mut items = tree::diff_async(Some(before), Some(after), fetch);
        assert!(ready(items.next()).unwrap().is_ok());
        assert!(ready(items.next()).is_none());
    };
    compare(&mut fetch);
    let again = time(
        &format!("{what}: the comparison, its nodes checked once before"),
        2_000,
        |_| compare(&mut fetch),
    );
    ratio(
        &format!("{what}: the comparison, its nodes checked once before"),
        again,
        hashing,
    );
}

/// The directories measured have the shapes the measurements say.
#[test]
fn the_directories_measured_are_flat_or_sharded_as_said() {
    let mut store = Store::default();
    let root = store.put(&directory(25, None));
    assert_eq!(store.0.len(), 1);
    let bytes = &store.0[&root.hash()];
    assert!(
        bytes.len() > 1_000 && bytes.len() < 1_400,
        "{} bytes",
        bytes.len()
    );

    let mut store = Store::default();
    let root = store.put(&directory(1_000, None));
    let TreeRoot::Sharded { level, pointers } =
        TreeRoot::from_bytes(&store.0[&root.hash()]).unwrap()
    else {
        panic!("a directory of 1,000 files is sharded");
    };
    assert_eq!(level.get(), 1);
    assert!(pointers.len() > 10);
    let rollup = pointers
        .iter()
        .fold(0, |files, pointer| files + pointer.rollup.files);
    assert_eq!(rollup, 1_000);
    assert_eq!(
        TreeRoot::from_bytes(&store.0[&root.hash()])
            .unwrap()
            .rollup(),
        Rollup {
            files: 1_000,
            dirs: 0,
            bytes: directory(1_000, None).rollup().bytes,
        }
    );
}
