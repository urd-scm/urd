//! A file written just before is trusted at the next status once the file system's clock
//! had passed its time when it was read, and a sync made what was read durable: in the
//! simulation, on disks whose times are in steps of one and of two seconds. And where
//! either can't be had, the file waits to settle, as before.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use urd_env::sim::{DiskFaults, SimBuilder, SimEnv};
use urd_env::{Env, Fs};
use urd_wc::{Bug, ExcludeNothing, MemBase, Options, StatCache, Stats, Status};

use support::{Machine, Wc, added, base, file, modified, removed, sim_wc, with_real_wc};

/// The clock file of the statuses here, in the administrative directory.
const CLOCK: &str = "/wc/.urd/clock";

/// The steps of the file system's times that every test here tries.
const GRAINS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];

/// The files written in each test: two directories, and the root.
const FILES: [&str; 4] = ["a", "d/b", "d/c", "e/f"];

const fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// The options of a status that takes the file system's clock from [`CLOCK`], with `bug`.
fn clocked(bug: Bug) -> Options {
    Options::default()
        .with_clock_file(Path::new(CLOCK))
        .with_bug(bug)
}

/// The working copy at `/wc` of the machine, with its administrative directory, and the
/// statuses of `options`.
fn wc_with(env: SimEnv, options: Options) -> Wc<SimEnv> {
    let mut wc = sim_wc(env);
    wc.mkdir(".urd");
    wc.options = options;
    wc
}

/// A machine whose disk keeps times in steps of `grain`, and gives files ids or not.
fn machine(grain: Duration, ids: bool) -> Machine {
    Machine::new(SimBuilder::new(1).mtime_granularity(grain).file_ids(ids))
}

/// Every file of [`FILES`], added.
fn all_added() -> Vec<urd_wc::Change> {
    FILES
        .iter()
        .map(|path| added(path, file(path.as_bytes())))
        .collect()
}

/// `f` written, read by a status in the same tick of the file system's clock, and written
/// again with as many bytes in that tick: what the next status says, a tick later, with
/// `bug`, on a disk whose times are in steps of `grain`.
fn changed_in_the_tick_of_the_clock(grain: Duration, bug: Bug) -> (Status, Status) {
    let mut machine = machine(grain, true);
    let old = base(&[("f", file(b"aaaa"))]);
    let prepared = old.clone();
    let (first, cache) = machine.run(move |env| async move {
        let wc = wc_with(env, clocked(bug));
        tokio::time::sleep(ms(100)).await;
        wc.write("f", b"aaaa");
        let mut cache = StatCache::new();
        let first = wc.status(&prepared, &ExcludeNothing, &mut cache).await;
        (first, cache)
    });
    // The clock vouches for nothing it read: nothing to sync.
    let synced = disk_events(&machine, 0)
        .iter()
        .filter(|event| event.starts_with("sync_fs "))
        .count();
    if bug == Bug::None {
        assert_eq!(synced, 0, "{grain:?}: synced for nothing");
    }
    let second = machine.run(move |env| async move {
        let wc = wc_with(env, clocked(bug));
        tokio::time::sleep(ms(300)).await;
        wc.overwrite("f", b"bbbb");
        let found = wc.env.fs().metadata(&wc.at("f")).unwrap();
        assert_eq!(
            found.modified,
            support::epoch(),
            "both writes in the first tick"
        );
        let clock = wc.env.fs().metadata(Path::new(CLOCK)).unwrap();
        assert_eq!(clock.modified, support::epoch(), "and the clock too");
        tokio::time::sleep(grain).await;
        let mut cache = cache;
        wc.status(&old, &ExcludeNothing, &mut cache).await
    });
    (first, second)
}

#[test]
fn a_file_changed_again_in_the_tick_of_the_clock_is_seen() {
    for grain in GRAINS {
        let (first, second) = changed_in_the_tick_of_the_clock(grain, Bug::None);
        assert_eq!(first.changes, [], "{grain:?}");
        assert_eq!(
            second.changes,
            [modified("f", file(b"aaaa"), file(b"bbbb"))],
            "{grain:?}"
        );
        assert_eq!(second.stats.read, 1, "{grain:?}");
        // A time equal to the clock's may be the tick of a change after the reading.
        let (_, broken) = changed_in_the_tick_of_the_clock(grain, Bug::TrustClockTie);
        assert_eq!(broken.changes, [], "{grain:?}");
    }
}

/// What two statuses found, the first a tick after [`FILES`] were written, the second a
/// moment after it, both long before the files settle, with `options`; on a disk whose
/// times are in steps of `grain` and whose syncs of a whole file system are `sync_fs`,
/// and that fails every sync during the first status if `failing`.
fn two_statuses(grain: Duration, options: &Options, sync_fs: bool, failing: bool) -> [Status; 2] {
    let builder = SimBuilder::new(1).mtime_granularity(grain).sync_fs(sync_fs);
    let mut machine = Machine::new(builder);
    let prepared = options.clone();
    let mut cache = machine.run(move |env| async move {
        let wc = wc_with(env, prepared);
        for path in FILES {
            wc.write(path, path.as_bytes());
        }
        tokio::time::sleep(grain + ms(100)).await;
        StatCache::new()
    });
    let mut statuses = Vec::new();
    for status in 0..2 {
        machine.set_faults(DiskFaults {
            sync_error: if failing && status == 0 { 1.0 } else { 0.0 },
            ..DiskFaults::default()
        });
        let (options, warm) = (options.clone(), cache);
        let (found, after) = machine.run(move |env| async move {
            let wc = wc_with(env, options);
            let mut cache = warm;
            let found = wc
                .status(&MemBase::new(), &ExcludeNothing, &mut cache)
                .await;
            (found, cache)
        });
        assert_eq!(found.changes, all_added());
        cache = after;
        statuses.push(found);
    }
    statuses.try_into().unwrap()
}

/// What the statuses read and trusted.
fn counts(statuses: &[Status; 2]) -> [(u64, u64); 2] {
    statuses
        .each_ref()
        .map(|status| (status.stats.read, status.stats.trusted))
}

const N: u64 = FILES.len() as u64;

#[test]
fn a_file_read_once_the_clock_passed_it_is_trusted_at_the_next_status() {
    for grain in GRAINS {
        let found = two_statuses(grain, &clocked(Bug::None), true, false);
        assert_eq!(counts(&found), [(N, 0), (0, N)], "{grain:?}");
    }
}

#[test]
fn without_a_clock_file_a_file_waits_to_settle_as_before() {
    for grain in GRAINS {
        let found = two_statuses(grain, &Options::default(), true, false);
        assert_eq!(counts(&found), [(N, 0), (N, 0)], "{grain:?}");
    }
}

#[test]
fn where_a_file_system_cannot_be_synced_a_file_waits_to_settle() {
    for grain in GRAINS {
        let found = two_statuses(grain, &clocked(Bug::None), false, false);
        assert_eq!(counts(&found), [(N, 0), (N, 0)], "{grain:?}");
        // Marked as synced all the same, they would be trusted.
        let broken = two_statuses(grain, &clocked(Bug::TrustUnsynced), false, false);
        assert_eq!(counts(&broken), [(N, 0), (0, N)], "{grain:?}");
    }
}

#[test]
fn where_the_sync_fails_a_file_waits_to_settle_and_the_status_answers_all_the_same() {
    for grain in GRAINS {
        let found = two_statuses(grain, &clocked(Bug::None), true, true);
        assert_eq!(counts(&found), [(N, 0), (N, 0)], "{grain:?}");
        let broken = two_statuses(grain, &clocked(Bug::TrustUnsynced), true, true);
        assert_eq!(counts(&broken), [(N, 0), (0, N)], "{grain:?}");
    }
}

#[test]
fn where_the_clock_file_cannot_be_written_a_file_waits_to_settle() {
    let nowhere = Path::new("/wc/.urd/missing/clock");
    let a_directory = Path::new("/wc/.urd");
    for grain in GRAINS {
        for clock in [nowhere, a_directory] {
            let options = Options::default().with_clock_file(clock);
            let found = two_statuses(grain, &options, true, false);
            assert_eq!(counts(&found), [(N, 0), (N, 0)], "{grain:?} {clock:?}");
        }
    }
}

/// What two statuses read and trusted of `m/f`, on a file system of its own, and `g`, on the
/// clock's, both written a tick before the first, with `bug`.
fn another_file_system(grain: Duration, bug: Bug) -> [(u64, u64); 2] {
    let mut machine = machine(grain, true);
    machine.run(move |env| async move {
        let wc = wc_with(env, clocked(bug));
        wc.mkdir("m");
        wc.env.fs().mount(&wc.at("m")).unwrap();
        wc.write("m/f", b"f");
        wc.write("g", b"g");
        tokio::time::sleep(grain + ms(100)).await;
        let mut cache = StatCache::new();
        let mut found = Vec::new();
        for _ in 0..2 {
            let status = wc
                .status(&MemBase::new(), &ExcludeNothing, &mut cache)
                .await;
            assert_eq!(
                status.changes,
                [added("g", file(b"g")), added("m/f", file(b"f"))]
            );
            found.push((status.stats.read, status.stats.trusted));
        }
        found.try_into().unwrap()
    })
}

#[test]
fn a_file_on_another_file_system_than_the_clock_waits_to_settle() {
    for grain in GRAINS {
        assert_eq!(
            another_file_system(grain, Bug::None),
            [(2, 0), (1, 1)],
            "{grain:?}"
        );
        // Neither the clock nor the sync is its own.
        assert_eq!(
            another_file_system(grain, Bug::IgnoreFileSystem),
            [(2, 0), (0, 2)],
            "{grain:?}"
        );
    }
}

/// On a disk that gives no ids, with times in steps of `grain`: `d/x` and `d/y`, of one
/// size, read once the clock had passed them, then trusted; then `y` renamed over `x` in
/// the tick of the clock that vouched for them: what the statuses read and trusted, and
/// what the last one says, with `bug`.
fn renamed_in_the_tick_of_the_clock(grain: Duration, bug: Bug) -> ([(u64, u64); 3], Status) {
    let mut machine = machine(grain, false);
    machine.run(move |env| async move {
        let wc = wc_with(env, clocked(bug));
        let old = base(&[("d/x", file(b"xxxx")), ("d/y", file(b"yyyy"))]);
        wc.write("d/x", b"xxxx");
        wc.write("d/y", b"yyyy");
        tokio::time::sleep(grain + ms(100)).await;
        let mut cache = StatCache::new();
        let mut found = Vec::new();
        for _ in 0..2 {
            let status = wc.status(&old, &ExcludeNothing, &mut cache).await;
            assert_eq!(status.changes, []);
            found.push((status.stats.read, status.stats.trusted));
        }
        let clock = wc.env.fs().metadata(Path::new(CLOCK)).unwrap().modified;
        wc.rename("d/y", "d/x");
        let dir = wc.env.fs().metadata(&wc.at("d")).unwrap().modified;
        assert_eq!(dir, clock, "the rename in the tick of the clock");
        let last = wc.status(&old, &ExcludeNothing, &mut cache).await;
        found.push((last.stats.read, last.stats.trusted));
        (found.try_into().unwrap(), last)
    })
}

#[test]
fn where_files_have_no_ids_a_directory_changed_in_the_tick_of_the_clock_is_read() {
    for grain in GRAINS {
        let (found, last) = renamed_in_the_tick_of_the_clock(grain, Bug::None);
        // The directory's time before the clock's vouches for both, then not any more.
        assert_eq!(found, [(2, 0), (0, 2), (1, 0)], "{grain:?}");
        assert_eq!(
            last.changes,
            [
                modified("d/x", file(b"xxxx"), file(b"yyyy")),
                removed("d/y", file(b"yyyy")),
            ],
            "{grain:?}"
        );
        // The directory's time not compared with the clock's: the file renamed over `x`
        // has its size and its time, and passes for it.
        let (_, broken) = renamed_in_the_tick_of_the_clock(grain, Bug::IgnoreDirectoryClock);
        assert_eq!(broken.changes, [removed("d/y", file(b"yyyy"))], "{grain:?}");
    }
}

/// On a disk that gives no ids, with times in steps of `grain`: files that settled long
/// ago in `d`, then a file made and removed there, so that only the directory is young:
/// what three statuses read and trusted.
fn a_young_directory_of_settled_files(grain: Duration) -> [(u64, u64); 3] {
    let mut machine = machine(grain, false);
    machine.run(move |env| async move {
        let wc = wc_with(env, clocked(Bug::None));
        let old = base(&[("d/x", file(b"x")), ("d/y", file(b"y"))]);
        wc.write("d/x", b"x");
        wc.write("d/y", b"y");
        tokio::time::sleep(Options::DEFAULT_SETTLE + grain).await;
        let mut cache = StatCache::new();
        let first = wc.status(&old, &ExcludeNothing, &mut cache).await;
        wc.write("d/tmp", b"gone");
        wc.remove("d/tmp");
        tokio::time::sleep(grain + ms(100)).await;
        let mut found = vec![(first.stats.read, first.stats.trusted)];
        for _ in 0..2 {
            let status = wc.status(&old, &ExcludeNothing, &mut cache).await;
            assert_eq!(status.changes, []);
            found.push((status.stats.read, status.stats.trusted));
        }
        found.try_into().unwrap()
    })
}

#[test]
fn where_files_have_no_ids_a_young_directory_makes_its_files_read_once() {
    for grain in GRAINS {
        // Read for the directory's sake, with the clock; then trusted.
        assert_eq!(
            a_young_directory_of_settled_files(grain),
            [(2, 0), (2, 0), (0, 2)],
            "{grain:?}"
        );
    }
}

/// The disk events of the trace from `from` on, their paths written with `/`.
fn disk_events(machine: &Machine, from: usize) -> Vec<String> {
    machine.sim.trace().events()[from..]
        .iter()
        .map(|event| event.detail.replace('\\', "/"))
        .collect()
}

/// Where in `events` the first event that starts with `start` is.
fn first(events: &[String], start: &str) -> Option<usize> {
    events.iter().position(|event| event.starts_with(start))
}

/// Where in `events` the last event that starts with `start` is.
fn last(events: &[String], start: &str) -> Option<usize> {
    events.iter().rposition(|event| event.starts_with(start))
}

/// The events of three statuses, saving the cache after each: of files written a tick
/// before, then of the same files trusted, then of the same files long after they settled
/// with an empty cache; with `bug`.
fn traced(bug: Bug) -> [Vec<String>; 3] {
    let mut machine = machine(Duration::from_secs(1), true);
    machine.run(move |env| async move {
        let wc = wc_with(env, clocked(bug));
        for path in FILES {
            wc.write(path, path.as_bytes());
        }
        tokio::time::sleep(ms(1_100)).await;
    });
    let mut cache = StatCache::new();
    let mut events = Vec::new();
    for status in 0..3 {
        if status == 2 {
            machine.run(|_| tokio::time::sleep(Options::DEFAULT_SETTLE + ms(1_000)));
            cache = StatCache::new();
        }
        let from = machine.sim.trace().events().len();
        let warm = cache;
        cache = machine.run(move |env| async move {
            let wc = wc_with(env, clocked(bug));
            let mut cache = warm;
            wc.status(&MemBase::new(), &ExcludeNothing, &mut cache)
                .await;
            cache
                .save(&wc.env, Path::new("/wc/.urd/cache"))
                .await
                .unwrap();
            cache
        });
        events.push(disk_events(&machine, from));
    }
    events.try_into().unwrap()
}

/// Whether the status of `events` took the clock before reading the files it vouches for,
/// and synced after reading them and before the cache was saved.
fn in_order(events: &[String]) -> bool {
    // The working copy's files, not the clock's own.
    let files: Vec<String> = events
        .iter()
        .map(|event| event.replace("/wc/.urd/", "/admin/"))
        .collect();
    let clock = first(events, &format!("write {CLOCK}"));
    let metadata = first(&files, "file_metadata /wc/");
    let read = last(&files, "read /wc/");
    let sync = first(events, &format!("sync_fs {CLOCK}"));
    let save = first(events, "write /wc/.urd/cache.tmp");
    match (clock, metadata, read, sync, save) {
        (Some(clock), Some(metadata), Some(read), Some(sync), Some(save)) => {
            clock < metadata && read < sync && sync < save
        }
        found => panic!("an event is missing: {found:?}: {events:#?}"),
    }
}

/// How many events of `events` start with `start`.
fn count(events: &[String], start: &str) -> usize {
    events
        .iter()
        .filter(|event| event.starts_with(start))
        .count()
}

#[test]
fn the_clock_comes_before_what_it_vouches_for_and_the_sync_after_the_reads() {
    let [young, trusting, settled] = traced(Bug::None);
    assert!(in_order(&young), "{young:#?}");
    // Once each: the clock is one file, written before the first file younger than
    // `settle` is read, and the sync covers every file read.
    assert_eq!(count(&young, &format!("write {CLOCK}")), 1, "{young:#?}");
    assert_eq!(count(&young, "sync_fs "), 1, "{young:#?}");
    // A status that only trusts writes no clock and syncs nothing; nor does one that reads
    // only files that settled.
    assert_eq!(count(&trusting, "read /wc/"), 0, "{trusting:#?}");
    assert_eq!(count(&settled, "read /wc/"), FILES.len(), "{settled:#?}");
    for events in [&trusting, &settled] {
        assert_eq!(count(events, CLOCK), 0, "{events:#?}");
        assert_eq!(count(events, "sync_fs "), 0, "{events:#?}");
    }
    // The clock read after the files, or the sync before them, breaks the order.
    for bug in [Bug::ClockAfterReads, Bug::SyncBeforeReads] {
        let [young, ..] = traced(bug);
        assert!(!in_order(&young), "{bug:?}: {young:#?}");
    }
}

#[test]
fn a_status_of_settled_files_writes_no_clock() {
    let mut machine = machine(Duration::from_secs(1), true);
    machine.run(move |env| async move {
        let wc = wc_with(env, clocked(Bug::None));
        for path in FILES {
            wc.write(path, path.as_bytes());
        }
        tokio::time::sleep(Options::DEFAULT_SETTLE + ms(1_000)).await;
    });
    let start = machine.sim.trace().events().len();
    let status = machine.run(move |env| async move {
        let wc = wc_with(env, clocked(Bug::None));
        wc.status(&MemBase::new(), &ExcludeNothing, &mut StatCache::new())
            .await
    });
    assert_eq!(status.stats.read, N);
    let events = disk_events(&machine, start);
    assert_eq!(count(&events, &format!("open {CLOCK}")), 0, "{events:#?}");
    assert_eq!(count(&events, "sync_fs "), 0, "{events:#?}");
    let made = machine
        .sim
        .read_file(support::HOST, Path::new(CLOCK))
        .unwrap();
    assert_eq!(made, None, "no clock file was ever made");
}

/// Files that settled long ago, read by a status that also meets a file written in the tick
/// of the clock: the clock is taken, but it vouches for nothing. The settled files need no
/// clock to be trusted, and the young file's time is the clock's own, so nothing is synced.
#[test]
fn a_clock_taken_among_settled_files_syncs_nothing_when_it_vouches_for_nothing() {
    let mut machine = machine(Duration::from_secs(1), true);
    machine.run(move |env| async move {
        let wc = wc_with(env, clocked(Bug::None));
        for path in FILES {
            wc.write(path, path.as_bytes());
        }
        tokio::time::sleep(Options::DEFAULT_SETTLE + ms(1_000)).await;
    });
    let start = machine.sim.trace().events().len();
    let (status, young, clock) = machine.run(move |env| async move {
        let wc = wc_with(env, clocked(Bug::None));
        wc.write("g", b"g");
        let status = wc
            .status(&MemBase::new(), &ExcludeNothing, &mut StatCache::new())
            .await;
        let young = wc.env.fs().metadata(&wc.at("g")).unwrap().modified;
        let clock = wc.env.fs().metadata(Path::new(CLOCK)).unwrap().modified;
        (status, young, clock)
    });
    assert_eq!(young, clock, "the young file is in the tick of the clock");
    assert_eq!(status.stats.read, N + 1);
    let events = disk_events(&machine, start);
    assert_eq!(count(&events, &format!("write {CLOCK}")), 1, "{events:#?}");
    assert_eq!(count(&events, "sync_fs "), 0, "{events:#?}");
}

/// On the real disk: two statuses of files written a moment before, with the default
/// `settle`. Linux syncs a whole file system, so the second trusts them; the other systems
/// can't, so they wait to settle.
#[test]
fn on_the_real_disk_a_file_is_trusted_at_once_where_the_system_syncs_a_file_system() {
    with_real_wc(|mut wc| async move {
        wc.mkdir(".urd");
        let clock: PathBuf = wc.at(".urd").join("clock");
        wc.options = Options::default().with_clock_file(&clock);
        for path in FILES {
            wc.write(path, path.as_bytes());
        }
        // Long enough for the file system's clock to tick past the files' times.
        tokio::time::sleep(ms(50)).await;
        let mut cache = StatCache::new();
        let first: Stats = wc
            .status(&MemBase::new(), &ExcludeNothing, &mut cache)
            .await
            .stats;
        let second = wc
            .status(&MemBase::new(), &ExcludeNothing, &mut cache)
            .await;
        assert_eq!(second.changes, all_added());
        assert_eq!(first.read, N);
        let trusted = if cfg!(target_os = "linux") { N } else { 0 };
        assert_eq!(
            (second.stats.read, second.stats.trusted),
            (N - trusted, trusted)
        );
        let made = wc.env.fs().metadata(&clock).unwrap();
        assert_eq!(made.len, 1, "a clock file of one byte");
    });
}
