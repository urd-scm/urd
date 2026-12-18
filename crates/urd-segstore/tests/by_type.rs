//! The objects of a store by type: a measurement, run by hand, printed and not asserted.
//!
//! It reads the segments of the directory `URD_SEGSTORE_SCAN` names (a store's `objects`
//! directory), which it never writes to, and is skipped without it:
//!
//! ```sh
//! URD_SEGSTORE_SCAN=/path/to/.urd/store/objects \
//!   cargo test --release -p urd-segstore --test by_type -- --ignored --nocapture
//! ```
//!
//! For each type of object: the frames that verify, the distinct ids among them, the bytes
//! of the objects whole, and the bytes of their frames as stored.

#![allow(
    clippy::unwrap_used,
    clippy::disallowed_methods,
    reason = "a measurement of a real store on the disk"
)]
#![allow(clippy::cast_precision_loss, reason = "sizes shown in MiB")]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use urd_segstore::scan::scan;
use urd_segstore::segment::{HEADER_LEN, parse_file_name};
use urd_types::Hash;
use urd_types::object::ObjectType;

/// What a store holds of one type.
#[derive(Default)]
struct Kind {
    frames: u64,
    ids: BTreeSet<Hash>,
    whole: u64,
    stored: u64,
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1 << 20)
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn the_objects_of_a_store_by_type() {
    let Some(dir) = std::env::var_os("URD_SEGSTORE_SCAN").map(PathBuf::from) else {
        eprintln!("URD_SEGSTORE_SCAN is not set: nothing to measure");
        return;
    };
    let mut segments: Vec<(u64, PathBuf)> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.unwrap();
            parse_file_name(&entry.file_name()).map(|number| (number, entry.path()))
        })
        .collect();
    segments.sort();
    let mut kinds: BTreeMap<u8, Kind> = BTreeMap::new();
    let (mut bytes_all, mut damaged) = (0u64, 0u64);
    for (_, path) in &segments {
        let bytes = std::fs::read(path).unwrap();
        bytes_all += bytes.len() as u64;
        let found = scan(&bytes[HEADER_LEN.min(bytes.len())..]);
        damaged += found
            .damaged
            .iter()
            .map(|range| range.end - range.start)
            .sum::<u64>();
        for frame in found.objects {
            let kind = kinds.entry(frame.tag).or_default();
            kind.frames += 1;
            kind.ids.insert(frame.id);
            kind.whole += u64::from(frame.raw_len);
            kind.stored += frame.len;
        }
    }
    println!(
        "the store at {}: {} segments, {:.1} MiB, {damaged} bytes damaged",
        dir.display(),
        segments.len(),
        mib(bytes_all)
    );
    println!("| type | frames | ids | MiB whole | MiB stored |");
    println!("|---|---|---|---|---|");
    for (tag, kind) in &kinds {
        let name = ObjectType::from_tag(*tag)
            .map_or_else(|| format!("{tag:#04x}"), |ty| format!("{ty:?}"));
        println!(
            "| {name} | {} | {} | {:.1} | {:.1} |",
            kind.frames,
            kind.ids.len(),
            mib(kind.whole),
            mib(kind.stored)
        );
        println!(
            "TYPE\t{name}\t{}\t{}\t{}\t{}",
            kind.frames,
            kind.ids.len(),
            kind.whole,
            kind.stored
        );
    }
}
