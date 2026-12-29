//! How fast ids are computed and trees are read: printed, not asserted, since a machine
//! shared with other work gives times that vary. Run them in a release build:
//!
//! ```sh
//! cargo test --release -p urd-git --test it -- --ignored --nocapture speed:: --skip stream_speed
//! ```

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::time::Duration;

use urd_git::oid::{Hasher, Kind, Oid, oid};
use urd_git::tree::{self, EntryKind, build};

/// How many times each measurement runs: the fastest run counts.
const ROUNDS: usize = 5;

/// The time `work` takes, the fastest of [`ROUNDS`] runs.
#[allow(
    clippy::disallowed_methods,
    reason = "a measurement of the real machine, on the real clock"
)]
fn fastest(mut work: impl FnMut()) -> Duration {
    (0..ROUNDS)
        .map(|_| {
            let start = std::time::Instant::now();
            work();
            start.elapsed()
        })
        .min()
        .unwrap()
}

/// Bytes that look random, from splitmix64.
fn bytes(len: usize) -> Vec<u8> {
    let mut state = 0u64;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        out.extend_from_slice(&(z ^ (z >> 31)).to_le_bytes());
    }
    out.truncate(len);
    out
}

/// So many millions per second.
fn millions_per_second(count: u32, time: Duration) -> f64 {
    f64::from(count) / 1e6 / time.as_secs_f64()
}

#[test]
#[ignore = "a measurement: run it in a release build, see the top of the file"]
fn hashing() {
    const LEN: u32 = 256 << 20;
    let data = bytes(LEN as usize);
    let mut id = None;
    let whole = fastest(|| id = Some(oid(Kind::Blob, &data).unwrap()));
    let pieces = fastest(|| {
        let mut hasher = Hasher::new(Kind::Blob, u64::from(LEN));
        for piece in data.chunks(64 << 10) {
            hasher.update(piece);
        }
        assert_eq!(Some(hasher.finish().unwrap()), id);
    });
    println!(
        "hashing {} MiB: {:.0} MB/s whole, {:.0} MB/s in pieces of 64 KiB",
        LEN >> 20,
        millions_per_second(LEN, whole),
        millions_per_second(LEN, pieces)
    );
}

#[test]
#[ignore = "a measurement: run it in a release build, see the top of the file"]
fn reading_trees() {
    // Trees of a thousand entries, as large directories have, with names of about twenty
    // bytes; a million entries in all.
    const ENTRIES: u32 = 1000;
    const TREES: u32 = 1000;
    let ids = bytes(20 * ENTRIES as usize);
    let trees: Vec<Vec<u8>> = (0..TREES)
        .map(|t| {
            build((0..ENTRIES as usize).map(|e| {
                let kind = if e % 10 == 0 {
                    EntryKind::Directory
                } else {
                    EntryKind::File
                };
                let name = format!("entry-{t:04}-{e:06}.rs");
                let id: [u8; 20] = ids[20 * e..20 * (e + 1)].try_into().unwrap();
                (kind, name, Oid::from_sha1(id))
            }))
            .unwrap()
        })
        .collect();
    let mut read = 0;
    let time = fastest(|| {
        read = 0;
        for bytes in &trees {
            for entry in tree::entries(bytes) {
                std::hint::black_box(entry.unwrap());
                read += 1;
            }
        }
    });
    assert_eq!(read, ENTRIES * TREES);
    let checked = fastest(|| {
        for bytes in &trees {
            let entries = tree::parse(bytes).unwrap();
            assert_eq!(tree::check(&entries), []);
        }
    });
    println!(
        "trees: {:.1} million entries/s read, {:.1} million entries/s read and checked",
        millions_per_second(read, time),
        millions_per_second(read, checked)
    );
}
