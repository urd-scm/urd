//! The status in the simulation: every scenario, then what only a simulated disk can show
//! at will: coarse times, power cuts, files that never hold still, faults, odd names.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod scenarios;
mod support;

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
    the_executable_bit,
    a_file_gone_during_the_scan_is_absent,
    a_file_whose_directory_became_a_file_during_the_scan_is_absent,
    the_cache_saves_reading_once_settled,
    reading_for_a_commit_checks_the_content,
    a_missing_root_fails,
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
/// renames `y` over `x`: what the next status says, with `bug`.
fn renamed_over(bug: Bug) -> Status {
    let builder = SimBuilder::new(1).mtime_granularity(Duration::from_secs(1));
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
    let status = renamed_over(Bug::None);
    assert_eq!(
        status.changes,
        [
            modified("d/x", file(b"xxxx"), file(b"yyyy")),
            removed("d/y", file(b"yyyy")),
        ]
    );
    // Without the directory's time, the cache vouches for the old `x`.
    let broken = renamed_over(Bug::IgnoreDirectoryTime);
    assert_eq!(broken.changes, [removed("d/y", file(b"yyyy"))]);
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
    }
    assert!(dangerous > 0, "no seed made the dangerous case");
    println!("{dangerous} of 32 seeds kept the size and time with other bytes");
    let caught = (0..32).any(|seed| !power_cut(seed, Bug::TrustUnsettled).right);
    assert!(caught, "trusting unsettled entries went unseen");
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
