//! Specification of the simulated file locks: memory of the host, not of its disk. A crash,
//! a restart and an exit release them; they are traced, take time and fail as an `open`
//! that creates the file does.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::cell::{Cell, RefCell};
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use urd_env::sim::{DiskFaults, EventKind, Sim, SimEnv, SimLock};
use urd_env::{Env, Fs, LockKind, OpenOptions};

const LOCK: &str = "/lock";

/// [`Fs::try_lock`] of `path`, in blocking work.
async fn try_lock(env: &SimEnv, path: &str, kind: LockKind) -> io::Result<Option<SimLock>> {
    let (fs, path) = (env.fs().clone(), Path::new(path).to_path_buf());
    env.blocking(move || fs.try_lock(&path, kind)).await
}

/// A host `h` that, at each boot, tries the exclusive lock of [`LOCK`], holds it if it gets
/// it, and runs forever. Returns the simulation and whether each boot got the lock.
///
/// The lock file is made durable, so that a crash keeps it: the next boot then locks the
/// same file, and only the lock table decides.
fn locking_host() -> (Sim<'static>, Rc<RefCell<Vec<bool>>>) {
    let boots = Rc::new(RefCell::new(Vec::new()));
    let got = boots.clone();
    let mut sim = Sim::new(1);
    sim.host("h", move |env| {
        let got = got.clone();
        async move {
            let lock = try_lock(&env, LOCK, LockKind::Exclusive).await?;
            env.fs().sync_dir(Path::new("/"))?;
            got.borrow_mut().push(lock.is_some());
            std::future::pending::<()>().await;
            drop(lock);
            Ok(())
        }
    })
    .unwrap();
    sim.run_for(Duration::from_millis(10)).unwrap();
    (sim, boots)
}

#[test]
fn a_crash_releases_the_locks_of_the_host() {
    let (mut sim, boots) = locking_host();
    sim.crash("h").unwrap();
    sim.restart("h").unwrap();
    sim.run_for(Duration::from_millis(10)).unwrap();
    assert_eq!(*boots.borrow(), [true, true]);
}

#[test]
fn a_process_restart_releases_the_locks_of_the_host() {
    let (mut sim, boots) = locking_host();
    sim.restart("h").unwrap();
    sim.run_for(Duration::from_millis(10)).unwrap();
    sim.restart("h").unwrap();
    sim.run_for(Duration::from_millis(10)).unwrap();
    assert_eq!(*boots.borrow(), [true, true, true]);
}

#[test]
fn a_host_whose_software_returned_holds_no_lock() {
    // The software returns while a task it spawned holds a lock: the task never runs again,
    // and the process is gone, so its locks are too.
    let boots = Rc::new(Cell::new(0));
    let count = boots.clone();
    let mut sim = Sim::new(1);
    sim.host("h", move |env| {
        count.set(count.get() + 1);
        async move {
            let lock = try_lock(&env, LOCK, LockKind::Exclusive).await?;
            assert!(lock.is_some(), "the lock of a process that exited is held");
            tokio::spawn(async move {
                std::future::pending::<()>().await;
                drop(lock);
            });
            tokio::time::sleep(Duration::from_millis(2)).await;
            Ok(())
        }
    })
    .unwrap();
    sim.run_for(Duration::from_millis(10)).unwrap();
    assert!(!sim.is_running("h").unwrap());
    sim.restart("h").unwrap();
    sim.run_for(Duration::from_millis(10)).unwrap();
    assert_eq!(boots.get(), 2);

    // The trace says it went with the process, before the next boot.
    let lines: Vec<String> = sim
        .trace()
        .events()
        .iter()
        .map(ToString::to_string)
        .collect();
    let exit = lines.iter().position(|l| l.contains("exit ok")).unwrap();
    let released = lines
        .iter()
        .position(|l| l.contains("unlock /lock"))
        .unwrap();
    let boot = lines.iter().rposition(|l| l.contains("host boot")).unwrap();
    assert!(exit < released && released < boot, "{lines:#?}");
}

#[test]
fn a_lock_whose_file_a_crash_lost_is_free_for_the_next_boot() {
    // The lock file is new and its directory never synced: a crash may lose it. Either way,
    // the next boot gets the lock.
    let (mut lost, mut kept) = (0, 0);
    for seed in 0..20 {
        let boots = Rc::new(RefCell::new(Vec::new()));
        let seen = boots.clone();
        let mut sim = Sim::new(seed);
        sim.host("h", move |env| {
            let seen = seen.clone();
            async move {
                if seen.borrow().is_empty() {
                    env.fs().create_dir_all(Path::new("/d"))?;
                    env.fs().sync_dir(Path::new("/"))?;
                }
                let lock = try_lock(&env, "/d/lock", LockKind::Exclusive).await?;
                seen.borrow_mut().push(lock.is_some());
                std::future::pending::<()>().await;
                drop(lock);
                Ok(())
            }
        })
        .unwrap();
        sim.run_for(Duration::from_millis(10)).unwrap();
        sim.crash("h").unwrap();
        match sim.read_file("h", Path::new("/d/lock")).unwrap() {
            None => lost += 1,
            Some(content) => {
                assert!(content.is_empty(), "seed {seed}");
                kept += 1;
            }
        }
        sim.restart("h").unwrap();
        sim.run_for(Duration::from_millis(10)).unwrap();
        assert_eq!(*boots.borrow(), [true, true], "seed {seed}");
    }
    assert!(lost > 0 && kept > 0, "lost {lost}, kept {kept}");
    println!("the lock file lost by {lost} crashes, kept by {kept}");
}

#[test]
fn a_waiting_loop_gets_the_lock_when_its_holder_drops_it() {
    // A disk without latency, so that the loop's only wait is its sleep: one poll a
    // millisecond.
    const POLL: Duration = Duration::from_millis(1);
    let times = Rc::new(Cell::new([Duration::ZERO; 3]));
    let out = times.clone();
    let mut sim = Sim::new(1);
    sim.client("c", move |env| async move {
        let start = tokio::time::Instant::now();
        let lock = try_lock(&env, LOCK, LockKind::Exclusive).await?.unwrap();
        let holder = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(lock);
            start.elapsed()
        });
        let mut refused = Duration::ZERO;
        let got = loop {
            let at = start.elapsed();
            if let Some(lock) = try_lock(&env, LOCK, LockKind::Exclusive).await? {
                break lock;
            }
            refused = at;
            tokio::time::sleep(POLL).await;
        };
        let granted = start.elapsed();
        drop(got);
        let dropped = holder.await.unwrap();
        out.set([refused, dropped, granted]);
        Ok(())
    })
    .unwrap();
    let no_latency = DiskFaults {
        min_latency: Duration::ZERO,
        max_latency: Duration::ZERO,
        ..DiskFaults::default()
    };
    sim.set_disk_faults("c", no_latency).unwrap();
    sim.run().unwrap();
    let [refused, dropped, granted] = times.get();
    println!("last refused at {refused:?}, dropped at {dropped:?}, granted at {granted:?}");
    assert!(
        refused <= dropped && dropped <= granted && granted <= refused + POLL,
        "refused up to the drop, granted at the next try"
    );
    assert!(dropped >= Duration::from_millis(100));
}

#[test]
fn hosts_never_share_a_lock() {
    let (mut sim, boots) = locking_host();
    sim.client("other", |env| async move {
        let lock = try_lock(&env, LOCK, LockKind::Exclusive).await?;
        assert!(lock.is_some(), "the other host's lock is not this one's");
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    assert_eq!(*boots.borrow(), [true]);
}

#[test]
fn a_lock_of_a_past_life_frees_nothing_when_dropped() {
    // The first life's lock outlives its process, kept by the test: dropping it later must
    // not release the lock of the second life.
    let stash: Rc<RefCell<Vec<SimLock>>> = Rc::default();
    let refused = Rc::new(Cell::new(None));
    let phase = Rc::new(Cell::new(0));
    let (keep, out, step) = (stash.clone(), refused.clone(), phase.clone());
    let mut sim = Sim::new(1);
    sim.host("h", move |env| {
        let (keep, out, step) = (keep.clone(), out.clone(), step.clone());
        async move {
            let lock = try_lock(&env, LOCK, LockKind::Exclusive).await?.unwrap();
            if step.get() == 0 {
                keep.borrow_mut().push(lock);
                step.set(1);
                return std::future::pending().await;
            }
            // The second life: holds its lock while the test drops the first one.
            while step.get() < 2 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let again = try_lock(&env, LOCK, LockKind::Exclusive).await?;
            out.set(Some(again.is_none()));
            drop(lock);
            std::future::pending().await
        }
    })
    .unwrap();
    sim.run_for(Duration::from_millis(10)).unwrap();
    assert_eq!(phase.get(), 1);
    sim.crash("h").unwrap();
    sim.restart("h").unwrap();
    sim.run_for(Duration::from_millis(10)).unwrap();
    stash.borrow_mut().clear();
    phase.set(2);
    sim.run_for(Duration::from_millis(10)).unwrap();
    assert_eq!(
        refused.get(),
        Some(true),
        "the second life's lock was released"
    );
    // The first lock was released once, by the crash, and its late drop shows nowhere.
    let releases = sim
        .trace()
        .events()
        .iter()
        .filter(|event| event.detail.starts_with("unlock /lock exclusive #0"))
        .count();
    assert_eq!(releases, 1, "{}", sim.trace());
}

/// The lines of the trace of a host that holds a lock in each of several tasks when it
/// crashes, in a process where tokio already numbered `shift` tasks.
fn crash_with_locks_in_tasks(shift: usize) -> Vec<String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        for _ in 0..shift {
            tokio::spawn(async {}).await.unwrap();
        }
    });
    let mut sim = Sim::new(1);
    sim.host("h", |env| async move {
        for i in 0..8 {
            let lock = try_lock(&env, &format!("/lock-{i}"), LockKind::Exclusive).await?;
            tokio::spawn(async move {
                std::future::pending::<()>().await;
                drop(lock);
            });
        }
        std::future::pending().await
    })
    .unwrap();
    sim.run_for(Duration::from_millis(20)).unwrap();
    sim.crash("h").unwrap();
    sim.trace()
        .events()
        .iter()
        .map(ToString::to_string)
        .collect()
}

#[test]
fn the_locks_a_crash_releases_are_traced_in_the_order_they_were_taken() {
    // tokio drops the tasks of a runtime in an order that depends on their numbers, which
    // the whole process shares: the trace must not show it.
    let first = crash_with_locks_in_tasks(0);
    let releases: Vec<&String> = first.iter().filter(|l| l.contains("unlock")).collect();
    assert_eq!(releases.len(), 8, "{first:#?}");
    for (i, line) in releases.iter().enumerate() {
        assert!(line.contains(&format!("/lock-{i} ")), "{first:#?}");
    }
    for shift in 1..4 {
        assert_eq!(first, crash_with_locks_in_tasks(shift), "shift {shift}");
    }
}

#[test]
fn a_file_system_of_a_past_life_takes_no_lock() {
    let first: Rc<RefCell<Option<SimEnv>>> = Rc::default();
    let keep = first.clone();
    let mut sim = Sim::new(1);
    sim.host("h", move |env| {
        if keep.borrow().is_none() {
            keep.replace(Some(env));
        }
        std::future::pending()
    })
    .unwrap();
    sim.run_for(Duration::from_millis(5)).unwrap();
    sim.restart("h").unwrap();
    sim.run_for(Duration::from_millis(5)).unwrap();
    let past = first.take().unwrap();
    assert!(
        past.fs()
            .try_lock(Path::new(LOCK), LockKind::Exclusive)
            .is_err()
    );
}

#[test]
fn locks_are_traced() {
    let mut sim = Sim::new(1);
    sim.host("server", |env| async move {
        let lock = try_lock(&env, LOCK, LockKind::Shared).await?;
        std::future::pending::<()>().await;
        drop(lock);
        Ok(())
    })
    .unwrap();
    sim.client("client", |env| async move {
        let lock = try_lock(&env, LOCK, LockKind::Exclusive).await?.unwrap();
        assert!(try_lock(&env, LOCK, LockKind::Shared).await?.is_none());
        drop(lock);
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    sim.crash("server").unwrap();

    let trace = sim.trace();
    let find = |host: &str, words: &[&str]| {
        trace.events().iter().position(|event| {
            event.host == host
                && event.kind == EventKind::Disk
                && words.iter().all(|word| event.detail.contains(word))
        })
    };
    let taken = find("client", &["lock /lock exclusive", "taken"]).unwrap();
    let refused = find("client", &["lock /lock shared", "refused"]).unwrap();
    let released = find("client", &["unlock /lock exclusive"]).unwrap();
    assert!(taken < refused && refused < released, "{trace}");
    let ended = find("server", &["unlock /lock shared", "the process ended"]);
    assert!(ended.is_some(), "a crash releases, and says so: {trace}");
}

/// Runs `probe` on the host `h` once a durable file `/existing` is there, with `faults` set.
fn probe_with_faults<T: 'static>(
    faults: DiskFaults,
    probe: impl AsyncFnOnce(SimEnv) -> T + 'static,
) -> T {
    let outcome: Rc<RefCell<Option<T>>> = Rc::default();
    let ready = Rc::new(Cell::new(false));
    let (out, go) = (outcome.clone(), ready.clone());
    let mut sim = Sim::new(1);
    sim.client("h", move |env| async move {
        let file = env
            .fs()
            .open(Path::new("/existing"), &OpenOptions::create())?;
        drop(file);
        env.fs().sync_dir(Path::new("/"))?;
        go.set(true);
        tokio::time::sleep(Duration::from_millis(5)).await;
        out.replace(Some(probe(env).await));
        Ok(())
    })
    .unwrap();
    while !ready.get() {
        sim.step().unwrap();
    }
    sim.set_disk_faults("h", faults).unwrap();
    sim.run().unwrap();
    outcome.take().unwrap()
}

#[test]
fn a_lock_fails_as_an_open_that_creates_its_file() {
    let writes_fail = DiskFaults {
        write_error: 1.0,
        ..DiskFaults::default()
    };
    let (missing, existing, made) = probe_with_faults(writes_fail, async |env| {
        let missing = try_lock(&env, "/missing", LockKind::Exclusive).await;
        let existing = try_lock(&env, "/existing", LockKind::Exclusive).await;
        let made = env.fs().metadata(Path::new("/missing")).is_ok();
        (missing.is_err(), matches!(existing, Ok(Some(_))), made)
    });
    assert!(missing, "creating the lock file is a change, and fails");
    assert!(existing, "an existing file is only opened");
    assert!(!made, "a failed change changes nothing");

    let reads_fail = DiskFaults {
        read_error: 1.0,
        sync_error: 1.0,
        ..DiskFaults::default()
    };
    let granted = probe_with_faults(reads_fail, async |env| {
        let missing = try_lock(&env, "/missing", LockKind::Shared).await;
        let existing = try_lock(&env, "/existing", LockKind::Shared).await;
        matches!(missing, Ok(Some(_))) && matches!(existing, Ok(Some(_)))
    });
    assert!(granted, "reads and syncs don't matter");
}

#[test]
fn a_lock_takes_the_time_of_a_plain_operation() {
    let faults = DiskFaults {
        min_latency: Duration::from_millis(10),
        max_latency: Duration::from_millis(10),
        min_sync_latency: Duration::from_millis(40),
        max_sync_latency: Duration::from_millis(40),
        ..DiskFaults::default()
    };
    let took = probe_with_faults(faults, async |env| {
        let start = tokio::time::Instant::now();
        let lock = try_lock(&env, LOCK, LockKind::Exclusive).await.unwrap();
        assert!(lock.is_some());
        start.elapsed()
    });
    assert!(
        took >= Duration::from_millis(10) && took < Duration::from_millis(12),
        "{took:?}"
    );
}
