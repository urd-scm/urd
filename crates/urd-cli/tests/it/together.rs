//! Commands at once on one repository, in the simulation: a command that writes waits for
//! the lock of the others, up to its limit, and makes the others wait for it; commands that
//! only read run together, and the save of the stat cache never waits. The lock of the
//! stat cache is tried on a real disk too.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use support::{Ran, answered, identity, in_sim, init, line, no_vars, on_real, urd, write};
use urd_cli::Exit;
use urd_cli::git::IgnoreRules;
use urd_cli::repo::{self, LOCK_WAIT};
use urd_cli::repository::Location;
use urd_env::sim::{DiskFaults, SimBuilder, SimEnv};
use urd_env::{Env, Fs, LockKind, LockOf};
use urd_wc::StatCache;

/// A commit of `files` new files on a disk whose every operation takes `latency`, and a
/// status started while it runs: what each gave, and when each ended, from the start of the
/// commit.
fn commit_and_status(files: usize, latency: Duration) -> ((Ran, Duration), (Ran, Duration)) {
    let mut sim = SimBuilder::new(5)
        .duration(Duration::from_secs(3600))
        .build();
    let out = Rc::new(RefCell::new(None));
    let result = out.clone();
    sim.client("test", move |env: SimEnv| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        for n in 0..files {
            write(&env, &w.join(format!("f{n:03}")), format!("{n}").as_bytes()).await;
        }
        // The disk turns slow: the test sets it from the next step.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let start = tokio::time::Instant::now();
        let first = async {
            let ran = urd(&env, &w, &identity(), &["commit", "-m", "slow"]).await;
            (ran, start.elapsed())
        };
        let second = async {
            // Once the commit holds the lock.
            tokio::time::sleep(Duration::from_millis(500)).await;
            let ran = urd(&env, &w, &no_vars(), &["status", "--json"]).await;
            (ran, start.elapsed())
        };
        *result.borrow_mut() = Some(tokio::join!(first, second));
        Ok(())
    })
    .unwrap();
    sim.step().unwrap();
    let mut slowed = false;
    while !sim.step().unwrap() {
        if !slowed && sim.elapsed() > Duration::from_millis(1) {
            // Set once the files are written: the setup runs in the first steps, on a fast
            // disk, as nothing sleeps there.
            sim.set_disk_faults(
                "test",
                DiskFaults {
                    min_latency: latency,
                    max_latency: latency,
                    min_sync_latency: latency,
                    max_sync_latency: latency,
                    ..DiskFaults::default()
                },
            )
            .unwrap();
            slowed = true;
        }
    }
    out.borrow_mut().take().unwrap()
}

#[test]
fn the_second_command_waits_for_the_first_and_succeeds() {
    let ((commit, committed), (status, answered)) =
        commit_and_status(10, Duration::from_millis(10));
    println!("the commit ended at {committed:?}, the status at {answered:?}");
    assert_eq!(commit.exit, Exit::Ok, "{commit:?}");
    assert_eq!(status.exit, Exit::Ok, "{status:?}");
    // The commit held the lock past the start of the status, 500 ms in, and let it go
    // within the wait of the status.
    assert!(committed > Duration::from_millis(500));
    assert!(committed < Duration::from_millis(500) + LOCK_WAIT);
    assert!(answered > committed);
    // The status saw the commit: no change.
    assert!(status.out.contains("\"changes\":[]"), "{status:?}");
}

#[test]
fn the_second_command_gives_up_after_the_wait() {
    let ((commit, committed), (status, answered)) =
        commit_and_status(10, Duration::from_millis(40));
    println!("the commit ended at {committed:?}, the status at {answered:?}");
    assert_eq!(commit.exit, Exit::Ok, "{commit:?}");
    assert!(committed > LOCK_WAIT + Duration::from_millis(500));
    // The status gave up after its wait, before the commit ended.
    assert!(answered >= Duration::from_millis(500) + LOCK_WAIT);
    assert!(answered < committed);
    let lock = Path::new("/w").join(".urd").join("store").join("lock");
    let message = format!(
        "the repository is in use: another command holds its lock, {}",
        lock.display()
    );
    let hint = "try again once the other command is done";
    let document = format!(
        "{{\"schema\":\"urd.error.v1\",\"code\":\"in-use\",\"exit\":4,\"message\":{},\
         \"hint\":\"{hint}\",\"details\":{{\"lock\":{}}}}}",
        serde_json::to_string(&message).unwrap(),
        support::json(&lock)
    );
    assert_eq!(
        status,
        support::failed_json(
            Exit::Retry,
            &document,
            &format!("urd: {message}\nhint: {hint}\n")
        )
    );
}

/// Makes a repository in `/w` whose working copy holds `files` files, settled: a status
/// then reads them all, and saves a stat cache that vouches for them.
async fn settled(env: &SimEnv, files: usize) -> PathBuf {
    let w = PathBuf::from("/w");
    init(env, &w).await;
    for n in 0..files {
        let path = w.join(format!("d{}", n % 4)).join(format!("f{n:02}"));
        write(env, &path, format!("{n}").as_bytes()).await;
    }
    // Long enough for every file to settle.
    tokio::time::sleep(Duration::from_secs(300)).await;
    w
}

/// The lock of the stat cache of the working copy `top`, taken by the test itself, as
/// another command saving the cache would hold it.
async fn hold_cache_lock<E: Env>(env: &E, top: &Path) -> LockOf<E> {
    hold_cache_lock_as(env, top, LockKind::Exclusive).await
}

/// The lock of the stat cache of the working copy `top`, taken by the test itself as
/// `kind`.
async fn hold_cache_lock_as<E: Env>(env: &E, top: &Path, kind: LockKind) -> LockOf<E> {
    let location = Location::of_top(top.to_path_buf());
    let (fs, at) = (env.fs().clone(), repo::stat_cache_lock(&location));
    env.blocking(move || fs.try_lock(&at, kind))
        .await
        .unwrap()
        .unwrap()
}

/// Whether the stat cache of the working copy `top` was saved.
async fn cache_saved<E: Env>(env: &E, top: &Path) -> bool {
    let location = Location::of_top(top.to_path_buf());
    let (fs, at) = (env.fs().clone(), repo::stat_cache(&location));
    env.blocking(move || fs.metadata(&at)).await.is_ok()
}

#[test]
fn several_statuses_at_once_answer_the_same_and_leave_a_whole_cache() {
    let (ran, stats) = in_sim(|env| async move {
        let w = settled(&env, 20).await;
        let vars = no_vars();
        // Each on the heap: a command's future is large.
        let status = || Box::pin(urd(&env, &w, &vars, &["status", "--json"]));
        let ran = tokio::join!(status(), status(), status(), status());
        // The cache they left vouches for every file.
        let location = Location::of_top(w.clone());
        let cache = StatCache::load(&env, &repo::stat_cache(&location))
            .await
            .unwrap();
        assert_eq!(cache.len(), 20);
        let opened = repo::open_reading(&env, &location).await.unwrap();
        let mut warnings = Vec::new();
        let scanned = repo::scan(
            &env,
            &opened.engine,
            &location,
            &IgnoreRules::urd(),
            &mut warnings,
        )
        .await
        .unwrap();
        opened.local.close().await.unwrap();
        assert_eq!(warnings, Vec::<String>::new());
        (ran, scanned.status.stats)
    });
    let (first, second, third, fourth) = ran;
    assert_eq!(first.exit, Exit::Ok, "{first:?}");
    // No warning: a status that found the cache's lock held left the save to the other.
    assert_eq!(first.err, "", "{first:?}");
    assert!(first.out.contains("\"changes\":[{"), "{first:?}");
    for other in [second, third, fourth] {
        assert_eq!(other, first);
    }
    assert_eq!((stats.read, stats.trusted), (0, 20));
}

#[test]
fn a_status_that_finds_the_cache_locked_neither_saves_it_nor_waits_for_it() {
    let (held, free) = in_sim(|env| async move {
        let w = settled(&env, 3).await;
        let vars = no_vars();
        let holder = hold_cache_lock(&env, &w).await;
        // Freed a minute later: a status that waited for it would take as long.
        let freeing = async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            drop(holder);
        };
        let status = async {
            let start = tokio::time::Instant::now();
            let ran = urd(&env, &w, &vars, &["status"]).await;
            (ran, start.elapsed(), cache_saved(&env, &w).await)
        };
        let (held, ()) = tokio::join!(status, freeing);
        // Once the lock is free, the same status saves the cache.
        let start = tokio::time::Instant::now();
        let ran = urd(&env, &w, &vars, &["status"]).await;
        let free = (ran, start.elapsed(), cache_saved(&env, &w).await);
        (held, free)
    });
    let text = line('A', &["d0", "f00"]) + &line('A', &["d1", "f01"]) + &line('A', &["d2", "f02"]);
    let ((ran, took, saved), (ran_free, took_free, saved_free)) = (held, free);
    assert_eq!(ran, answered(&text));
    assert!(!saved, "a status saved the cache without its lock");
    assert_eq!(ran_free, answered(&text));
    assert!(saved_free, "the cache was not saved once its lock was free");
    // It tried the lock once, and saved nothing: no longer than the status that saved.
    assert!(took <= took_free, "{took:?} against {took_free:?}");
}

#[test]
fn a_commit_that_finds_the_cache_locked_commits_and_leaves_the_cache() {
    let (ran, saved) = in_sim(|env| async move {
        let w = settled(&env, 3).await;
        let _holder = hold_cache_lock(&env, &w).await;
        let ran = urd(&env, &w, &identity(), &["commit", "-m", "three"]).await;
        (ran, cache_saved(&env, &w).await)
    });
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    assert_eq!(ran.err, "", "{ran:?}");
    assert!(!saved, "a commit saved the cache without its lock");
}

/// The lock of the stat cache on a real disk: a save that finds it held, even shared, saves
/// nothing and says nothing, as it takes it alone; once it is free, the save writes the
/// cache.
#[test]
fn a_save_of_the_cache_tries_its_lock_on_a_real_disk() {
    let (held, free, warnings) = on_real(|env, root| async move {
        let w = root.join("w");
        init(&env, &w).await;
        let location = Location::of_top(w.clone());
        let mut warnings = Vec::new();
        let mut held = Vec::new();
        for kind in [LockKind::Exclusive, LockKind::Shared] {
            let holder = hold_cache_lock_as(&env, &w, kind).await;
            repo::save_stat_cache(&env, &location, &StatCache::new(), &mut warnings).await;
            held.push((kind, cache_saved(&env, &w).await));
            drop(holder);
        }
        repo::save_stat_cache(&env, &location, &StatCache::new(), &mut warnings).await;
        (held, cache_saved(&env, &w).await, warnings)
    });
    assert_eq!(
        held,
        [(LockKind::Exclusive, false), (LockKind::Shared, false)],
        "the cache was saved without its lock"
    );
    assert!(free, "the cache was not saved once its lock was free");
    assert_eq!(warnings, Vec::<String>::new());
}
