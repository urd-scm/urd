//! Power cuts in the simulation: `init` and `commit` cut at every moment, then the machine
//! boots again and the commands go on.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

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
    // left none either way; seed 4 left 26, then 55, then none once `init` looked for
    // `.git`; seed 5 leaves some 60 in `init` and 70 in `commit`.
    for (dir_sync, mode, seed) in [
        (DirSync::Journal, CrashMode::Prefix, 1),
        (DirSync::Own, CrashMode::AnySubset, 5),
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

/// A commit that said "committed" is durable: the power goes right after it answered, and
/// the head is the changeset it named, where each directory is synced on its own.
#[test]
fn a_power_cut_right_after_committed_keeps_the_new_head() {
    let w = PathBuf::from("/w");
    for seed in 0..8 {
        let said: Rc<RefCell<String>> = Rc::default();
        let out = said.clone();
        let found = cut_after(
            seed,
            {
                let w = w.clone();
                async move |env: &SimEnv| {
                    support::mkdir(env, &w).await;
                    let ran = urd(env, &w, &no_vars(), &["init"]).await;
                    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
                    write_synced(env, &w.join("a"), b"a").await;
                    let ran = urd(env, &w, &identity(), &["commit", "-m", "old"]).await;
                    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
                    write_synced(env, &w.join("b"), b"b").await;
                    let ran = urd(env, &w, &identity(), &["commit", "-m", "new"]).await;
                    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
                    *out.borrow_mut() = ran.out;
                }
            },
            {
                let w = w.clone();
                async move |env: &SimEnv| head(env, &w).await
            },
        );
        let said = said.borrow().clone();
        let head = found.map_or_else(String::new, |head| head.to_string());
        let short = &head[..head.len().min(12)];
        assert!(
            !short.is_empty() && said.starts_with(&format!("committed {short}:")),
            "seed {seed}: said {said:?}, the head is {head:?}"
        );
    }
}

/// The answers of a commit on a disk that refuses every sync from the `writes`-th write of an
/// object of the commit on (`None` if the commit wrote fewer), then of `urd status` and `urd
/// log` once the disk is healed.
fn commit_on_a_failing_disk(seed: u64, writes: usize) -> Option<Vec<support::Ran>> {
    let w = PathBuf::from("/w");
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_secs(600))
        .build();
    let step = Rc::new(Cell::new(0));
    let ran: Rc<RefCell<Vec<support::Ran>>> = Rc::default();
    {
        let (step, ran) = (step.clone(), ran.clone());
        sim.host(HOST, move |env: SimEnv| {
            let (w, step, ran) = (w.clone(), step.clone(), ran.clone());
            async move {
                support::mkdir(&env, &w).await;
                let made = urd(&env, &w, &no_vars(), &["init"]).await;
                assert_eq!(made.exit, Exit::Ok, "{made:?}");
                write_synced(&env, &w.join("a"), b"a").await;
                let first = urd(&env, &w, &identity(), &["commit", "-m", "old"]).await;
                assert_eq!(first.exit, Exit::Ok, "{first:?}");
                write_synced(&env, &w.join("b"), b"b").await;
                step.set(1);
                let vars = identity();
                let cut = urd(&env, &w, &vars, &["commit", "-m", "new", "--json"]).await;
                ran.borrow_mut().push(cut);
                step.set(2);
                // The test heals the disk.
                while step.get() < 3 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let status = urd(&env, &w, &no_vars(), &["status"]).await;
                ran.borrow_mut().push(status);
                let log = urd(&env, &w, &no_vars(), &["log", "--json"]).await;
                ran.borrow_mut().push(log);
                step.set(4);
                std::future::pending().await
            }
        })
        .unwrap();
    }
    while step.get() < 1 {
        sim.step().unwrap();
    }
    let from = sim.trace().len();
    let objects = "write /w/.urd/store/objects/";
    let written = |sim: &urd_env::sim::Sim<'_>| {
        sim.trace().events()[from..]
            .iter()
            .filter(|event| event.detail.replace('\\', "/").starts_with(objects))
            .count()
    };
    while written(&sim) < writes {
        if step.get() >= 2 {
            return None;
        }
        sim.step().unwrap();
    }
    let failing = DiskFaults {
        sync_error: 1.0,
        ..DiskFaults::default()
    };
    sim.set_disk_faults(HOST, failing).unwrap();
    while step.get() < 2 {
        sim.step().unwrap();
    }
    sim.set_disk_faults(HOST, DiskFaults::default()).unwrap();
    step.set(3);
    while step.get() < 4 {
        sim.step().unwrap();
    }
    let ran = ran.borrow().clone();
    Some(ran)
}

/// A commit on a disk that refuses every sync from some write of an object of the commit on,
/// each in turn. The commit holds its writes back, so the first sync it asks may be its
/// barrier's, or, when the metadata store's file grows before, that growth's. Either way it
/// fails with `io`, exit code 1, and never says "committed"; once the disk is healed, `urd
/// status` and `urd log` work. When its barrier fails, its hint says that the commit may or
/// may not be recorded, and to look at `urd log`.
#[test]
fn a_commit_whose_barrier_fails_says_io_and_never_committed() {
    let mut at_the_barrier = 0;
    for seed in 0..2 {
        for writes in 1.. {
            let Some(ran) = commit_on_a_failing_disk(seed, writes) else {
                break;
            };
            let (commit, status, log) = (&ran[0], &ran[1], &ran[2]);
            let case = format!("seed {seed}, failing from write {writes}");
            assert_eq!(commit.exit, Exit::Error, "{case}: {commit:?}");
            assert!(
                commit.out.contains("\"code\":\"io\"")
                    && !commit.out.contains("committed")
                    && !commit.err.contains("committed"),
                "{case}: {commit:?}"
            );
            if commit.out.contains("can't make the commit durable") {
                assert!(commit.out.contains("urd log"), "{case}: {commit:?}");
                at_the_barrier += 1;
            }
            assert_eq!(status.exit, Exit::Ok, "{case}: {status:?}");
            assert_eq!(log.exit, Exit::Ok, "{case}: {log:?}");
        }
    }
    assert!(at_the_barrier > 0, "no commit failed at its barrier");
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

/// The text of the file `path`, if it is there.
async fn text_of(env: &SimEnv, path: &Path) -> Option<String> {
    let (fs, path) = (env.fs().clone(), path.to_path_buf());
    env.blocking(move || {
        let file = fs.open(&path, &OpenOptions::read_only()).ok()?;
        let mut bytes = vec![0; usize::try_from(file.len().ok()?).ok()?];
        file.read_exact_at(&mut bytes, 0).ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    })
    .await
}

#[test]
fn init_in_a_git_checkout_cut_at_any_moment_adds_its_line_once() {
    let w = PathBuf::from("/w");
    let exclude = w.join(".git").join("info").join("exclude");
    let found = cut_everywhere(
        {
            let (w, exclude) = (w.clone(), exclude.clone());
            async move |env: &SimEnv, ready: &Cell<bool>| {
                write_synced(env, &exclude, b"*.o\n").await;
                ready.set(true);
                let ran = urd(env, &w, &no_vars(), &["init"]).await;
                assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
            }
        },
        {
            let (w, exclude) = (w.clone(), exclude.clone());
            async move |env: &SimEnv| {
                let again = urd(env, &w, &no_vars(), &["init", "--json"]).await;
                let after = match again.exit {
                    Exit::Ok => After::Before,
                    Exit::Error if again.out.contains("\"already-a-repository\"") => After::Done,
                    _ => return Err(format!("init again: {again:?}")),
                };
                // Whole, whichever run finished it: the key and the line, once.
                let text = text_of(env, &exclude).await.unwrap_or_default();
                let lines = text.lines().filter(|line| *line == "/.urd/").count();
                if lines != 1 || !text.starts_with("*.o\n") {
                    return Err(format!("{after:?}: the exclusions hold {text:?}"));
                }
                let config = text_of(env, &w.join(".urd").join("config.toml")).await;
                if !config.is_some_and(|config| config.contains("[ignore]\ngit = true\n")) {
                    return Err(format!("{after:?}: the configuration lacks the key"));
                }
                status_answers(env, &w).await?;
                Ok(after)
            }
        },
    );
    println!("cuts of init in a git checkout, (before, done): {found:?}");
    for (way, (before, done)) in &found {
        assert!(*before > 10 && *done >= 1, "{way}: {before} {done}");
    }
}

/// The line `init` said it added to git's exclusions is durable when it answers, the
/// directory it made for them included: in a checkout whose `.git/info` did not exist, the
/// power goes right after `init` answered, where each directory is synced on its own, and the
/// file and its line are there. (Running `init` again could not put them back: the
/// repository is whole by then.)
#[test]
fn the_line_init_added_to_git_s_exclusions_survives_a_power_cut() {
    let w = PathBuf::from("/w");
    let exclude = w.join(".git").join("info").join("exclude");
    for seed in 0..16 {
        let found = cut_after(
            seed,
            {
                let w = w.clone();
                async move |env: &SimEnv| {
                    // `.git` is there, durably; `.git/info` is not.
                    write_synced(env, &w.join(".git").join("HEAD"), b"ref").await;
                    let ran = urd(env, &w, &no_vars(), &["init"]).await;
                    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
                    assert!(ran.out.contains("added /.urd/ to "), "{ran:?}");
                }
            },
            {
                let exclude = exclude.clone();
                async move |env: &SimEnv| text_of(env, &exclude).await
            },
        );
        assert_eq!(found.as_deref(), Some("/.urd/\n"), "seed {seed}");
    }
}
