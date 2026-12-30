//! What a request costs, through a real mount: stats of one file with nothing cached
//! (ttl 0), so that each goes to the filesystem as a LOOKUP and a GETATTR.
//!
//! Run by hand, in a release build:
//! `cargo test --release -p urd-fuse --test it -- --ignored --nocapture speed::`.
//! The times are printed, not asserted.

#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    reason = "a measurement run by hand, which may panic on a failure"
)]
#![allow(
    clippy::cast_precision_loss,
    reason = "counts far below 2^52, divided for a rate"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a real mount, used as programs do, and timed on the clock"
)]

use std::ffi::OsStr;
use std::fs;
use std::num::NonZeroUsize;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use urd_fuse::abi::ROOT_ID;
use urd_fuse::init::Config;
use urd_fuse::reply::{Attr, Entry, ReplyAttr, ReplyEntry};
use urd_fuse::{Context, Errno, Filesystem, MountOptions, mount};

const STATS: u32 = 10_000;
const FILE: u64 = 2;

/// A root holding one empty file, which counts the requests it answers.
struct Counted {
    requests: Arc<AtomicU64>,
    owner: (u32, u32),
}

impl Counted {
    fn attr(&self, ino: u64) -> Attr {
        Attr {
            ino,
            mode: if ino == ROOT_ID { 0o040_755 } else { 0o100_644 },
            nlink: 1,
            uid: self.owner.0,
            gid: self.owner.1,
            blksize: 4096,
            ..Attr::default()
        }
    }
}

impl Filesystem for Counted {
    fn lookup(&self, _: &Context<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        if parent == ROOT_ID && name == "file" {
            // Nothing is counted: this filesystem never forgets its one file.
            let _ = reply.entry(&Entry {
                ino: FILE,
                generation: 0,
                attr: self.attr(FILE),
                entry_ttl: Duration::ZERO,
                attr_ttl: Duration::ZERO,
            });
        } else {
            reply.error(Errno::ENOENT);
        }
    }

    fn getattr(&self, _: &Context<'_>, ino: u64, _: Option<u64>, reply: ReplyAttr) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        reply.attr(&self.attr(ino), Duration::ZERO);
    }
}

fn measure(name: &str, threads: usize, statters: usize) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("urd-fuse-speed")
        .join(format!("{name}-{}", std::process::id()));
    let point = dir.join("mnt");
    fs::create_dir_all(&point).unwrap();
    let meta = fs::metadata(&point).unwrap();
    let requests = Arc::new(AtomicU64::new(0));
    let fs = Counted {
        requests: requests.clone(),
        owner: (
            std::os::unix::fs::MetadataExt::uid(&meta),
            std::os::unix::fs::MetadataExt::gid(&meta),
        ),
    };
    let config = Config {
        threads: NonZeroUsize::new(threads),
        ..Config::default()
    };
    let mounted = mount(&point, &MountOptions::new(), &config, fs).unwrap();
    let file = point.join("file");
    fs::metadata(&file).unwrap();
    requests.store(0, Ordering::Relaxed);
    let per = STATS / u32::try_from(statters).unwrap();
    let start = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..statters {
            scope.spawn(|| {
                for _ in 0..per {
                    fs::metadata(&file).unwrap();
                }
            });
        }
    });
    let elapsed = start.elapsed();
    let requests = requests.load(Ordering::Relaxed);
    mounted.unmount().unwrap();
    let _ = fs::remove_dir_all(&dir);
    let stats = per * u32::try_from(statters).unwrap();
    println!(
        "{name}: {threads} workers, {statters} statting: {stats} stats in {elapsed:.2?}: \
         {:.1} µs a stat, {requests} requests, {:.1} µs a request",
        elapsed.as_secs_f64() * 1e6 / f64::from(stats),
        elapsed.as_secs_f64() * 1e6 / requests as f64,
    );
}

#[test]
#[ignore = "a measurement, run by hand in a release build"]
fn the_cost_of_a_request() {
    if !Path::new("/dev/fuse").exists() || Command::new("fusermount3").arg("-V").output().is_err() {
        eprintln!("skipped: no /dev/fuse or no fusermount3");
        return;
    }
    measure("one-worker", 1, 1);
    measure("workers", Config::default().worker_threads(), 1);
    measure("parallel", Config::default().worker_threads(), 8);
}
