//! What the core costs: a lookup and a getattr answered from memory, and the status of a
//! workspace over a base of 100,000 files with 100 changed. Run by hand, built for release:
//!
//! ```text
//! cargo test --release -p urd-vfs --test speed -- --ignored --nocapture --test-threads 1
//! ```
//!
//! It prints each measure against its budget: a lookup or a getattr of an inode in memory,
//! polled once as a backend polls it, within 2 µs; a status within 5 ms, once its files'
//! hashes are known. It measures, and fails only if a call fails: timings on a shared
//! machine vary too much for a verdict.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test, which panics on a failure"
)]
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "timings, for a person to read"
)]

mod support;

use std::time::Duration;

use support::{BaseItem, Place, build_base, now, runtime};
use tokio::time::Instant;
use urd_vfs::{MemSource, OpenFlags, Options, ROOT, RequestFs};

fn verdict(within: bool) -> &'static str {
    if within { "within" } else { "OVER" }
}

fn median(mut durations: Vec<Duration>) -> Duration {
    durations.sort();
    durations[durations.len() / 2]
}

fn micros(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e6
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

/// A base of `dirs` directories of `files` files each, every file a few bytes of its own.
fn wide_base(dirs: usize, files: usize) -> (MemSource, urd_types::id::TreeId) {
    let source = MemSource::new();
    let mut items = Vec::with_capacity(dirs * files);
    for dir in 0..dirs {
        for file in 0..files {
            let path = format!("d{dir:03}/f{file:04}");
            let data = path.as_bytes().to_vec();
            items.push((path, BaseItem::File { exec: false, data }));
        }
    }
    let (base, _) = build_base(&source, &items);
    (source, base)
}

fn lookups_and_getattrs(case_insensitive: bool) {
    const DIRS: usize = 10;
    const FILES: usize = 1000;
    const ROUNDS: usize = 7;
    let (source, base) = wide_base(DIRS, FILES);
    let options = Options {
        case_insensitive,
        ..Options::default()
    };
    let place = Place::new("speed-lookup", source, base, options);
    runtime().block_on(async {
        let vfs = place.open().await;
        let mut dirs = Vec::new();
        for dir in 0..DIRS {
            let name = format!("d{dir:03}");
            dirs.push(now(vfs.lookup(ROOT, name.as_bytes())).unwrap().attr.ino);
        }
        let names: Vec<String> = (0..FILES).map(|file| format!("f{file:04}")).collect();
        // Every tree read and every inode in memory, as after a first walk.
        let mut inodes = Vec::new();
        for dir in &dirs {
            for name in &names {
                inodes.push(now(vfs.lookup(*dir, name.as_bytes())).unwrap().attr.ino);
            }
        }

        let upper: Vec<String> = names.iter().map(|name| name.to_uppercase()).collect();
        let mut lookup = Vec::new();
        let mut getattr = Vec::new();
        let mut other_case = Vec::new();
        for _ in 0..ROUNDS {
            let start = Instant::now();
            for dir in &dirs {
                for name in &names {
                    now(vfs.lookup(*dir, name.as_bytes())).unwrap();
                }
            }
            lookup.push(start.elapsed() / (DIRS * FILES) as u32);

            let start = Instant::now();
            for ino in &inodes {
                now(vfs.getattr(*ino)).unwrap();
            }
            getattr.push(start.elapsed() / inodes.len() as u32);

            // Another case: no entry where case counts, the entry through the names
            // folded where it doesn't.
            let start = Instant::now();
            for dir in &dirs {
                for name in &upper {
                    let found = now(vfs.lookup(*dir, name.as_bytes()));
                    assert_eq!(found.is_ok(), case_insensitive);
                }
            }
            other_case.push(start.elapsed() / (DIRS * FILES) as u32);
        }
        if case_insensitive {
            for ino in &inodes {
                vfs.forget(*ino, ROUNDS as u64);
            }
        }
        // Give the lookups back, as a kernel would.
        for ino in &inodes {
            vfs.forget(*ino, ROUNDS as u64 + 1);
        }
        let mode = if case_insensitive {
            "ignoring case"
        } else {
            "with case"
        };
        for (what, durations) in [
            ("lookup of a name", lookup),
            ("getattr", getattr),
            ("lookup of a name in another case", other_case),
        ] {
            let at = median(durations);
            println!(
                "{what}, {mode}: {:.2} µs median of {ROUNDS} rounds of {} ({} 2 µs)",
                micros(at),
                DIRS * FILES,
                verdict(at <= Duration::from_micros(2)),
            );
        }
    });
    place.remove();
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn lookup_and_getattr_answer_from_memory_within_two_microseconds() {
    lookups_and_getattrs(false);
    lookups_and_getattrs(true);
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn status_over_a_hundred_thousand_files_with_a_hundred_changed_within_five_milliseconds() {
    const DIRS: usize = 100;
    const FILES: usize = 1000;
    let built = Instant::now();
    let (source, base) = wide_base(DIRS, FILES);
    println!(
        "a base of {} files built in {:.0} ms",
        DIRS * FILES,
        millis(built.elapsed())
    );
    let place = Place::new("speed-status", source, base, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        let mut changed = Vec::new();
        for dir in 0..DIRS {
            let dir_name = format!("d{dir:03}");
            let file_name = format!("f{:04}", (dir * 7) % FILES);
            let dir = vfs
                .lookup(ROOT, dir_name.as_bytes())
                .await
                .unwrap()
                .attr
                .ino;
            let ino = vfs
                .lookup(dir, file_name.as_bytes())
                .await
                .unwrap()
                .attr
                .ino;
            let opened = vfs.open(ino, OpenFlags::read_write()).await.unwrap();
            vfs.write(ino, opened.fh, 0, b"changed").await.unwrap();
            vfs.release(ino, opened.fh).await.unwrap();
            changed.push(ino);
        }

        let start = Instant::now();
        let status = vfs.status().await.unwrap();
        let first = start.elapsed();
        assert_eq!(status.changes.len(), DIRS);
        println!(
            "first status, hashing the {} files written: {:.2} ms ({} 5 ms)",
            DIRS,
            millis(first),
            verdict(first <= Duration::from_millis(5))
        );

        let start = Instant::now();
        vfs.status().await.unwrap();
        let cached = start.elapsed();
        println!("status again, nothing changed: {:.1} µs", micros(cached));

        // The usual case: one more write since the last status.
        let mut after_write = Vec::new();
        for round in 0..21 {
            let ino = changed[round % changed.len()];
            let opened = vfs.open(ino, OpenFlags::read_write()).await.unwrap();
            vfs.write(ino, opened.fh, 7, b"!").await.unwrap();
            vfs.release(ino, opened.fh).await.unwrap();
            let start = Instant::now();
            let status = vfs.status().await.unwrap();
            after_write.push(start.elapsed());
            assert_eq!(status.changes.len(), DIRS);
        }
        let worst = *after_write.iter().max().unwrap();
        let at = median(after_write);
        println!(
            "status after one more write: {:.2} ms median, {:.2} ms worst of 21 ({} 5 ms)",
            millis(at),
            millis(worst),
            verdict(at <= Duration::from_millis(5))
        );
    });
    place.remove();
}
