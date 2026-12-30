//! The status in the simulation: every scenario, then what only a simulated disk can show
//! at will: coarse times, power cuts, files that never hold still, faults, odd names.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::scenarios;
use crate::support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use urd_env::sim::{DiskFaults, SimBuilder, SimEnv};
use urd_env::{Env, File, Fs, OpenOptions};
use urd_types::frame::MAX_PAYLOAD_LEN;
use urd_types::path::PathError;
use urd_wc::{Bug, ExcludeNothing, MemBase, Options, ProblemKind, StatCache, Status};

use support::{
    HOST, Machine, Wc, added, base, file, in_sim, modified, oracle, p, removed, sim_wc, sync_tree,
};

macro_rules! in_the_simulation {
    ($($scenario:ident),* $(,)?) => {
        $(
            #[test]
            fn $scenario() {
                in_sim(SimBuilder::new(1), |env| async move {
                    scenarios::$scenario(&sim_wc(env)).await;
                });
            }
        )*
    };
}

in_the_simulation!(
    changes_against_the_base,
    files_where_directories_were,
    empty_directories_are_nothing,
    the_filter_is_asked_only_about_what_the_base_lacks,
    the_administrative_directory_is_left_out,
    links_are_their_targets,
    without_links_a_file_where_the_base_has_a_link_is_the_link,
    the_executable_bit,
    a_file_gone_during_the_scan_is_absent,
    a_file_whose_directory_became_a_file_during_the_scan_is_absent,
    the_cache_saves_reading_once_settled,
    reading_for_a_commit_checks_the_content,
    a_missing_root_fails,
    a_deeper_ignore_file_decides_first,
    a_directory_left_out_is_not_entered,
    a_base_directory_left_out_keeps_only_the_base_s_files,
    an_ignore_file_takes_effect_at_once,
    an_ignore_file_left_out_still_applies,
    a_link_or_a_directory_named_as_the_ignore_file_applies_nothing,
    an_ignore_file_that_cannot_be_applied_is_a_problem,
    a_file_that_becomes_a_directory_is_judged_again,
    ignore_files_can_be_named_or_turned_off,
    the_filter_and_the_ignore_files_both_apply,
    git_rules_decide_in_git_s_order,
    without_git_s_rules_git_s_files_are_files,
    a_nested_repository_is_not_entered,
    a_link_named_as_the_administrative_directory_makes_a_repository,
    with_git_s_rules_a_git_checkout_inside_is_a_repository,
);

#[test]
fn without_an_executable_bit_the_kind_comes_from_the_base() {
    in_sim(SimBuilder::new(1).executable_bit(false), |env| async move {
        let wc = sim_wc(env);
        assert!(!wc.has_executable_bit());
        scenarios::the_executable_bit(&wc).await;
        scenarios::reading_for_a_commit_checks_the_content(&wc).await;
    });
}

#[test]
fn without_links_or_an_executable_bit_a_file_where_the_base_has_a_link_is_the_link() {
    in_sim(SimBuilder::new(1).executable_bit(false), |env| async move {
        let wc = sim_wc(env);
        scenarios::without_links_a_file_where_the_base_has_a_link_is_the_link(&wc).await;
    });
}

#[test]
fn the_cache_works_on_a_disk_with_one_second_times() {
    let builder = SimBuilder::new(1).mtime_granularity(Duration::from_secs(1));
    in_sim(builder, |env| async move {
        scenarios::the_cache_saves_reading_once_settled(&sim_wc(env)).await;
    });
}

/// A working copy at `/wc`, made in the machine's process, with `options`.
fn machine_wc(env: SimEnv, options: &Options) -> Wc<SimEnv> {
    let mut wc = sim_wc(env);
    wc.options = options.clone();
    wc
}

/// The truth about `/wc`, from the oracle, in one piece of blocking work.
async fn truth(env: &SimEnv, old: &MemBase) -> Vec<urd_wc::Change> {
    let (fs, old) = (env.fs().clone(), old.clone());
    env.blocking(move || {
        let truth = oracle::truth(&fs, Path::new("/wc"), &old, &ExcludeNothing, ".urd").unwrap();
        oracle::changes(&old, &truth)
    })
    .await
}

/// Changes `f` twice within one second of a disk with one-second times, with a status in
/// between, then asks again long after: what the second status says, with `bug`.
fn twice_in_one_second(bug: Bug) -> Status {
    let builder = SimBuilder::new(1).mtime_granularity(Duration::from_secs(1));
    let mut machine = Machine::new(builder);
    let options = Options::default().with_bug(bug);
    machine.run(move |env| async move {
        let wc = machine_wc(env, &options);
        let old = base(&[("f", file(b"aaaa"))]);
        tokio::time::sleep(Duration::from_millis(100)).await;
        wc.write("f", b"aaaa");
        let mut cache = StatCache::new();
        let first = wc.status(&old, &ExcludeNothing, &mut cache).await;
        assert_eq!(first.changes, []);
        tokio::time::sleep(Duration::from_millis(300)).await;
        wc.overwrite("f", b"bbbb");
        let found = wc.env.fs().metadata(&wc.at("f")).unwrap();
        assert_eq!(found.modified, support::epoch(), "both writes in second 0");
        tokio::time::sleep(Duration::from_secs(200)).await;
        wc.status(&old, &ExcludeNothing, &mut cache).await
    })
}

#[test]
fn a_file_changed_twice_in_one_tick_of_the_clock_is_seen() {
    let status = twice_in_one_second(Bug::None);
    assert_eq!(
        status.changes,
        [modified("f", file(b"aaaa"), file(b"bbbb"))]
    );
    // The rule of trust is what sees it.
    let broken = twice_in_one_second(Bug::TrustUnsettled);
    assert_eq!(broken.changes, []);
}

/// Writes `x` and `y`, of one size, in one second; once both are settled and trusted,
/// renames `y` over `x`: what the next status says, on a disk that gives files `ids` or
/// none, with `bug`.
fn renamed_over(ids: bool, bug: Bug) -> Status {
    let builder = SimBuilder::new(1)
        .mtime_granularity(Duration::from_secs(1))
        .file_ids(ids);
    let mut machine = Machine::new(builder);
    let options = Options::default().with_bug(bug);
    machine.run(move |env| async move {
        let wc = machine_wc(env, &options);
        let old = base(&[("d/x", file(b"xxxx")), ("d/y", file(b"yyyy"))]);
        wc.write("d/x", b"xxxx");
        wc.write("d/y", b"yyyy");
        let mut cache = StatCache::new();
        wc.settle().await;
        wc.status(&old, &ExcludeNothing, &mut cache).await;
        let trusted = wc.status(&old, &ExcludeNothing, &mut cache).await;
        assert_eq!((trusted.stats.read, trusted.stats.trusted), (0, 2));
        wc.rename("d/y", "d/x");
        wc.status(&old, &ExcludeNothing, &mut cache).await
    })
}

#[test]
fn a_file_renamed_over_another_of_the_same_size_and_time_is_seen() {
    let right = [
        modified("d/x", file(b"xxxx"), file(b"yyyy")),
        removed("d/y", file(b"yyyy")),
    ];
    let wrong = [removed("d/y", file(b"yyyy"))];
    for ids in [true, false] {
        assert_eq!(renamed_over(ids, Bug::None).changes, right, "ids {ids}");
    }
    // With ids, the id sees it, whatever the directory's time.
    assert_eq!(renamed_over(true, Bug::IgnoreDirectoryTime).changes, right);
    assert_eq!(renamed_over(true, Bug::IgnoreFileId).changes, wrong);
    // Without, the directory's time does.
    assert_eq!(renamed_over(false, Bug::IgnoreDirectoryTime).changes, wrong);
}

/// The files read by each of `statuses` statuses in a row, 10 seconds apart, in a
/// directory of `files` settled files where an editor saves one of them before each: it
/// writes the new content beside it, and renames it over the old. On a disk that gives
/// files `ids`, or none.
fn reads_while_a_directory_changes(files: usize, statuses: usize, ids: bool) -> Vec<u64> {
    let builder = SimBuilder::new(1)
        .mtime_granularity(Duration::from_secs(1))
        .file_ids(ids);
    let mut machine = Machine::with_tick(builder, Duration::from_secs(1));
    machine.run(move |env| async move {
        let wc = machine_wc(env, &Options::default());
        let names: Vec<String> = (0..files).map(|n| format!("d/f{n}")).collect();
        let all: Vec<(&str, urd_wc::FileState)> = names
            .iter()
            .map(|name| (name.as_str(), file(name.as_bytes())))
            .collect();
        let old = base(&all);
        wc.mkdir("d");
        let fs = wc.env.fs().clone();
        let at: Vec<_> = names.iter().map(|name| wc.at(name)).collect();
        wc.env
            .blocking(move || {
                for (path, sys) in names.iter().zip(&at) {
                    support::write_file(&fs, sys, path.as_bytes()).unwrap();
                }
                // On the disk, as files written long ago are.
                sync_tree(&fs, Path::new("/")).unwrap();
            })
            .await;
        wc.settle().await;
        let mut cache = StatCache::new();
        let first = wc.status(&old, &ExcludeNothing, &mut cache).await;
        assert_eq!((first.stats.read, first.changes.len()), (files as u64, 0));
        let mut read = Vec::new();
        for n in 0..statuses {
            tokio::time::sleep(Duration::from_secs(10)).await;
            wc.write("d/f0.new", format!("save {n}").as_bytes());
            wc.rename("d/f0.new", "d/f0");
            let status = wc.status(&old, &ExcludeNothing, &mut cache).await;
            assert_eq!(status.changes.len(), 1);
            read.push(status.stats.read);
        }
        read
    })
}

#[test]
fn with_ids_a_change_in_a_directory_makes_only_that_file_read() {
    let with = reads_while_a_directory_changes(100, 20, true);
    assert_eq!(with, [1; 20]);
    // Without, the directory's time makes every file of it read again, at each status.
    let without = reads_while_a_directory_changes(100, 20, false);
    assert_eq!(without, [100; 20]);
}

/// The measure of what ids save, on a directory of 10,000 files, or as many as
/// `URD_WC_FILES` says.
#[test]
#[ignore = "a measure: run it in release with --ignored --nocapture"]
fn what_ids_save_in_a_directory_of_ten_thousand_files() {
    let files = std::env::var("URD_WC_FILES").map_or(10_000, |files| files.parse().unwrap());
    for ids in [true, false] {
        let read = reads_while_a_directory_changes(files, 20, ids);
        let total: u64 = read.iter().sum();
        println!("{files} files, ids {ids}: {total} read by 20 statuses: {read:?}");
    }
}

/// What a power cut did to `f` on one seed, and whether the status after it was right.
struct AfterACut {
    /// The cut left `f` with the time it had when the cache read it, and other bytes.
    same_time_other_bytes: bool,
    right: bool,
}

/// On a disk with one-second times: `f` is durable, then overwritten with as many bytes,
/// read by a status into the cache, and the power is cut before anything syncs it.
fn power_cut(seed: u64, bug: Bug) -> AfterACut {
    let builder = SimBuilder::new(seed).mtime_granularity(Duration::from_secs(1));
    let mut machine = Machine::new(builder);
    let options = Options::default().with_bug(bug);
    let old = base(&[("f", file(b"old content"))]);
    let (opts, base_now) = (options.clone(), old.clone());
    let (cache, recorded) = machine.run(move |env| async move {
        let wc = machine_wc(env, &opts);
        wc.write("f", b"old content");
        sync_tree(wc.env.fs(), Path::new("/")).unwrap();
        tokio::time::sleep(Duration::from_secs(10)).await;
        wc.overwrite("f", b"new content");
        let recorded = wc.env.fs().metadata(&wc.at("f")).unwrap().modified;
        let mut cache = StatCache::new();
        let status = wc.status(&base_now, &ExcludeNothing, &mut cache).await;
        assert_eq!(
            status.changes,
            [modified("f", file(b"old content"), file(b"new content"))]
        );
        (cache, recorded)
    });
    machine.crash();
    machine.run(move |env| async move {
        let wc = machine_wc(env, &options);
        let now = wc.env.fs().metadata(&wc.at("f")).unwrap();
        let bytes = machine_read(&wc.env, "/wc/f");
        let mut cache = cache;
        tokio::time::sleep(Duration::from_secs(5)).await;
        let status = wc.status(&old, &ExcludeNothing, &mut cache).await;
        AfterACut {
            same_time_other_bytes: now.modified == recorded
                && now.len == 11
                && bytes != b"new content",
            right: status.changes == truth(&wc.env, &old).await,
        }
    })
}

fn machine_read(env: &SimEnv, path: &str) -> Vec<u8> {
    let file = env
        .fs()
        .open(Path::new(path), &OpenOptions::read_only())
        .unwrap();
    let mut bytes = vec![0; usize::try_from(file.len().unwrap()).unwrap()];
    file.read_exact_at(&mut bytes, 0).unwrap();
    bytes
}

#[test]
fn after_a_power_cut_a_file_with_its_recorded_size_and_time_and_other_bytes_is_seen() {
    let mut dangerous = 0;
    for seed in 0..32 {
        let after = power_cut(seed, Bug::None);
        assert!(after.right, "seed {seed}");
        dangerous += usize::from(after.same_time_other_bytes);
        // Two rules see it, each alone: the boot changed, and the entry had not settled.
        for bug in [Bug::TrustUnsettled, Bug::TrustOtherBoot] {
            assert!(power_cut(seed, bug).right, "seed {seed}, {bug:?}");
        }
    }
    assert!(dangerous > 0, "no seed made the dangerous case");
    println!("{dangerous} of 32 seeds kept the size and time with other bytes");
}

/// What a power cut did to `f` on one seed, when it came after the cache had settled.
struct AfterALateCut {
    /// The cut kept bytes written after the entry was recorded, under the recorded time.
    new_bytes_old_time: bool,
    /// Whether the status after the cut was right.
    right: bool,
    /// The files it read.
    read: u64,
    /// Whether it was right with entries of another boot trusted.
    right_across_boots: bool,
}

/// On a disk with one-second times: `f` is durable and settled in the cache, then
/// overwritten with as many bytes, and the power is cut before anything syncs it.
fn late_power_cut(seed: u64) -> AfterALateCut {
    // Steps of a second: the minutes of settling cost little.
    let builder = SimBuilder::new(seed).mtime_granularity(Duration::from_secs(1));
    let mut machine = Machine::with_tick(builder, Duration::from_secs(1));
    let old = base(&[("f", file(b"old content"))]);
    let base_now = old.clone();
    let (cache, recorded) = machine.run(move |env| async move {
        let wc = machine_wc(env, &Options::default());
        wc.write("f", b"old content");
        sync_tree(wc.env.fs(), Path::new("/")).unwrap();
        let recorded = wc.env.fs().metadata(&wc.at("f")).unwrap().modified;
        tokio::time::sleep(Options::DEFAULT_SETTLE + Duration::from_secs(1)).await;
        let mut cache = StatCache::new();
        wc.status(&base_now, &ExcludeNothing, &mut cache).await;
        let status = wc.status(&base_now, &ExcludeNothing, &mut cache).await;
        assert_eq!((status.stats.read, status.stats.trusted), (0, 1));
        wc.overwrite("f", b"new content");
        (cache, recorded)
    });
    machine.crash();
    machine.run(move |env| async move {
        let now = env.fs().metadata(Path::new("/wc/f")).unwrap();
        let bytes = machine_read(&env, "/wc/f");
        let truth = truth(&env, &old).await;
        let wc = machine_wc(env.clone(), &Options::default());
        let status = wc.status(&old, &ExcludeNothing, &mut cache.clone()).await;
        let broken = Options::default().with_bug(Bug::TrustOtherBoot);
        let wc = machine_wc(env, &broken);
        let across = wc.status(&old, &ExcludeNothing, &mut cache.clone()).await;
        AfterALateCut {
            new_bytes_old_time: now.modified == recorded
                && now.len == 11
                && bytes != b"old content",
            right: status.changes == truth,
            read: status.stats.read,
            right_across_boots: across.changes == truth,
        }
    })
}

#[test]
fn after_a_power_cut_new_bytes_under_the_recorded_time_are_seen() {
    let mut dangerous = 0;
    for seed in 0..32 {
        let after = late_power_cut(seed);
        assert!(after.right, "seed {seed}");
        assert_eq!(after.read, 1, "seed {seed}");
        if after.new_bytes_old_time {
            dangerous += 1;
            // Only the boot sees it: the entry vouches for the old bytes otherwise.
            assert!(!after.right_across_boots, "seed {seed}");
        }
    }
    assert!(dangerous > 0, "no seed made the dangerous case");
    println!("{dangerous} of 32 seeds kept new bytes under the recorded time");
}

/// `f`, settled and trusted, then a status after the machine's process starts again
/// without a power cut (`crash`: false), or after a power cut: the files it read, and
/// whether it was right. On a machine that tells its boot if `boots`.
fn after_a_restart(crash: bool, boots: bool) -> (u64, bool) {
    let builder = SimBuilder::new(1)
        .mtime_granularity(Duration::from_secs(1))
        .boot_ids(boots);
    let mut machine = Machine::with_tick(builder, Duration::from_secs(1));
    let old = base(&[("f", file(b"content"))]);
    let base_now = old.clone();
    let cache = machine.run(move |env| async move {
        let wc = machine_wc(env, &Options::default());
        wc.write("f", b"content");
        sync_tree(wc.env.fs(), Path::new("/")).unwrap();
        wc.settle().await;
        let mut cache = StatCache::new();
        wc.status(&base_now, &ExcludeNothing, &mut cache).await;
        let status = wc.status(&base_now, &ExcludeNothing, &mut cache).await;
        let trusted = u64::from(boots);
        assert_eq!(
            (status.stats.read, status.stats.trusted),
            (1 - trusted, trusted)
        );
        assert_eq!(cache.boot(), wc.env.boot().ok());
        assert_eq!(cache.boot().is_some(), boots);
        cache
    });
    if crash {
        machine.crash();
    } else {
        machine.sim.restart(HOST).unwrap();
    }
    machine.run(move |env| async move {
        let wc = machine_wc(env, &Options::default());
        let mut cache = cache;
        let status = wc.status(&old, &ExcludeNothing, &mut cache).await;
        assert_eq!(cache.boot(), wc.env.boot().ok());
        (
            status.stats.read,
            status.changes == truth(&wc.env, &old).await,
        )
    })
}

#[test]
fn the_cache_vouches_across_a_restart_and_never_across_a_power_cut() {
    assert_eq!(after_a_restart(false, true), (0, true));
    assert_eq!(after_a_restart(true, true), (1, true));
}

#[test]
fn a_system_that_cannot_tell_its_boot_never_trusts_its_cache() {
    assert_eq!(after_a_restart(false, false), (1, true));
    assert_eq!(after_a_restart(true, false), (1, true));
}

/// Appends a byte to `/wc/f` every millisecond, outside blocking work so that it takes no
/// simulated time, until `stop`.
async fn keep_writing(env: SimEnv, stop: Arc<AtomicBool>) {
    let file = env
        .fs()
        .open(Path::new("/wc/f"), &OpenOptions::read_write())
        .unwrap();
    while !stop.load(Ordering::Relaxed) {
        let len = file.len().unwrap();
        file.write_all_at(b"+", len).unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// A disk whose operations take `millis` each, syncs included.
fn slow_disk(millis: u64) -> DiskFaults {
    let latency = Duration::from_millis(millis);
    DiskFaults {
        min_latency: latency,
        max_latency: latency,
        min_sync_latency: latency,
        max_sync_latency: latency,
        ..DiskFaults::default()
    }
}

#[test]
fn a_file_that_never_holds_still_is_busy() {
    let mut machine = Machine::new(SimBuilder::new(1));
    machine.set_faults(slow_disk(5));
    machine.run(|env| async move {
        let wc = sim_wc(env);
        wc.write("f", b"start");
        wc.write("g", b"calm");
        let stop = Arc::new(AtomicBool::new(false));
        let writer = tokio::spawn(keep_writing(wc.env.clone(), stop.clone()));
        let old = base(&[("f", file(b"start"))]);
        let status = wc
            .status(&old, &ExcludeNothing, &mut StatCache::new())
            .await;
        assert_eq!(status.changes, [added("g", file(b"calm"))]);
        assert_eq!(status.problems.len(), 1);
        assert_eq!(status.problems[0].path(), Some(p("f")));
        assert_eq!(status.problems[0].kind, ProblemKind::Busy);
        stop.store(true, Ordering::Relaxed);
        writer.await.unwrap();
        let status = wc
            .status(&old, &ExcludeNothing, &mut StatCache::new())
            .await;
        assert_eq!(status.problems, []);
        assert_eq!(status.changes.len(), 2);
    });
}

#[test]
fn a_file_that_moves_while_it_is_read_is_read_again() {
    let mut machine = Machine::new(SimBuilder::new(1));
    machine.set_faults(slow_disk(10));
    machine.run(|env| async move {
        let wc = sim_wc(env);
        wc.write("f", b"before");
        let fs = wc.env.fs().clone();
        // The listing takes three operations, the first half of the reading four: this
        // lands between the two halves.
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let file = fs
                .open(Path::new("/wc/f"), &OpenOptions::read_write())
                .unwrap();
            file.write_all_at(b"after!!", 0).unwrap();
        });
        let status = wc
            .status(&base(&[]), &ExcludeNothing, &mut StatCache::new())
            .await;
        writer.await.unwrap();
        assert_eq!(status.changes, [added("f", file(b"after!!"))]);
        assert_eq!((status.stats.read, status.stats.retries), (1, 1));
    });
}

#[test]
fn a_file_replaced_while_it_is_read_is_read_again() {
    let mut machine = Machine::new(SimBuilder::new(1));
    machine.set_faults(slow_disk(10));
    machine.run(|env| async move {
        let wc = sim_wc(env);
        wc.write("f", b"before");
        let fs = wc.env.fs().clone();
        let options = OpenOptions {
            truncate: true,
            ..OpenOptions::create()
        };
        fs.open(Path::new("/new"), &options)
            .unwrap()
            .write_all_at(b"after!!", 0)
            .unwrap();
        // As above, this lands between the two halves of the reading. The file that was
        // opened does not change: only what is at the path does, which is another file.
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            fs.rename(Path::new("/new"), Path::new("/wc/f")).unwrap();
        });
        let status = wc
            .status(&base(&[]), &ExcludeNothing, &mut StatCache::new())
            .await;
        writer.await.unwrap();
        assert_eq!(status.changes, [added("f", file(b"after!!"))]);
        assert_eq!((status.stats.read, status.stats.retries), (1, 1));
    });
}

#[test]
fn a_failure_to_list_or_read_fails_the_whole_status() {
    let mut machine = Machine::new(SimBuilder::new(7));
    let old = base(&[("a", file(b"a")), ("d/b", file(b"b")), ("d/c", file(b"c"))]);
    let prepared = old.clone();
    machine.run(move |env| async move {
        let wc = sim_wc(env);
        for (path, bytes) in [("a", b"a"), ("d/b", b"B"), ("d/c", b"c")] {
            wc.write(path, bytes);
        }
        let status = wc
            .status(&prepared, &ExcludeNothing, &mut StatCache::new())
            .await;
        assert_eq!(status.changes, [modified("d/b", file(b"b"), file(b"B"))]);
    });
    machine.set_faults(DiskFaults {
        read_error: 0.1,
        ..DiskFaults::default()
    });
    let (failed, right) = machine.run(move |env| async move {
        let wc = sim_wc(env);
        let expected = [modified("d/b", file(b"b"), file(b"B"))];
        let (mut failed, mut right) = (0, 0);
        for _ in 0..50 {
            match wc
                .try_status(&old, &ExcludeNothing, &mut StatCache::new())
                .await
            {
                Ok(status) => {
                    assert_eq!(status.changes, expected);
                    right += 1;
                }
                Err(urd_wc::StatusError::Io { .. }) => failed += 1,
                Err(other) => panic!("{other}"),
            }
        }
        (failed, right)
    });
    assert!(failed > 0 && right > 0, "{failed} failed, {right} right");
}

#[cfg(unix)]
#[test]
fn names_and_targets_that_are_not_utf8_are_problems() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    in_sim(SimBuilder::new(1), |env| async move {
        let wc = sim_wc(env);
        let fs = wc.env.fs();
        let odd = OsStr::from_bytes(b"caf\xe9");
        fs.open(&wc.at("d").join(odd), &OpenOptions::create())
            .map(drop)
            .or_else(|_| {
                wc.mkdir("d");
                fs.open(&wc.at("d").join(odd), &OpenOptions::create())
                    .map(drop)
            })
            .unwrap();
        fs.create_dir_all(&wc.root.join(odd).join("inner")).unwrap();
        wc.write("ok", b"fine");
        fs.symlink(Path::new(OsStr::from_bytes(b"\xff")), &wc.at("l"))
            .unwrap();
        let status = wc
            .status(&base(&[]), &ExcludeNothing, &mut StatCache::new())
            .await;
        assert_eq!(status.changes, [added("ok", file(b"fine"))]);
        let problems: Vec<_> = status
            .problems
            .iter()
            .map(|problem| (problem.dir.clone(), problem.name.clone(), problem.kind))
            .collect();
        assert_eq!(
            problems,
            [
                (None, odd.to_os_string(), ProblemKind::NotUtf8),
                (Some(p("d")), odd.to_os_string(), ProblemKind::NotUtf8),
                (None, "l".into(), ProblemKind::LinkTargetNotUtf8),
            ]
        );
    });
}

#[test]
fn names_a_repository_cannot_hold_are_problems() {
    in_sim(SimBuilder::new(1), |env| async move {
        let wc = sim_wc(env);
        let long = "n".repeat(300);
        wc.write(&long, b"long name");
        // Seventeen names of 250 bytes make a path longer than 4096 bytes.
        let deep: Vec<String> = (0..17).map(|i| format!("{i:0>250}")).collect();
        wc.write(&format!("{}/f", deep.join("/")), b"too deep");
        let status = wc
            .status(&base(&[]), &ExcludeNothing, &mut StatCache::new())
            .await;
        assert_eq!(status.changes, []);
        let kinds: Vec<_> = status.problems.iter().map(|problem| problem.kind).collect();
        assert!(
            matches!(
                kinds[..],
                [
                    ProblemKind::InvalidName(PathError::TooLong { .. }),
                    ProblemKind::InvalidName(PathError::NameTooLong { .. }),
                ]
            ),
            "{kinds:?}"
        );
        assert_eq!(
            status.problems[0]
                .dir
                .as_ref()
                .map(|dir| dir.components().count()),
            Some(16)
        );
        assert_eq!(status.problems[1].path(), None);
    });
}

#[test]
fn a_file_too_large_is_a_problem_and_is_not_read() {
    in_sim(SimBuilder::new(1), |env| async move {
        let wc = sim_wc(env);
        wc.write("big", b"");
        let size = u64::from(MAX_PAYLOAD_LEN) + 1;
        wc.env
            .fs()
            .open(&wc.at("big"), &OpenOptions::read_write())
            .unwrap()
            .set_len(size)
            .unwrap();
        let old = base(&[("big", file(b"small"))]);
        let status = wc
            .status(&old, &ExcludeNothing, &mut StatCache::new())
            .await;
        assert_eq!(status.changes, []);
        assert_eq!(status.problems.len(), 1);
        assert_eq!(status.problems[0].kind, ProblemKind::TooLarge { size });
        assert_eq!(status.stats.read, 0);
    });
}

#[test]
fn a_link_to_a_directory_is_never_entered() {
    let run = |bug| {
        let options = Options::default().with_bug(bug);
        let mut machine = Machine::new(SimBuilder::new(1));
        machine.run(move |env| async move {
            let wc = machine_wc(env, &options);
            wc.write("d/f", b"f");
            wc.link("d", "l");
            wc.status(&base(&[]), &ExcludeNothing, &mut StatCache::new())
                .await
                .changes
        })
    };
    assert_eq!(
        run(Bug::None),
        [added("d/f", file(b"f")), added("l", support::link("d"))]
    );
    assert_eq!(
        run(Bug::FollowDirLinks),
        [added("d/f", file(b"f")), added("l/f", file(b"f"))]
    );
}

#[test]
fn the_filter_is_never_asked_about_a_path_of_the_base() {
    let run = |bug| {
        let options = Options::default().with_bug(bug);
        let mut machine = Machine::new(SimBuilder::new(1));
        machine.run(move |env| async move {
            let wc = machine_wc(env, &options);
            wc.write("a.log", b"changed");
            let everything = |_: &urd_types::path::RepoPath, _: bool| true;
            let old = base(&[("a.log", file(b"tracked"))]);
            wc.status(&old, &everything, &mut StatCache::new())
                .await
                .changes
        })
    };
    assert_eq!(
        run(Bug::None),
        [modified("a.log", file(b"tracked"), file(b"changed"))]
    );
    assert_eq!(run(Bug::FilterBasePaths), []);
}

#[test]
fn the_status_and_its_cache_are_futures_that_can_be_spawned() {
    fn spawnable<T: Send>(_: &T) {}
    in_sim(SimBuilder::new(1), |env| async move {
        let wc = sim_wc(env);
        let mut cache = StatCache::new();
        let old = MemBase::new();
        let status = urd_wc::status(
            &wc.env,
            &wc.root,
            &old,
            &ExcludeNothing,
            &mut cache,
            &wc.options,
        );
        spawnable(&status);
        status.await.unwrap();
        let save = cache.save(&wc.env, Path::new("/wc/cache"));
        spawnable(&save);
        save.await.unwrap();
        let load = StatCache::load(&wc.env, Path::new("/wc/cache"));
        spawnable(&load);
        assert_eq!(load.await.unwrap(), cache);
    });
    let _ = HOST;
}

/// How many times the trace so far opened the file at `path`, written as the trace writes
/// it: the root of the working copy joined with the names, so with `\` on Windows.
fn opens(machine: &Machine, path: &Path) -> usize {
    let open = format!("open {} ", path.display());
    machine
        .sim
        .trace()
        .events()
        .iter()
        .filter(|event| event.detail.starts_with(&open))
        .count()
}

#[test]
fn an_ignore_file_is_read_once_per_status_and_never_trusted() {
    let mut machine = Machine::new(SimBuilder::new(1));
    let rules: &[u8] = b"*.log\n";
    let old = base(&[(".urdignore", file(rules)), ("a", file(b"a"))]);
    let prepared = old.clone();
    let mut cache = machine.run(move |env| async move {
        let wc = sim_wc(env);
        wc.write(".urdignore", rules);
        wc.write("a", b"a");
        wc.write("b.log", b"b");
        let mut cache = StatCache::new();
        wc.status(&prepared, &ExcludeNothing, &mut cache).await;
        wc.settle().await;
        wc.status(&prepared, &ExcludeNothing, &mut cache).await;
        cache
    });
    for _ in 0..3 {
        let before = opens(&machine, &Path::new("/wc").join(".urdignore"));
        let (old, warm) = (old.clone(), cache.clone());
        let (status, after) = machine.run(move |env| async move {
            let wc = sim_wc(env);
            let mut cache = warm;
            let status = wc.status(&old, &ExcludeNothing, &mut cache).await;
            (status, cache)
        });
        cache = after;
        assert_eq!(
            opens(&machine, &Path::new("/wc").join(".urdignore")) - before,
            1
        );
        assert_eq!(status.changes, []);
        // `a` is trusted; the ignore file never is.
        assert_eq!(
            (
                status.stats.read,
                status.stats.trusted,
                status.stats.ignore_files
            ),
            (1, 1, 1)
        );
        assert_eq!(status.stats.excluded, 1);
    }
}

/// Directories are listed at the same time, not one after the other: on a disk whose every
/// operation takes 1 ms, a status of 32 directories whose files the cache vouches for takes
/// far less simulated time than 32 listings in a row, of 4 operations each, after the
/// listing of the top.
#[test]
fn directories_are_listed_at_the_same_time() {
    let mut sim = SimBuilder::new(6)
        .epoch(support::epoch())
        .duration(Duration::from_hours(1))
        .tick(Duration::from_millis(1))
        .build();
    sim.client("c", |env| async move {
        let mut wc = sim_wc(env);
        wc.options = Options::default().with_settle(Duration::from_secs(1));
        for d in 0..32 {
            for f in 0..2 {
                wc.write(&format!("d{d:02}/f{f}"), format!("file {d} {f}").as_bytes());
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut cache = StatCache::new();
        let first = wc
            .status(&MemBase::new(), &ExcludeNothing, &mut cache)
            .await;
        assert_eq!(first.stats.read, 64);
        let start = tokio::time::Instant::now();
        let status = wc
            .status(&MemBase::new(), &ExcludeNothing, &mut cache)
            .await;
        let took = start.elapsed();
        assert_eq!((status.stats.trusted, status.stats.dirs), (64, 33));
        // The listing of the top alone is 34 operations: its own, its entries, and the
        // metadata of each of its 32 directories.
        assert!(took < Duration::from_millis(34 + 32 * 4 / 4), "{took:?}");
        Ok(())
    })
    .unwrap();
    let ms = Duration::from_millis(1);
    let slow = DiskFaults {
        min_latency: ms,
        max_latency: ms,
        min_sync_latency: ms,
        max_sync_latency: ms,
        ..DiskFaults::default()
    };
    sim.set_disk_faults("c", slow).unwrap();
    sim.run().unwrap();
}

/// Files that have not settled are read at the same time, not one after the other: on a
/// disk whose every operation takes 1 ms, a status that reads 64 new files takes far less
/// simulated time than 64 readings one after the other, of 6 operations each or more.
#[test]
fn files_not_settled_are_read_at_the_same_time() {
    let mut sim = SimBuilder::new(5)
        .epoch(support::epoch())
        .duration(Duration::from_hours(1))
        .tick(Duration::from_millis(1))
        .build();
    sim.client("c", |env| async move {
        let wc = sim_wc(env);
        for n in 0..64 {
            wc.write(&format!("d/f{n:02}"), format!("file {n}").as_bytes());
        }
        let start = tokio::time::Instant::now();
        let status = wc
            .status(&MemBase::new(), &ExcludeNothing, &mut StatCache::new())
            .await;
        let took = start.elapsed();
        assert_eq!((status.stats.read, status.changes.len()), (64, 64));
        assert!(took < Duration::from_millis(64 * 6 / 4), "{took:?}");
        Ok(())
    })
    .unwrap();
    let ms = Duration::from_millis(1);
    let slow = DiskFaults {
        min_latency: ms,
        max_latency: ms,
        min_sync_latency: ms,
        max_sync_latency: ms,
        ..DiskFaults::default()
    };
    sim.set_disk_faults("c", slow).unwrap();
    sim.run().unwrap();
}

/// A status holds at most its budget of bytes of files read and not yet judged: on a disk
/// whose every operation takes 1 ms, 16 new files of 600 bytes under a budget of 1,000 bytes
/// are read one at a time, far slower than under the default budget, which reads them all
/// at the same time.
#[test]
fn files_read_at_the_same_time_hold_at_most_the_budget_of_bytes() {
    let mut sim = SimBuilder::new(7)
        .epoch(support::epoch())
        .duration(Duration::from_hours(1))
        .tick(Duration::from_millis(1))
        .build();
    sim.client("c", |env| async move {
        let mut wc = sim_wc(env);
        for n in 0..16_u8 {
            wc.write(&format!("d/f{n:02}"), &[n; 600]);
        }
        let mut took = Vec::new();
        for budget in [Options::DEFAULT_READ_BUDGET, 1_000] {
            wc.options = Options::default().with_read_budget(budget);
            let start = tokio::time::Instant::now();
            let status = wc
                .status(&MemBase::new(), &ExcludeNothing, &mut StatCache::new())
                .await;
            took.push(start.elapsed());
            assert_eq!((status.stats.read, status.changes.len()), (16, 16));
        }
        // One at a time: 15 more readings in a row, of 3 operations each or more.
        assert!(
            took[1] >= took[0] + Duration::from_millis(15 * 3),
            "{took:?}"
        );
        Ok(())
    })
    .unwrap();
    let ms = Duration::from_millis(1);
    let slow = DiskFaults {
        min_latency: ms,
        max_latency: ms,
        min_sync_latency: ms,
        max_sync_latency: ms,
        ..DiskFaults::default()
    };
    sim.set_disk_faults("c", slow).unwrap();
    sim.run().unwrap();
}
