//! What the core costs: a lookup and a getattr answered from memory, the status of a
//! workspace over a base of 100,000 files with 100 changed, a move of that base to one
//! that differs in 100 files, and 2,600 changes of names and modes each made durable before
//! the next, and a listing by cookie of a directory of 5,000 and of 100,000 entries. Run by
//! hand, built for release:
//!
//! ```text
//! cargo test --release -p urd-vfs --test it -- --ignored --nocapture --test-threads 1 speed::
//! ```
//!
//! It prints each measure against its budget: a lookup or a getattr of an inode in memory,
//! polled once as a backend polls it, within 2 µs; a status within 5 ms, once its files'
//! hashes are known; a move within 5 ms with no file changed in the workspace, within
//! 20 ms with 100 changed of which 10 are merged; the 2,600 changes within 400 ms, on the
//! disk of the build's folder. It measures, and fails only if a call fails: timings on a
//! shared machine vary too much for a verdict.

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

use crate::support;

use std::time::Duration;

use support::{BaseItem, MemVfs, Place, build_base, now, remove_tree, runtime, scratch_dir};
use tokio::time::Instant;
use urd_env::RealEnv;
use urd_meta::LocalMeta;
use urd_types::id::TreeId;
use urd_vfs::{
    Durability, FileCache, Lookups, MemSource, MoveLabels, OpenFlags, Options, ROOT, RenameFlags,
    RequestFs, SetAttr, StoreOverlay, Vfs,
};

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
fn wide_base(dirs: usize, files: usize) -> (MemSource, TreeId) {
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

/// The lines of the file at `path` of a base: three lines, the last one changed in the
/// other base if `changed`.
fn lines(path: &str, changed: bool) -> Vec<u8> {
    let last = if changed { "changed" } else { "last" };
    format!("{path}\nmiddle\n{last}\n").into_bytes()
}

/// Two bases of `dirs` directories of `files` files each, that differ in one file of each
/// directory; and the paths of those files.
fn two_bases(dirs: usize, files: usize) -> (MemSource, TreeId, TreeId, Vec<String>) {
    let source = MemSource::new();
    let mut old = Vec::with_capacity(dirs * files);
    let mut new = Vec::with_capacity(dirs * files);
    let mut changed = Vec::new();
    for dir in 0..dirs {
        for file in 0..files {
            let path = format!("dir{dir:03}/file{file:04}");
            let differs = file == (dir * 7) % files;
            if differs {
                changed.push(path.clone());
            }
            let item = |changed| BaseItem::File {
                exec: false,
                data: lines(&path, changed),
            };
            old.push((path.clone(), item(false)));
            new.push((path.clone(), item(differs)));
        }
    }
    let (old, _) = build_base(&source, &old);
    let (new, _) = build_base(&source, &new);
    (source, old, new, changed)
}

async fn walk(vfs: &MemVfs, path: &str) -> u64 {
    let mut ino = ROOT;
    for name in path.split('/') {
        ino = vfs.lookup(ino, name.as_bytes()).await.unwrap().attr.ino;
    }
    ino
}

/// Moves `vfs` back and forth between `old` and `new` `rounds` times, and gives the time
/// of each move; checks that each merges `merged` files.
async fn moves(
    vfs: &MemVfs,
    old: TreeId,
    new: TreeId,
    rounds: usize,
    merged: usize,
) -> Vec<Duration> {
    let labels = MoveLabels::default();
    let mut times = Vec::new();
    for round in 0..rounds {
        let to = if round % 2 == 0 { new } else { old };
        let start = Instant::now();
        let report = vfs.move_base(to, &labels).await.unwrap();
        times.push(start.elapsed());
        assert_eq!(report.merged.len(), merged);
        assert_eq!(report.conflicts, []);
        vfs.take_invalidations();
    }
    times
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn a_move_over_a_hundred_thousand_files_differing_in_a_hundred_within_budget() {
    const DIRS: usize = 100;
    const FILES: usize = 1000;
    const ROUNDS: usize = 9;
    let (source, old, new, changed) = two_bases(DIRS, FILES);
    let report = |what: &str, times: Vec<Duration>, budget: Duration| {
        let worst = *times.iter().max().unwrap();
        let at = median(times);
        println!(
            "{what}: {:.2} ms median, {:.2} ms worst of {ROUNDS} ({} {} ms)",
            millis(at),
            millis(worst),
            verdict(at <= budget),
            budget.as_millis()
        );
    };

    // Nothing loaded: the roots compared, nothing below.
    let place = Place::new("speed-move", source.clone(), old, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        report(
            "move, nothing loaded",
            moves(&vfs, old, new, ROUNDS, 0).await,
            Duration::from_millis(5),
        );
    });
    place.remove();

    // Every directory listed and every file that differs looked up: each directory
    // compared, each file's entry swapped.
    let place = Place::new("speed-move", source.clone(), old, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        for path in &changed {
            walk(&vfs, path).await;
        }
        report(
            "move, the 100 paths loaded",
            moves(&vfs, old, new, ROUNDS, 0).await,
            Duration::from_millis(5),
        );
    });
    place.remove();

    // 100 files changed in the workspace, 10 of them among those that differ: merged,
    // each to a file of its own, synced.
    let place = Place::new("speed-move", source, old, Options::default());
    runtime().block_on(async {
        let vfs = place.open().await;
        for path in &changed {
            walk(&vfs, path).await;
        }
        let mut written = Vec::new();
        for (k, path) in changed.iter().enumerate() {
            let (dir, _) = path.split_once('/').unwrap();
            // Ten files that differ; ninety that don't, beside them.
            let target = if k < 10 {
                path.clone()
            } else {
                format!("{dir}/file{:04}", (k * 7 + 1) % FILES)
            };
            let ino = walk(&vfs, &target).await;
            let opened = vfs.open(ino, OpenFlags::read_write()).await.unwrap();
            vfs.write(ino, opened.fh, 0, b"DIR").await.unwrap();
            vfs.release(ino, opened.fh).await.unwrap();
            written.push(ino);
        }
        assert_eq!(written.len(), 100);
        vfs.sync().await.unwrap();
        report(
            "move, 100 files changed, 10 merged",
            moves(&vfs, old, new, ROUNDS, 10).await,
            Duration::from_millis(20),
        );
    });
    place.remove();
}

/// How each change is made durable before the next.
#[derive(Clone, Copy, Debug)]
enum Durable {
    /// A sync of the whole overlay, as an `fsyncdir` makes.
    Sync,
    /// Through the overlay's log.
    Persist(Durability),
}

/// 2,600 changes of names and modes in a workspace whose state is in a store on the disk,
/// each made durable as `durable` says before the next: the time of all.
fn changes_made_durable(durable: Durable) -> Duration {
    const FILES: usize = 1300;
    let source = MemSource::new();
    let items: Vec<(String, BaseItem)> = (0..FILES)
        .map(|n| {
            let path = format!("d/f{n:04}");
            let data = path.as_bytes().to_vec();
            (path, BaseItem::File { exec: false, data })
        })
        .collect();
    let (base, _) = build_base(&source, &items);
    let env = RealEnv::new();
    let dir = scratch_dir(&env, "speed-durable");
    let took = runtime().block_on(async {
        let overlay = StoreOverlay::open_local(env.clone(), &dir.join("ws"))
            .await
            .unwrap();
        let overlay = match durable {
            Durable::Sync => overlay,
            Durable::Persist(_) => overlay.logged().await.unwrap(),
        };
        let cache = FileCache::open(env.clone(), &dir.join("cache"))
            .await
            .unwrap();
        let vfs = Vfs::open(
            env.clone(),
            source,
            overlay,
            cache,
            base,
            Options::default(),
        )
        .await
        .unwrap();
        let d = vfs.lookup(ROOT, b"d").await.unwrap().attr.ino;
        let start = Instant::now();
        for n in 0..FILES {
            let (from, to) = (format!("f{n:04}"), format!("g{n:04}"));
            vfs.rename(d, from.as_bytes(), d, to.as_bytes(), RenameFlags::default())
                .await
                .unwrap();
            make_durable(&vfs, durable).await;
            let ino = vfs.lookup(d, to.as_bytes()).await.unwrap().attr.ino;
            let mode = SetAttr {
                perm: Some(0o600),
                ..SetAttr::default()
            };
            vfs.setattr(ino, None, mode).await.unwrap();
            make_durable(&vfs, durable).await;
        }
        let took = start.elapsed();
        vfs.sync().await.unwrap();
        vfs.overlay().close().await.unwrap();
        took
    });
    remove_tree(&env, &dir);
    took
}

/// A workspace whose state is in a store on the disk.
type DiskVfs = Vfs<RealEnv, MemSource, StoreOverlay<RealEnv, LocalMeta<RealEnv>>>;

async fn make_durable(vfs: &DiskVfs, durable: Durable) {
    match durable {
        Durable::Sync => vfs.sync().await.unwrap(),
        Durable::Persist(level) => vfs.persist(level).await.unwrap(),
    }
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn name_and_mode_changes_each_made_durable_before_the_next_within_budget() {
    for durable in [
        Durable::Persist(Durability::Process),
        Durable::Persist(Durability::Disk),
        Durable::Sync,
    ] {
        let mut times = Vec::new();
        for _ in 0..3 {
            times.push(changes_made_durable(durable));
        }
        let at = median(times);
        println!(
            "2,600 changes of names and modes, each made durable by {durable:?}: {:.0} ms, \
             {:.0} µs each, median of 3 ({} 400 ms)",
            millis(at),
            micros(at) / 2600.0,
            verdict(at <= Duration::from_millis(400)),
        );
    }
}

/// Lists the directory `dir` whole by cookie, with attributes, in pages of `page` entries:
/// the time of each page.
async fn list_in_pages(vfs: &MemVfs, dir: u64, page: usize) -> Vec<Duration> {
    let mut times = Vec::new();
    let mut after = 0;
    loop {
        let start = Instant::now();
        let mut count = 0;
        let mut last = after;
        let eof = vfs
            .list(dir, after, true, &mut |group| {
                if count > 0 && count + group.len() > page {
                    return false;
                }
                count += group.len();
                last = group[0].next;
                true
            })
            .await
            .unwrap();
        times.push(start.elapsed());
        after = last;
        if eof {
            return times;
        }
    }
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn a_listing_by_cookie_in_pages_of_a_hundred_entries() {
    const PAGE: usize = 100;
    for files in [5_000, 100_000] {
        let (source, base) = wide_base(1, files);
        let options = Options {
            lookups: Lookups::Uncounted,
            ..Options::default()
        };
        let place = Place::new("speed-list", source, base, options);
        runtime().block_on(async {
            let vfs = place.open().await;
            // The base's one directory.
            let name = format!("d{:03}", 0);
            let dir = vfs.lookup(ROOT, name.as_bytes()).await.unwrap().attr.ino;
            let mut wholes = Vec::new();
            let mut pages = Vec::new();
            for _ in 0..3 {
                let times = list_in_pages(&vfs, dir, PAGE).await;
                wholes.push(times.iter().sum());
                pages.extend(times);
            }
            // The same directory through a handle, as FUSE lists it.
            let mut handles = Vec::new();
            for _ in 0..3 {
                let start = Instant::now();
                let fh = vfs.opendir(dir).await.unwrap();
                let mut offset = 0;
                loop {
                    let mut count = 0;
                    vfs.readdir(dir, fh, offset, true, &mut |entry| {
                        offset = entry.next;
                        count += 1;
                        count < PAGE
                    })
                    .await
                    .unwrap();
                    if count == 0 {
                        break;
                    }
                }
                vfs.releasedir(dir, fh).await.unwrap();
                handles.push(start.elapsed());
            }
            println!(
                "a listing by cookie of {files} entries, with attributes, in pages of {PAGE}: \
                 {:.1} ms whole, {:.0} µs a page, medians of 3; through a handle: {:.1} ms",
                millis(median(wholes)),
                micros(median(pages)),
                millis(median(handles)),
            );
        });
        place.remove();
    }
}
