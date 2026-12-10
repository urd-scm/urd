//! Power cuts in the simulation: `init` and `commit` cut at every moment, then the machine
//! boots again and the commands go on.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod support;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use support::{head, identity, line, no_vars, urd};
use urd_cli::Exit;
use urd_env::sim::{CrashMode, DirSync, DiskFaults, SimBuilder, SimEnv};
use urd_env::{Env, File, Fs, OpenOptions};
use urd_types::id::ChangesetId;

const HOST: &str = "machine";

/// The disk of the runs that cut: every operation takes 1 to 3 ms, and a sync 2 to 6 ms. As
/// each lasts a step of the simulation or more, cutting the power after each step cuts the
/// command between each two of its operations.
fn slow_disk(mode: CrashMode) -> DiskFaults {
    DiskFaults {
        crash_mode: mode,
        min_latency: Duration::from_millis(1),
        max_latency: Duration::from_millis(3),
        min_sync_latency: Duration::from_millis(2),
        max_sync_latency: Duration::from_millis(6),
        ..DiskFaults::default()
    }
}

/// Writes the file `path` durably, with its parents.
async fn write_synced(env: &SimEnv, path: &Path, bytes: &[u8]) {
    let (fs, path, bytes) = (env.fs().clone(), path.to_path_buf(), bytes.to_vec());
    env.blocking(move || {
        let mut dirs = Vec::new();
        let mut dir = path.parent();
        while let Some(here) = dir {
            dirs.push(here.to_path_buf());
            dir = here.parent();
        }
        fs.create_dir_all(path.parent().unwrap())?;
        let file = fs.open(&path, &OpenOptions::create())?;
        file.set_len(0)?;
        file.write_all_at(&bytes, 0)?;
        file.sync_data()?;
        for dir in dirs {
            fs.sync_dir(&dir)?;
        }
        std::io::Result::Ok(())
    })
    .await
    .unwrap();
}

/// Removes the file `path` durably.
async fn remove_synced(env: &SimEnv, path: &Path) {
    let (fs, path) = (env.fs().clone(), path.to_path_buf());
    env.blocking(move || {
        fs.remove_file(&path)?;
        fs.sync_dir(path.parent().unwrap())
    })
    .await
    .unwrap();
}

/// What the boot after a cut found and did.
#[derive(Clone, Debug, PartialEq, Eq)]
enum After {
    /// The command had not got far enough: its effect is not there.
    Before,
    /// Its effect is there.
    Done,
}

/// The first boot runs `first`, with the disk made slow once `ready` is set, until the power
/// goes after `steps` steps; or, if it returned before, `None` and no cut. The boot after
/// the cut runs `then`, on a disk of the usual speed.
fn cut<F, T>(
    seed: u64,
    dir_sync: DirSync,
    mode: CrashMode,
    steps: u64,
    first: F,
    then: T,
) -> Option<Result<After, String>>
where
    F: AsyncFn(&SimEnv, &Cell<bool>) + 'static,
    T: AsyncFn(&SimEnv) -> Result<After, String> + 'static,
{
    let mut sim = SimBuilder::new(seed)
        .dir_sync(dir_sync)
        .duration(Duration::from_secs(600))
        .build();
    let (first, then) = (Rc::new(first), Rc::new(then));
    let boots = Rc::new(Cell::new(0));
    let ready = Rc::new(Cell::new(false));
    let returned = Rc::new(Cell::new(false));
    let after: Rc<RefCell<Option<Result<After, String>>>> = Rc::default();
    {
        let (ready, returned, after) = (ready.clone(), returned.clone(), after.clone());
        sim.host(HOST, move |env: SimEnv| {
            let boot = boots.get();
            boots.set(boot + 1);
            let (first, then) = (first.clone(), then.clone());
            let (ready, returned, after) = (ready.clone(), returned.clone(), after.clone());
            async move {
                if boot == 0 {
                    first(&env, &ready).await;
                    returned.set(true);
                } else {
                    *after.borrow_mut() = Some(then(&env).await);
                }
                std::future::pending().await
            }
        })
        .unwrap();
    }
    // Until the command starts, the disk is fast.
    while !ready.get() {
        sim.step().unwrap();
    }
    sim.set_disk_faults(HOST, slow_disk(mode)).unwrap();
    for _ in 0..steps {
        sim.step().unwrap();
        if returned.get() {
            return None;
        }
    }
    sim.crash(HOST).unwrap();
    sim.set_disk_faults(
        HOST,
        DiskFaults {
            crash_mode: mode,
            ..DiskFaults::default()
        },
    )
    .unwrap();
    sim.restart(HOST).unwrap();
    let deadline = sim.elapsed() + Duration::from_secs(60);
    while after.borrow().is_none() {
        assert!(sim.elapsed() < deadline, "the boot after the cut hangs");
        sim.step().unwrap();
    }
    after.borrow_mut().take()
}

/// Cuts at every step of what `first` runs once `ready` is set, under each way of syncing
/// directories and each crash mode, and checks what the boot after finds with `then`.
/// Returns how many cuts left the effect, and how many did not.
fn cut_everywhere<F, T>(first: F, then: T) -> BTreeMap<String, (u64, u64)>
where
    F: AsyncFn(&SimEnv, &Cell<bool>) + Clone + 'static,
    T: AsyncFn(&SimEnv) -> Result<After, String> + Clone + 'static,
{
    let mut found = BTreeMap::new();
    // Seeds whose disks let some cuts land once the effect is durable: where each
    // directory syncs on its own, seed 2 left one cut of 273 there in `init`, then none
    // once the lock gained its turnstile and the latencies drawn after it moved; seed 3
    // left none either way; seed 4 left 26, then 55.
    for (dir_sync, mode, seed) in [
        (DirSync::Journal, CrashMode::Prefix, 1),
        (DirSync::Own, CrashMode::AnySubset, 4),
    ] {
        let (mut before, mut done) = (0, 0);
        for steps in 1.. {
            match cut(seed, dir_sync, mode, steps, first.clone(), then.clone()) {
                None => break,
                Some(Ok(After::Before)) => before += 1,
                Some(Ok(After::Done)) => done += 1,
                Some(Err(error)) => panic!("{dir_sync:?}, cut after {steps} steps: {error}"),
            }
        }
        found.insert(format!("{dir_sync:?}"), (before, done));
    }
    found
}

/// The first boot runs `first` to its end; then the power goes, and the boot after runs
/// `then`, whose answer this returns. Directories are synced each on its own.
fn cut_after<F, T, R>(seed: u64, first: F, then: T) -> R
where
    F: AsyncFn(&SimEnv) + 'static,
    T: AsyncFn(&SimEnv) -> R + 'static,
    R: 'static,
{
    let mut sim = SimBuilder::new(seed)
        .dir_sync(DirSync::Own)
        .duration(Duration::from_secs(600))
        .build();
    let (first, then) = (Rc::new(first), Rc::new(then));
    let boots = Rc::new(Cell::new(0));
    let returned = Rc::new(Cell::new(false));
    let after: Rc<RefCell<Option<R>>> = Rc::default();
    {
        let (returned, after) = (returned.clone(), after.clone());
        sim.host(HOST, move |env: SimEnv| {
            let boot = boots.get();
            boots.set(boot + 1);
            let (first, then) = (first.clone(), then.clone());
            let (returned, after) = (returned.clone(), after.clone());
            async move {
                if boot == 0 {
                    first(&env).await;
                    returned.set(true);
                } else {
                    *after.borrow_mut() = Some(then(&env).await);
                }
                std::future::pending().await
            }
        })
        .unwrap();
    }
    while !returned.get() {
        sim.step().unwrap();
    }
    sim.crash(HOST).unwrap();
    sim.restart(HOST).unwrap();
    while after.borrow().is_none() {
        sim.step().unwrap();
    }
    after.borrow_mut().take().unwrap()
}

/// A repository that `init` made and said so is there after a power cut, even where each
/// directory is synced on its own: `init` syncs every directory that gained an entry, the
/// one above the highest directory it made included.
#[test]
fn a_power_cut_after_init_keeps_the_repository() {
    let top = Path::new("/x").join("new").join("deeper");
    for seed in 0..16 {
        let ran = cut_after(
            seed,
            async |env: &SimEnv| {
                // `/x` is there, durably; `new` and `deeper` are not.
                write_synced(env, &Path::new("/x").join("f"), b"f").await;
                let ran = urd(env, Path::new("/x"), &no_vars(), &["init", "new/deeper"]).await;
                assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
            },
            {
                let top = top.clone();
                async move |env: &SimEnv| urd(env, &top, &no_vars(), &["status", "--json"]).await
            },
        );
        assert_eq!(ran.exit, Exit::Ok, "seed {seed}: {ran:?}");
    }
}

/// Whether a status in `w` answers.
async fn status_answers(env: &SimEnv, w: &Path) -> Result<(), String> {
    let ran = urd(env, w, &no_vars(), &["status", "--json"]).await;
    if ran.exit == Exit::Ok {
        Ok(())
    } else {
        Err(format!("status: {ran:?}"))
    }
}

#[test]
fn init_cut_at_any_moment_finishes_when_run_again() {
    let w = PathBuf::from("/w");
    let found = cut_everywhere(
        {
            let w = w.clone();
            async move |env: &SimEnv, ready: &Cell<bool>| {
                support::mkdir(env, &w).await;
                ready.set(true);
                let ran = urd(env, &w, &no_vars(), &["init"]).await;
                assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
            }
        },
        {
            let w = w.clone();
            async move |env: &SimEnv| {
                let again = urd(env, &w, &no_vars(), &["init", "--json"]).await;
                let after = match again.exit {
                    Exit::Ok => After::Before,
                    Exit::Error if again.out.contains("\"already-a-repository\"") => After::Done,
                    _ => return Err(format!("init again: {again:?}")),
                };
                status_answers(env, &w).await?;
                support::write(env, &w.join("f"), b"f").await;
                let ran = urd(env, &w, &identity(), &["commit", "-m", "after"]).await;
                if ran.exit != Exit::Ok {
                    return Err(format!("commit after: {ran:?}"));
                }
                Ok(after)
            }
        },
    );
    println!("cuts of init, (before, done): {found:?}");
    for (way, (before, done)) in &found {
        assert!(*before > 10 && *done >= 1, "{way}: {before} {done}");
    }
}

#[test]
fn commit_cut_at_any_moment_leaves_the_old_head_or_the_new() {
    let w = PathBuf::from("/w");
    let old: Rc<Cell<Option<ChangesetId>>> = Rc::default();
    let found = cut_everywhere(
        {
            let (w, old) = (w.clone(), old.clone());
            async move |env: &SimEnv, ready: &Cell<bool>| {
                support::mkdir(env, &w).await;
                let ran = urd(env, &w, &no_vars(), &["init"]).await;
                assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
                write_synced(env, &w.join("kept"), b"kept").await;
                let ran = urd(env, &w, &identity(), &["commit", "-m", "old"]).await;
                assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
                old.set(head(env, &w).await);
                for name in ["a", "b", "c", "d/e"] {
                    write_synced(env, &w.join(name), name.as_bytes()).await;
                }
                remove_synced(env, &w.join("kept")).await;
                ready.set(true);
                let ran = urd(env, &w, &identity(), &["commit", "-m", "cut"]).await;
                assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
            }
        },
        {
            let (w, old) = (w.clone(), old.clone());
            async move |env: &SimEnv| {
                let status = urd(env, &w, &no_vars(), &["status"]).await;
                let now = head(env, &w).await;
                let after = if now == old.get() {
                    // The working copy is as it was: the status sees every change.
                    let all = [
                        line('A', &["a"]),
                        line('A', &["b"]),
                        line('A', &["c"]),
                        line('A', &["d", "e"]),
                        line('D', &["kept"]),
                    ];
                    if status != support::answered(&all.concat()) {
                        return Err(format!("status before: {status:?}"));
                    }
                    After::Before
                } else {
                    if status != support::answered("no changes\n") {
                        return Err(format!("status after: {status:?}"));
                    }
                    let made = support::changeset(env, &w, now.unwrap()).await;
                    if made.parents != old.get().into_iter().collect::<Vec<_>>()
                        || made.message != "cut"
                    {
                        return Err(format!("the head is neither: {made:?}"));
                    }
                    After::Done
                };
                support::write(env, &w.join("later"), b"later").await;
                let ran = urd(env, &w, &identity(), &["commit", "-m", "after"]).await;
                if ran.exit != Exit::Ok {
                    return Err(format!("commit after: {ran:?}"));
                }
                Ok(after)
            }
        },
    );
    println!("cuts of commit, (before, done): {found:?}");
    for (way, (before, done)) in &found {
        assert!(*before > 10 && *done >= 1, "{way}: {before} {done}");
    }
}
