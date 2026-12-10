//! A root commit of 70,000 files, the first commit of a large repository, converts with its
//! changes sharded, in memory that does not grow with the number of files.
//!
//! What the conversion holds is measured, not counted: on Linux, the peak of the memory
//! the process holds is reset before the conversion and read after it, and compared with
//! what the changes would take if they were held whole. Elsewhere it is not measured. This
//! is the only test of its file, so that nothing else runs in the process meanwhile.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a measurement of the process, from the system, on the real clock"
)]

mod support;

use std::time::{Duration, Instant};

use urd_git::commit::Commit;
use urd_git::oid::{Kind, Oid};
use urd_git::tree::{self, EntryKind};
use urd_import::changes::Trees;
use urd_import::config::Config;
use urd_import::convert;
use urd_import::memory::MemoryRepository;
use urd_import::source::Repository as _;
use urd_types::changeset::FileChanges;

use support::model::content_id;

/// The field `name` of the status of this process, in KiB, if the system tells.
fn status(name: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with(name))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

/// Sets the peak of memory held back to what is held now, if the system can.
fn reset_peak() -> bool {
    std::fs::write("/proc/self/clear_refs", b"5").is_ok()
}

/// What a conversion of `files` files took: the time, the growth of the memory held at
/// its peak in KiB if measured, the nodes made and their bytes.
struct Measured {
    time: Duration,
    growth: Option<u64>,
    nodes: usize,
    node_bytes: usize,
}

/// The trees of `files` files, in directories of a hundred files, ten to a directory above
/// them, put in `memory` one at a time, so that building them leaves little memory freed
/// for the conversion to use unseen; gives the root.
fn build(memory: &mut MemoryRepository, files: usize) -> Oid {
    let mut top = Vec::new();
    for d in 0..files.div_ceil(1000) {
        let mut middle = Vec::new();
        for e in 0..10 {
            let start = d * 1000 + e * 100;
            if start >= files {
                break;
            }
            let leaf = (start..files.min(start + 100)).map(|n| {
                let blob = Oid::from_sha1([u8::try_from(1 + n % 7).unwrap(); 20]);
                (EntryKind::File, format!("f{:02}", n % 100), blob)
            });
            let id = memory
                .insert(Kind::Tree, tree::build(leaf).unwrap())
                .unwrap();
            middle.push((EntryKind::Directory, format!("e{e}"), id));
        }
        let id = memory
            .insert(Kind::Tree, tree::build(middle).unwrap())
            .unwrap();
        top.push((EntryKind::Directory, format!("d{d}"), id));
    }
    memory
        .insert(Kind::Tree, tree::build(top).unwrap())
        .unwrap()
}

/// Converts a root commit of `files` files.
fn convert_root(files: usize) -> Measured {
    let mut memory = MemoryRepository::new();
    let root = build(&mut memory, files);
    let bytes = format!("tree {root}\nauthor A <a@x> 1 +0000\ncommitter A <a@x> 1 +0000\n\nm\n");
    let commit = Commit::parse(bytes.as_bytes()).unwrap();
    let mut reader = memory.reader().unwrap();
    let mut nodes = 0;
    let mut node_bytes = 0;
    let mut contents = 0;

    let measured = reset_peak();
    let before = status("VmRSS:");
    let start = Instant::now();
    let converted = convert::convert(
        &mut reader,
        &mut Trees::none(),
        &commit,
        Oid::from_sha1([1; 20]),
        &[],
        |blob| {
            contents += 1;
            Ok::<_, std::convert::Infallible>((content_id(blob), 5))
        },
        |node| {
            nodes += 1;
            node_bytes += node.bytes.len();
        },
        Config::default(),
    )
    .unwrap();
    let time = start.elapsed();
    let peak = status("VmHWM:");
    assert!(matches!(
        converted.changeset.file_changes,
        FileChanges::Sharded(_)
    ));
    assert_eq!(contents, files);
    let growth = match (measured, before, peak) {
        (true, Some(before), Some(peak)) => Some(peak.saturating_sub(before)),
        _ => None,
    };
    Measured {
        time,
        growth,
        nodes,
        node_bytes,
    }
}

#[test]
fn a_root_commit_of_70000_files_converts_in_memory_that_does_not_grow_with_it() {
    for files in [7_000, 70_000] {
        let measured = convert_root(files);
        eprintln!(
            "{files} files: {:?}, {} nodes of {} KiB in all, memory held at the peak: {}",
            measured.time,
            measured.nodes,
            measured.node_bytes / 1024,
            measured
                .growth
                .map_or_else(|| "not measured".to_owned(), |kib| format!("+{kib} KiB")),
        );
        if let Some(growth) = measured.growth {
            // The changes held whole would take more than their encoding, which is the
            // bytes of the nodes: a bounded conversion holds a small part of it.
            assert!(
                growth * 1024 < measured.node_bytes as u64 / 2 + (1 << 20),
                "{growth} KiB held for {} KiB of changes",
                measured.node_bytes / 1024
            );
        }
    }
}
