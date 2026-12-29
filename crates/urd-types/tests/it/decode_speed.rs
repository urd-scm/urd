//! The time of decoding the nodes of a tree, in memory, with no store. A measurement, run by
//! hand in release:
//!
//! ```text
//! cargo test --release -p urd-types --test it -- --ignored --nocapture --test-threads 1 \
//!   decode_speed::
//! ```
//!
//! - **A flat tree of 1,024 entries**, files and directories with names of 8 to 30 bytes
//!   that pass no hash test: past the flat limit, a flat tree is one node of the cut rule,
//!   so every check, the cut rule at every entry past the minimum among them. And the same
//!   read as a reader of a stored tree reads it: its bytes checked against their id, then
//!   its entries one by one.
//! - **A shard of 1,024 entries**, the last of its level, whose names pass no hash test:
//!   the cut rule is checked at every entry past the minimum.
//! - **A node of 1,024 file changes**, the last of its level, likewise.
//!
//! Each is decoded many times per run; the median of the runs is given per entry, with the
//! load of the machine beside each run. `URD_DECODE_RUNS` sets the runs (9 by default).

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
use std::hint::black_box;
use std::time::{Duration, Instant};

use urd_types::changeset::{FileChange, FileChangeList, FileKind};
use urd_types::id::{ContentId, TreeId};
use urd_types::object::Object;
use urd_types::path::{Name, RepoPath};
use urd_types::shard::{MapKind, boundary_hash};
use urd_types::tree::{self, Entry, Rollup, Tree, TreeRoot, TreeShard};

/// The number of entries of each node.
const ENTRIES: usize = 1_024;

/// The decodes timed in one run.
const DECODES: u32 = 200;

/// The number of runs: `URD_DECODE_RUNS`, 9 by default.
fn runs() -> usize {
    std::env::var("URD_DECODE_RUNS")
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

/// The name of entry `i`: 8 to 30 bytes, as names of source files are.
fn name_text(i: usize) -> String {
    let stem = [
        "a",
        "main",
        "readme",
        "configuration",
        "test-helper-of-parsing",
    ][i % 5];
    format!("{stem}-{i:05}.rs")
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
        Entry::File {
            content: ContentId::of(&n.to_le_bytes()),
            size: n * 37,
            kind: FileKind::Regular,
        }
    }
}

/// Whether a key of level 0 passes the hash test of a map of `kind`, and so may end a node.
fn passes(kind: MapKind, key: &str) -> bool {
    boundary_hash(0, key.as_bytes()) < kind.threshold(key.len()).unwrap()
}

/// Times `decode` on `bytes`, `DECODES` times a run: the median time per entry.
fn time(what: &str, bytes: &[u8], decode: impl Fn(&[u8]) -> bool) -> Duration {
    assert!(decode(bytes), "{what}: the node does not decode");
    let mut each = Vec::new();
    for run in 0..runs() {
        let start = Instant::now();
        for _ in 0..DECODES {
            assert!(decode(black_box(bytes)));
        }
        let per_entry = start.elapsed() / DECODES / u32::try_from(ENTRIES).unwrap();
        println!(
            "{what}, run {run}: {:.3} µs an entry; load {}",
            per_entry.as_secs_f64() * 1e6,
            load()
        );
        each.push(per_entry);
    }
    each.sort();
    let median = each[each.len() / 2];
    println!(
        "{what} ({} bytes), median: {:.3} µs an entry",
        bytes.len(),
        median.as_secs_f64() * 1e6
    );
    median
}

/// A flat tree of 1,024 entries whose names pass no hash test: the rule makes one node of
/// them, so the tree is flat, though past the flat limit.
fn flat_tree() -> Tree {
    Tree {
        entries: (0..)
            .map(|i| (name_text(i), i))
            .filter(|(name, _)| !passes(MapKind::Tree, name))
            .take(ENTRIES)
            .map(|(name, i)| (Name::new(name).unwrap(), entry(i)))
            .collect(),
    }
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_flat_tree_of_1024_entries() {
    let tree = flat_tree();
    let mut objects = 0;
    tree.build(|_| objects += 1);
    assert_eq!(objects, 1, "the tree is flat");
    let bytes = TreeRoot::Flat(tree).to_bytes();
    time("a flat tree of 1,024 entries", &bytes, |bytes| {
        TreeRoot::from_bytes(bytes).is_ok()
    });
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_flat_tree_of_1024_entries_read_as_a_reader_reads_it() {
    // What every reader of a stored tree pays for one node: its bytes checked against their
    // id, decoded, and its entries given one by one.
    let tree = flat_tree();
    let bytes = TreeRoot::Flat(tree).to_bytes();
    let id = TreeId::of(&bytes);
    time("a flat tree of 1,024 entries, read", &bytes, |bytes| {
        let mut read = 0;
        for entry in tree::entries(id, |_| Some(bytes.to_vec())) {
            black_box(entry.unwrap());
            read += 1;
        }
        read == ENTRIES
    });
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_shard_of_1024_entries_checked_against_the_cut_rule() {
    // Names that pass no hash test: no natural cut, and 1,024 entries stay under the forced
    // one. The shard is the last of its level, so it need not end at a cut.
    let entries: BTreeMap<Name, Entry> = (0..)
        .map(name_text)
        .filter(|name| !passes(MapKind::Tree, name))
        .take(ENTRIES)
        .enumerate()
        .map(|(i, name)| (Name::new(name).unwrap(), entry(i)))
        .collect();
    let bytes = TreeShard::Entries(entries).to_bytes();
    assert!(
        bytes.len() > MapKind::Tree.minimum(),
        "past the minimum, the rule is checked"
    );
    time("a shard of 1,024 entries", &bytes, |bytes| {
        TreeShard::from_bytes(bytes).is_ok()
    });
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_node_of_1024_file_changes_checked_against_the_cut_rule() {
    // Short paths: a node of file changes is cut before 57,152 bytes, as a change may be
    // large.
    let changes: BTreeMap<RepoPath, FileChange> = (0..)
        .map(|i| format!("d/{i:05}"))
        .filter(|path| !passes(MapKind::FileChanges, path))
        .take(ENTRIES)
        .enumerate()
        .map(|(i, path)| {
            let n = u64::try_from(i).unwrap();
            let change = if i % 10 == 9 {
                FileChange::Delete
            } else {
                FileChange::Change {
                    content: ContentId::of(&n.to_le_bytes()),
                    size: n,
                    kind: FileKind::Regular,
                    copy_from: None,
                }
            };
            (RepoPath::new(path).unwrap(), change)
        })
        .collect();
    let bytes = FileChangeList::Changes(changes).to_bytes();
    time("a node of 1,024 file changes", &bytes, |bytes| {
        FileChangeList::from_bytes(bytes).is_ok()
    });
}
