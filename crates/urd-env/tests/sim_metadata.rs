//! Specification of what the simulated disk says of an entry without reading it, and what
//! it keeps of that across a crash: symbolic links, modification times and the executable
//! bit. The behaviour every implementation shares is in the contract; this is the
//! simulation's own.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use urd_env::sim::{DiskFaults, LINK_LIMIT, Sim, SimBuilder, SimEnv, SimFile};
use urd_env::{EntryKind, Env, File, Fs, Metadata, OpenOptions};

/// The epoch of every simulation here: a whole second, so that rounding is easy to see.
fn epoch() -> SystemTime {
    // 2026-01-01 00:00:00 UTC, the default.
    SystemTime::UNIX_EPOCH + Duration::from_hours(490_896)
}

/// Runs `script` as a client of a simulation from `builder`, and fails if it fails.
fn client<F, Fut>(builder: SimBuilder, script: F)
where
    F: FnOnce(SimEnv) -> Fut,
    Fut: Future<Output = io::Result<()>> + 'static,
{
    let mut sim = builder.epoch(epoch()).build();
    sim.client("c", script).unwrap();
    sim.run().unwrap();
}

/// Steps `sim` until `done`, and fails if the host `h` stops on the way.
fn step_until(sim: &mut Sim<'_>, done: impl Fn() -> bool) {
    while !done() {
        sim.step().unwrap();
        // The message, and so the trace, is only made if the host stopped.
        assert!(
            sim.is_running("h").unwrap(),
            "the host stopped: {:?}",
            sim.trace().events().iter().rev().find(|e| e.host == "h")
        );
    }
}

/// Runs `script` on the host `h`, cuts its power, boots it again, and returns what `probe`
/// finds then, with the simulation.
fn across_a_crash<S, SF, P, PF, T>(builder: SimBuilder, script: S, probe: P) -> (Sim<'static>, T)
where
    S: Fn(SimEnv) -> SF + 'static,
    SF: Future<Output = io::Result<()>> + 'static,
    P: Fn(SimEnv) -> PF + 'static,
    PF: Future<Output = io::Result<T>> + 'static,
    T: 'static,
{
    let boots = Rc::new(Cell::new(0));
    let done = Rc::new(Cell::new(false));
    let found: Rc<RefCell<Option<T>>> = Rc::default();
    let (script, probe) = (Rc::new(script), Rc::new(probe));
    let mut sim = builder.epoch(epoch()).build();
    let (count, flag, out) = (boots.clone(), done.clone(), found.clone());
    sim.host("h", move |env| {
        count.set(count.get() + 1);
        let boot = count.get();
        let (flag, out) = (flag.clone(), out.clone());
        let (script, probe) = (script.clone(), probe.clone());
        async move {
            if boot == 1 {
                script(env).await?;
                flag.set(true);
            } else {
                out.replace(Some(probe(env).await?));
            }
            std::future::pending().await
        }
    })
    .unwrap();
    step_until(&mut sim, || done.get());
    sim.crash("h").unwrap();
    sim.restart("h").unwrap();
    step_until(&mut sim, || found.borrow().is_some());
    let value = found.take().unwrap();
    (sim, value)
}

/// The directory `/d`, durable.
fn durable_dir(env: &SimEnv) -> io::Result<()> {
    env.fs().create_dir_all(Path::new("/d"))?;
    env.fs().sync_dir(Path::new("/"))
}

/// A durable directory `/d` with a durable file `/d/f` holding `content`.
fn durable_file(env: &SimEnv, content: &[u8]) -> io::Result<SimFile> {
    durable_dir(env)?;
    let file = env
        .fs()
        .open(Path::new("/d/f"), &OpenOptions::create_new())?;
    file.write_all_at(content, 0)?;
    file.sync_data()?;
    env.fs().sync_dir(Path::new("/d"))?;
    Ok(file)
}

fn kind_at(env: &SimEnv, path: &str) -> io::Result<EntryKind> {
    env.fs().metadata(Path::new(path)).map(|found| found.kind)
}

fn read_all(env: &SimEnv, path: &str) -> io::Result<Vec<u8>> {
    let file = env.fs().open(Path::new(path), &OpenOptions::read_only())?;
    let mut bytes = vec![0; usize::try_from(file.len()?).unwrap()];
    file.read_exact_at(&mut bytes, 0)?;
    Ok(bytes)
}

// ----- links -----

#[test]
fn every_operation_follows_links_in_the_middle_of_a_path() {
    client(SimBuilder::new(1), |env| async move {
        let fs = env.fs();
        fs.create_dir_all(Path::new("/real/sub"))?;
        fs.symlink(Path::new("/real"), Path::new("/via"))?;

        let file = fs.open(Path::new("/via/file"), &OpenOptions::create_new())?;
        file.write_all_at(b"made through a link", 0)?;
        assert_eq!(read_all(&env, "/real/file")?, b"made through a link");
        assert_eq!(kind_at(&env, "/via/file")?, EntryKind::File);
        let names: Vec<_> = fs.read_dir(Path::new("/via"))?;
        assert_eq!(names.len(), 2);

        fs.create_dir_all(Path::new("/via/sub/deeper"))?;
        assert_eq!(kind_at(&env, "/real/sub/deeper")?, EntryKind::Dir);
        fs.sync_dir(Path::new("/via/sub"))?;
        fs.rename(Path::new("/via/file"), Path::new("/via/sub/moved"))?;
        assert_eq!(kind_at(&env, "/real/sub/moved")?, EntryKind::File);
        fs.symlink(Path::new("moved"), Path::new("/via/sub/link"))?;
        assert_eq!(
            fs.read_link(Path::new("/real/sub/link"))?,
            Path::new("moved")
        );
        assert_eq!(read_all(&env, "/via/sub/link")?, b"made through a link");
        fs.set_executable(Path::new("/via/sub/moved"), true)?;
        let found = fs.metadata(Path::new("/real/sub/moved"))?;
        assert_eq!(found.executable, Some(true));
        fs.remove_file(Path::new("/via/sub/link"))?;
        assert_eq!(
            kind_at(&env, "/real/sub/link").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        fs.remove_dir(Path::new("/via/sub/deeper"))?;
        assert_eq!(fs.read_dir(Path::new("/real/sub"))?.len(), 1);
        Ok(())
    });
}

#[test]
fn a_system_that_refuses_links_fails_as_windows_does_without_the_privilege() {
    client(SimBuilder::new(1), |env| async move {
        let fs = env.fs();
        fs.create_dir_all(Path::new("/d"))?;
        // Links are made, unless a test says otherwise.
        fs.symlink(Path::new("t"), Path::new("/d/made"))?;
        fs.refuse_links(true)?;
        let err = fs
            .symlink(Path::new("t"), Path::new("/d/refused"))
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(1314), "{err}");
        assert_eq!(
            kind_at(&env, "/d/refused").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        // What is there stays, and everything else works.
        assert_eq!(fs.read_link(Path::new("/d/made"))?, PathBuf::from("t"));
        fs.open(Path::new("/d/refused"), &OpenOptions::create_new())?;
        assert_eq!(kind_at(&env, "/d/refused")?, EntryKind::File);
        fs.refuse_links(false)?;
        fs.symlink(Path::new("t"), Path::new("/d/again"))?;
        assert_eq!(kind_at(&env, "/d/again")?, EntryKind::Symlink);
        Ok(())
    });
}

#[test]
fn a_link_at_the_end_of_a_path_is_followed_where_the_system_follows_it() {
    client(SimBuilder::new(1), |env| async move {
        let fs = env.fs();
        fs.create_dir_all(Path::new("/d/dir"))?;
        fs.symlink(Path::new("dir"), Path::new("/d/to-dir"))?;
        fs.symlink(Path::new("made"), Path::new("/d/to-new"))?;

        // Opening to create follows a link to nothing, and makes its target...
        fs.open(Path::new("/d/to-new"), &OpenOptions::create())?;
        assert_eq!(kind_at(&env, "/d/made")?, EntryKind::File);
        assert_eq!(kind_at(&env, "/d/to-new")?, EntryKind::Symlink);
        // ...but a new file needs a free name.
        let err = fs
            .open(Path::new("/d/to-new"), &OpenOptions::create_new())
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(
            fs.open(Path::new("/d/to-dir"), &OpenOptions::read_only())
                .is_err()
        );

        // Directories are reached through a link at the end too.
        fs.create_dir_all(Path::new("/d/to-dir"))?;
        fs.create_dir_all(Path::new("/d/to-dir/new"))?;
        assert_eq!(kind_at(&env, "/d/dir/new")?, EntryKind::Dir);
        fs.sync_dir(Path::new("/d/to-dir"))?;
        assert_eq!(fs.read_dir(Path::new("/d/to-dir"))?.len(), 1);
        assert!(fs.create_dir_all(Path::new("/d/to-new")).is_err(), "a file");
        fs.symlink(Path::new("nothing"), Path::new("/d/to-nothing"))?;
        assert!(fs.create_dir_all(Path::new("/d/to-nothing")).is_err());
        assert!(fs.create_dir_all(Path::new("/d/to-nothing/x")).is_err());

        // An empty target is refused, as Linux does.
        let err = fs
            .symlink(Path::new(""), Path::new("/d/empty"))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        Ok(())
    });
}

#[test]
fn link_targets_may_be_absolute_relative_or_climb() {
    client(SimBuilder::new(1), |env| async move {
        let fs = env.fs();
        fs.create_dir_all(Path::new("/a/b/c"))?;
        let top = fs.open(Path::new("/top"), &OpenOptions::create_new())?;
        top.write_all_at(b"top", 0)?;
        for (link, target) in [
            ("/a/b/c/up", "../../../top"),
            ("/a/b/c/dots", "./.././../.././top"),
            ("/a/b/c/past-the-root", "../../../../../top"),
            ("/a/b/absolute", "/top"),
            ("/a/b/through", "c/up"),
            ("/a/b/up-a-dir", "../b/c/../c/up"),
        ] {
            fs.symlink(Path::new(target), Path::new(link))?;
            assert_eq!(fs.read_link(Path::new(link))?, Path::new(target));
            assert_eq!(read_all(&env, link)?, b"top", "{link} -> {target}");
        }
        // `..` goes up from the directory a link leads to, not from the link's name.
        fs.symlink(Path::new("/a/b/c"), Path::new("/c-link"))?;
        fs.open(Path::new("/a/b/here"), &OpenOptions::create_new())?;
        fs.symlink(Path::new("/c-link/../here"), Path::new("/physical"))?;
        fs.open(Path::new("/physical"), &OpenOptions::read_only())?;
        Ok(())
    });
}

#[test]
fn resolving_follows_at_most_the_link_limit_and_ends_loops() {
    client(SimBuilder::new(1), |env| async move {
        let fs = env.fs();
        fs.open(Path::new("/l0"), &OpenOptions::create_new())?;
        for i in 1..=LINK_LIMIT + 1 {
            let target = PathBuf::from(format!("l{}", i - 1));
            fs.symlink(&target, Path::new(&format!("/l{i}")))?;
        }
        let limit = format!("/l{LINK_LIMIT}");
        fs.open(Path::new(&limit), &OpenOptions::read_only())?;
        let past = format!("/l{}", LINK_LIMIT + 1);
        assert!(
            fs.open(Path::new(&past), &OpenOptions::read_only())
                .is_err()
        );

        // A loop is an error, not a hang; the links themselves are fine.
        fs.symlink(Path::new("loop-b"), Path::new("/loop-a"))?;
        fs.symlink(Path::new("loop-a"), Path::new("/loop-b"))?;
        assert!(
            fs.open(Path::new("/loop-a"), &OpenOptions::read_only())
                .is_err()
        );
        assert!(fs.read_dir(Path::new("/loop-a")).is_err());
        assert!(fs.metadata(Path::new("/loop-a/x")).is_err());
        assert_eq!(kind_at(&env, "/loop-a")?, EntryKind::Symlink);
        fs.symlink(Path::new("."), Path::new("/self"))?;
        assert!(fs.read_dir(Path::new("/self/self/self"))?.len() > 1);
        fs.remove_file(Path::new("/loop-a"))?;
        Ok(())
    });
}

#[test]
fn a_new_link_needs_its_directory_synced() {
    let mut outcomes = BTreeSet::new();
    for seed in 0..40 {
        let (_, found) = across_a_crash(
            SimBuilder::new(seed),
            |env| async move {
                durable_dir(&env)?;
                env.fs().symlink(Path::new("target"), Path::new("/d/link"))
            },
            |env| async move { Ok(env.fs().read_link(Path::new("/d/link")).ok()) },
        );
        assert!(
            found.as_deref().is_none_or(|t| t == Path::new("target")),
            "seed {seed}: {found:?}"
        );
        outcomes.insert(found);
    }
    assert_eq!(
        outcomes.len(),
        2,
        "the link sometimes vanishes: {outcomes:?}"
    );

    for seed in 0..20 {
        let (_, found) = across_a_crash(
            SimBuilder::new(seed),
            |env| async move {
                durable_dir(&env)?;
                env.fs()
                    .symlink(Path::new("target"), Path::new("/d/link"))?;
                env.fs().sync_dir(Path::new("/d"))
            },
            |env| async move { env.fs().read_link(Path::new("/d/link")) },
        );
        assert_eq!(found, Path::new("target"), "seed {seed}");
    }
}

#[test]
fn an_unsynced_rename_or_removal_of_a_link_may_be_undone_but_never_half_done() {
    let durable_link = |env: &SimEnv| {
        durable_dir(env)?;
        env.fs().symlink(Path::new("target"), Path::new("/d/a"))?;
        env.fs().sync_dir(Path::new("/d"))
    };
    let names = |env: SimEnv| async move {
        let fs = env.fs();
        let a = fs.read_link(Path::new("/d/a")).ok();
        let b = fs.read_link(Path::new("/d/b")).ok();
        Ok((a, b))
    };
    let target = Some(PathBuf::from("target"));

    let mut renames = BTreeSet::new();
    let mut removals = BTreeSet::new();
    for seed in 0..40 {
        let (_, found) = across_a_crash(
            SimBuilder::new(seed),
            move |env| async move {
                durable_link(&env)?;
                env.fs().rename(Path::new("/d/a"), Path::new("/d/b"))
            },
            names,
        );
        let undone = (target.clone(), None);
        let done = (None, target.clone());
        assert!(found == undone || found == done, "seed {seed}: {found:?}");
        renames.insert(found);

        let (_, found) = across_a_crash(
            SimBuilder::new(seed),
            move |env| async move {
                durable_link(&env)?;
                env.fs().remove_file(Path::new("/d/a"))
            },
            names,
        );
        assert_eq!(found.1, None, "seed {seed}");
        removals.insert(found.0);
    }
    assert_eq!(renames.len(), 2, "{renames:?}");
    assert_eq!(removals, BTreeSet::from([None, target.clone()]));
}

// ----- the executable bit -----

/// The executable bits of `/d/f` and `/d/g`.
async fn bits(env: SimEnv) -> io::Result<(Option<bool>, Option<bool>)> {
    let fs = env.fs();
    let f = fs.metadata(Path::new("/d/f"))?.executable;
    let g = fs.metadata(Path::new("/d/g"))?.executable;
    Ok((f, g))
}

/// Durable files `/d/f` and `/d/g`, with durable executable bits `f` and `g`.
fn durable_bits(env: &SimEnv, f: bool, g: bool) -> io::Result<()> {
    durable_file(env, b"f")?;
    let file = env
        .fs()
        .open(Path::new("/d/g"), &OpenOptions::create_new())?;
    file.sync_data()?;
    env.fs().set_executable(Path::new("/d/f"), f)?;
    env.fs().set_executable(Path::new("/d/g"), g)?;
    env.fs().sync_dir(Path::new("/d"))
}

#[test]
fn the_executable_bit_survives_a_crash_once_its_directory_is_synced() {
    for seed in 0..20 {
        let (_, found) = across_a_crash(
            SimBuilder::new(seed),
            |env| async move {
                durable_bits(&env, false, false)?;
                env.fs().set_executable(Path::new("/d/f"), true)?;
                env.fs().sync_dir(Path::new("/d"))
            },
            bits,
        );
        assert_eq!(found, (Some(true), Some(false)), "seed {seed}");
    }
}

#[test]
fn an_unsynced_executable_bit_may_have_any_value_it_had_since_its_directory_was_synced() {
    // Set and cleared since the sync: either value, and the other file is left alone.
    let mut outcomes = BTreeSet::new();
    for seed in 0..40 {
        let (_, found) = across_a_crash(
            SimBuilder::new(seed),
            |env| async move {
                durable_bits(&env, false, true)?;
                env.fs().set_executable(Path::new("/d/f"), true)?;
                env.fs().set_executable(Path::new("/d/f"), false)
            },
            bits,
        );
        assert_eq!(found.1, Some(true), "seed {seed}: the other file's bit");
        outcomes.insert(found.0);
    }
    assert_eq!(outcomes, BTreeSet::from([Some(false), Some(true)]));

    // A sync of another directory doesn't make it durable.
    let mut outcomes = BTreeSet::new();
    for seed in 0..40 {
        let (_, found) = across_a_crash(
            SimBuilder::new(seed),
            |env| async move {
                durable_bits(&env, false, false)?;
                env.fs().create_dir_all(Path::new("/e"))?;
                env.fs().sync_dir(Path::new("/"))?;
                env.fs().set_executable(Path::new("/d/f"), true)?;
                env.fs().sync_dir(Path::new("/e"))
            },
            bits,
        );
        outcomes.insert(found);
    }
    let expected = [(Some(false), Some(false)), (Some(true), Some(false))];
    assert_eq!(outcomes, BTreeSet::from(expected));

    // Always the same value since the sync: only that value.
    for seed in 0..20 {
        let (_, found) = across_a_crash(
            SimBuilder::new(seed),
            |env| async move {
                durable_bits(&env, true, false)?;
                env.fs().set_executable(Path::new("/d/f"), true)
            },
            bits,
        );
        assert_eq!(found, (Some(true), Some(false)), "seed {seed}");
    }
}

#[test]
fn a_new_file_made_executable_survives_whole_or_not_at_all() {
    let mut outcomes = BTreeSet::new();
    for seed in 0..60 {
        let (_, found) = across_a_crash(
            SimBuilder::new(seed),
            |env| async move {
                durable_dir(&env)?;
                let file = env
                    .fs()
                    .open(Path::new("/d/new"), &OpenOptions::create_new())?;
                file.sync_data()?;
                env.fs().set_executable(Path::new("/d/new"), true)
            },
            |env| async move {
                let found = env.fs().metadata(Path::new("/d/new"));
                Ok(found.ok().map(|found| found.executable))
            },
        );
        outcomes.insert(found);
    }
    let expected = [None, Some(Some(false)), Some(Some(true))];
    assert_eq!(outcomes, BTreeSet::from(expected));
}

// ----- private directories -----

/// Whether `/d/p` and `/d/q` are private.
async fn private_dirs(env: SimEnv) -> io::Result<(Option<bool>, Option<bool>)> {
    let fs = env.fs();
    let p = fs.metadata(Path::new("/d/p"))?.private;
    let q = fs.metadata(Path::new("/d/q"))?.private;
    Ok((p, q))
}

/// Durable directories `/d/p` and `/d/q`, neither private.
fn durable_open_dirs(env: &SimEnv) -> io::Result<()> {
    durable_dir(env)?;
    env.fs().create_dir_all(Path::new("/d/p"))?;
    env.fs().create_dir_all(Path::new("/d/q"))?;
    env.fs().sync_dir(Path::new("/d"))
}

#[test]
fn a_new_directory_is_not_private_until_it_is_made_so() {
    client(SimBuilder::new(1), |env| async move {
        durable_open_dirs(&env)?;
        assert_eq!(private_dirs(env.clone()).await?, (Some(false), Some(false)));
        env.fs().make_dir_private(Path::new("/d/p"))?;
        assert_eq!(private_dirs(env.clone()).await?, (Some(true), Some(false)));
        // It belongs to the directory: a new name keeps it.
        env.fs().rename(Path::new("/d/p"), Path::new("/d/moved"))?;
        let moved = env.fs().metadata(Path::new("/d/moved"))?;
        assert_eq!(moved.private, Some(true));
        Ok(())
    });
}

#[test]
fn a_private_directory_survives_a_crash_once_its_parent_is_synced() {
    for seed in 0..20 {
        let (_, found) = across_a_crash(
            SimBuilder::new(seed),
            |env| async move {
                durable_open_dirs(&env)?;
                env.fs().make_dir_private(Path::new("/d/p"))?;
                env.fs().sync_dir(Path::new("/d"))
            },
            private_dirs,
        );
        assert_eq!(found, (Some(true), Some(false)), "seed {seed}");
    }
}

#[test]
fn an_unsynced_private_directory_may_be_found_as_it_was() {
    let mut outcomes = BTreeSet::new();
    for seed in 0..40 {
        let (_, found) = across_a_crash(
            SimBuilder::new(seed),
            |env| async move {
                durable_open_dirs(&env)?;
                env.fs().make_dir_private(Path::new("/d/p"))
            },
            private_dirs,
        );
        assert_eq!(found.1, Some(false), "seed {seed}: the other directory");
        outcomes.insert(found.0);
    }
    assert_eq!(outcomes, BTreeSet::from([Some(false), Some(true)]));
}

#[test]
fn a_disk_without_modes_makes_no_directory_private() {
    client(SimBuilder::new(1).executable_bit(false), |env| async move {
        durable_open_dirs(&env)?;
        env.fs().make_dir_private(Path::new("/d/p"))?;
        assert_eq!(private_dirs(env.clone()).await?, (None, None));
        let err = env.fs().make_dir_private(Path::new("/d/f")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        Ok(())
    });
}

// ----- modification times -----

/// The modification times of the writes of a file at `granularity`: the first two in the
/// same second, the third in the next one; and the wall-clock time after the last.
fn write_times(granularity: Duration) -> (Vec<SystemTime>, SystemTime) {
    let seen = Rc::new(RefCell::new((Vec::new(), SystemTime::UNIX_EPOCH)));
    let out = seen.clone();
    let builder = SimBuilder::new(1).mtime_granularity(granularity);
    client(builder, move |env| async move {
        let file = env.fs().open(Path::new("/f"), &OpenOptions::create_new())?;
        for pause in [1_200, 300, 700] {
            tokio::time::sleep(Duration::from_millis(pause)).await;
            file.write_all_at(b"x", 0)?;
            out.borrow_mut().0.push(file.metadata()?.modified);
        }
        out.borrow_mut().1 = env.now();
        Ok(())
    });
    seen.borrow().clone()
}

#[test]
fn modified_is_the_wall_clock_rounded_down_to_the_granularity() {
    let second = Duration::from_secs(1);
    let (times, now) = write_times(second);
    assert_eq!(times[0], times[1], "two writes in the same second");
    assert_eq!(times[0], epoch() + second);
    assert_eq!(times[2], epoch() + 2 * second);
    assert!(times[2] <= now && now.duration_since(times[2]).unwrap() < second);

    let (times, now) = write_times(Duration::from_nanos(1));
    assert!(times[0] < times[1] && times[1] < times[2], "{times:?}");
    assert_eq!(times[2], now, "no rounding at 1 ns");
    assert!(times[0] >= epoch() + Duration::from_millis(1_200));

    // Zero counts as 1 ns.
    assert_eq!(write_times(Duration::ZERO).0, times);
}

#[test]
fn directories_and_links_get_rounded_times_too() {
    let second = Duration::from_secs(1);
    let builder = SimBuilder::new(1).mtime_granularity(second);
    client(builder, |env| async move {
        let fs = env.fs();
        tokio::time::sleep(Duration::from_millis(1_300)).await;
        fs.create_dir_all(Path::new("/d"))?;
        fs.symlink(Path::new("d"), Path::new("/link"))?;
        fs.open(Path::new("/d/f"), &OpenOptions::create_new())?;
        for path in ["/d", "/link", "/d/f"] {
            let modified = fs.metadata(Path::new(path))?.modified;
            assert_eq!(modified, epoch() + second, "{path}");
        }
        Ok(())
    });
}

#[test]
fn only_changes_to_the_content_move_modified() {
    client(SimBuilder::new(1), |env| async move {
        let fs = env.fs();
        let pause = || tokio::time::sleep(Duration::from_millis(10));
        let time = |path: &str| fs.metadata(Path::new(path)).map(|found| found.modified);
        fs.create_dir_all(Path::new("/d"))?;
        let created = time("/d")?;

        pause().await;
        let file = fs.open(Path::new("/d/f"), &OpenOptions::create_new())?;
        let made = time("/d/f")?;
        assert!(made > created);
        assert_eq!(time("/d")?, made, "a new entry changes its directory");

        // Writing moves the file's time, writing nothing doesn't, and the directory's
        // time stays.
        pause().await;
        file.write_all_at(b"data", 0)?;
        let written = time("/d/f")?;
        assert!(written > made);
        pause().await;
        file.write_all_at(b"", 2)?;
        assert_eq!(time("/d/f")?, written);
        assert_eq!(time("/d")?, made);
        pause().await;
        file.set_len(2)?;
        let cut = time("/d/f")?;
        assert!(cut > written);

        // Reading, syncing, renaming and the executable bit don't move the file's time.
        pause().await;
        let mut buf = [0; 2];
        file.read_exact_at(&mut buf, 0)?;
        file.sync_data()?;
        fs.set_executable(Path::new("/d/f"), true)?;
        fs.rename(Path::new("/d/f"), Path::new("/d/g"))?;
        assert_eq!(time("/d/g")?, cut);
        let renamed = time("/d")?;
        assert!(renamed > cut, "a rename changes the directory");

        // A link's time is when it was made.
        pause().await;
        fs.symlink(Path::new("g"), Path::new("/d/link"))?;
        let linked = time("/d/link")?;
        assert!(linked > renamed);
        assert_eq!(time("/d")?, linked);
        pause().await;
        fs.remove_file(Path::new("/d/link"))?;
        let removed = time("/d")?;
        assert!(removed > linked, "a removal changes the directory");

        // A rename into another directory changes both, and not the file.
        fs.create_dir_all(Path::new("/e"))?;
        pause().await;
        fs.rename(Path::new("/d/g"), Path::new("/e/g"))?;
        let moved = time("/d")?;
        assert!(moved > removed, "the directory it leaves");
        assert_eq!(time("/e")?, moved, "the directory it arrives in");
        assert_eq!(time("/e/g")?, cut);
        Ok(())
    });
}

/// Times that a script saw, for the test to compare with what a crash left.
type Times = Rc<RefCell<Vec<SystemTime>>>;

/// The modification time of the file at `path`, noted in `times`.
fn note(env: &SimEnv, times: &Times, path: &str) -> io::Result<()> {
    let modified = env.fs().metadata(Path::new(path))?.modified;
    times.borrow_mut().push(modified);
    Ok(())
}

#[test]
fn a_crash_keeps_the_time_of_a_file_whose_changes_were_all_synced() {
    for seed in 0..20 {
        let times = Times::default();
        let noted = times.clone();
        let (_, (content, after)) = across_a_crash(
            SimBuilder::new(seed),
            move |env| {
                let noted = noted.clone();
                async move {
                    let file = durable_file(&env, b"synced")?;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    file.write_all_at(b"SYNCED", 0)?;
                    file.sync_data()?;
                    note(&env, &noted, "/d/f")
                }
            },
            |env| async move {
                let after = env.fs().metadata(Path::new("/d/f"))?;
                Ok((read_all(&env, "/d/f")?, after.modified))
            },
        );
        assert_eq!(content, b"SYNCED", "seed {seed}");
        assert_eq!([after], times.borrow()[..], "seed {seed}");
    }
}

/// What a crash leaves of a file whose two overwrites, of the same length, weren't synced:
/// its content and metadata, and the modification times of its three versions.
fn overwritten(seed: u64) -> (Sim<'static>, (Vec<u8>, Metadata), Vec<SystemTime>) {
    let times = Times::default();
    let noted = times.clone();
    let (sim, found) = across_a_crash(
        SimBuilder::new(seed),
        move |env| {
            let noted = noted.clone();
            async move {
                let file = durable_file(&env, &[b's'; 300])?;
                note(&env, &noted, "/d/f")?;
                for version in *b"ab" {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    file.write_all_at(&[version; 300], 0)?;
                    note(&env, &noted, "/d/f")?;
                }
                Ok(())
            }
        },
        |env| async move {
            let content = read_all(&env, "/d/f")?;
            Ok((content, env.fs().metadata(Path::new("/d/f"))?))
        },
    );
    let versions = times.borrow().clone();
    (sim, found, versions)
}

#[test]
fn after_a_crash_a_file_has_any_time_it_had_since_its_last_sync() {
    let mut times = BTreeSet::new();
    let mut stale_content_with_the_latest_time = 0;
    for seed in 0..80 {
        let (sim, (content, found), versions) = overwritten(seed);
        assert!(
            versions.is_sorted() && versions[0] < versions[2],
            "{versions:?}"
        );
        let version = versions.iter().position(|&t| t == found.modified);
        let Some(version) = version else {
            panic!("seed {seed}: {:?}, not one of {versions:?}", found.modified);
        };
        assert_eq!(found.len, 300, "seed {seed}");
        assert!(
            b"sab".iter().any(|&b| content == [b; 300]),
            "seed {seed}: a whole version"
        );
        let reported = sim.trace().events().iter().any(|event| {
            event.detail.contains("power loss")
                && event.detail.contains(&format!("modified {version}/2"))
        });
        assert!(reported, "seed {seed}: the trace says which time was kept");
        times.insert(version);
        if version == 2 && content != [b'b'; 300] {
            stale_content_with_the_latest_time += 1;
        }
    }
    assert_eq!(times, BTreeSet::from([0, 1, 2]), "every time happens");
    assert!(
        stale_content_with_the_latest_time > 0,
        "the length and time a program saw, with other content"
    );
}

#[test]
fn a_directory_keeps_its_time_across_a_crash_even_when_its_entries_go_back() {
    let mut entries_seen = BTreeSet::new();
    for seed in 0..40 {
        let times = Times::default();
        let noted = times.clone();
        let (_, (entries, modified)) = across_a_crash(
            SimBuilder::new(seed),
            move |env| {
                let noted = noted.clone();
                async move {
                    durable_dir(&env)?;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    let new = Path::new("/d/new");
                    env.fs().open(new, &OpenOptions::create_new())?;
                    note(&env, &noted, "/d")
                }
            },
            |env| async move {
                let entries = env.fs().read_dir(Path::new("/d"))?.len();
                Ok((entries, env.fs().metadata(Path::new("/d"))?.modified))
            },
        );
        assert_eq!([modified], times.borrow()[..], "seed {seed}");
        entries_seen.insert(entries);
    }
    assert_eq!(entries_seen, BTreeSet::from([0, 1]));
}

// ----- faults and time -----

/// Runs `setup` on the host `h`, then sets `faults`, then returns what `probe` returns.
fn with_faults<S, SF, P, PF, T>(faults: DiskFaults, setup: S, probe: P) -> T
where
    S: Fn(SimEnv) -> SF + 'static,
    SF: Future<Output = io::Result<()>> + 'static,
    P: Fn(SimEnv) -> PF + 'static,
    PF: Future<Output = T> + 'static,
    T: 'static,
{
    let phase = Rc::new(Cell::new(0));
    let outcome: Rc<RefCell<Option<T>>> = Rc::new(RefCell::new(None));
    let (step, out) = (phase.clone(), outcome.clone());
    let (setup, probe) = (Rc::new(setup), Rc::new(probe));
    let mut sim = SimBuilder::new(1).epoch(epoch()).build();
    sim.host("h", move |env| {
        let (step, out) = (step.clone(), out.clone());
        let (setup, probe) = (setup.clone(), probe.clone());
        async move {
            setup(env.clone()).await?;
            step.set(1);
            while step.get() == 1 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            out.replace(Some(probe(env).await));
            std::future::pending().await
        }
    })
    .unwrap();
    step_until(&mut sim, || phase.get() == 1);
    sim.set_disk_faults("h", faults).unwrap();
    phase.set(2);
    step_until(&mut sim, || outcome.borrow().is_some());
    outcome.take().unwrap()
}

async fn file_and_link(env: SimEnv) -> io::Result<()> {
    durable_file(&env, b"content")?;
    env.fs().symlink(Path::new("f"), Path::new("/d/link"))?;
    env.fs().sync_dir(Path::new("/d"))
}

#[test]
fn reading_metadata_fails_under_read_faults_and_changing_it_under_write_faults() {
    let read_faults = DiskFaults {
        read_error: 1.0,
        ..DiskFaults::default()
    };
    let results = with_faults(read_faults, file_and_link, |env| async move {
        let fs = env.fs();
        let file = fs
            .open(Path::new("/d/f"), &OpenOptions::read_only())
            .unwrap();
        (
            fs.metadata(Path::new("/d/f")).is_err(),
            file.metadata().is_err(),
            fs.read_link(Path::new("/d/link")).is_err(),
            fs.symlink(Path::new("f"), Path::new("/d/other")).is_ok(),
            fs.set_executable(Path::new("/d/f"), true).is_ok(),
        )
    });
    assert_eq!(results, (true, true, true, true, true));

    let write_faults = DiskFaults {
        write_error: 1.0,
        ..DiskFaults::default()
    };
    let results = with_faults(write_faults, file_and_link, |env| async move {
        let fs = env.fs();
        (
            fs.symlink(Path::new("f"), Path::new("/d/other")).is_err(),
            fs.set_executable(Path::new("/d/f"), true).is_err(),
            // A failed change changes nothing.
            fs.metadata(Path::new("/d/other")).is_err(),
            fs.metadata(Path::new("/d/f")).unwrap().executable,
            fs.read_link(Path::new("/d/link")).is_ok(),
        )
    });
    assert_eq!(results, (true, true, true, Some(false), true));
}

#[test]
fn metadata_and_links_take_simulated_time() {
    let faults = DiskFaults {
        min_latency: Duration::from_millis(10),
        max_latency: Duration::from_millis(10),
        ..DiskFaults::default()
    };
    let took = with_faults(faults, file_and_link, |env| async move {
        let start = tokio::time::Instant::now();
        let fs = env.fs().clone();
        env.blocking(move || {
            let file = fs.open(Path::new("/d/f"), &OpenOptions::read_only())?;
            fs.metadata(Path::new("/d/f"))?;
            file.metadata()?;
            fs.read_link(Path::new("/d/link"))?;
            fs.symlink(Path::new("f"), Path::new("/d/other"))?;
            fs.set_executable(Path::new("/d/f"), true)
        })
        .await
        .unwrap();
        start.elapsed()
    });
    assert!(
        took >= Duration::from_millis(60) && took < Duration::from_millis(62),
        "six operations of 10 ms took {took:?}"
    );
}

#[test]
fn one_seed_gives_one_run_of_links_times_and_bits() {
    let run = |seed| {
        let (sim, found, _) = overwritten(seed);
        let (_, bits) = across_a_crash(
            SimBuilder::new(seed),
            |env| async move {
                file_and_link(env.clone()).await?;
                env.fs().set_executable(Path::new("/d/f"), true)?;
                env.fs().symlink(Path::new("f"), Path::new("/d/later"))
            },
            |env| async move {
                let bit = env.fs().metadata(Path::new("/d/f"))?.executable;
                Ok((bit, env.fs().read_link(Path::new("/d/later")).ok()))
            },
        );
        (sim.trace(), found, bits)
    };
    let (a, b) = (run(3), run(3));
    assert!(a == b, "the same seed, the same run");
    // A run this small has few choices, so two seeds may make the same ones; not all.
    let traces: BTreeSet<[u8; 32]> = (0..4).map(|seed| run(seed).0.digest()).collect();
    assert!(traces.len() > 1, "the seed decides");
}

/// The entries of a directory, each with its metadata.
type Listed = Vec<(std::ffi::OsString, Metadata)>;

/// A directory listed with the metadata of its entries is one operation of the disk: one
/// event in the trace, one latency; and what it gives is what the listing and the metadata
/// of each entry give.
#[test]
fn a_listing_with_metadata_is_one_operation() {
    let faults = DiskFaults {
        min_latency: Duration::from_millis(10),
        max_latency: Duration::from_millis(10),
        ..DiskFaults::default()
    };
    let mut sim = SimBuilder::new(5).epoch(epoch()).build();
    let found: Rc<RefCell<Option<(Listed, Listed, Duration)>>> = Rc::default();
    let out = found.clone();
    sim.client("c", move |env| async move {
        let fs = env.fs().clone();
        env.blocking(move || {
            fs.create_dir_all(Path::new("/d/sub"))?;
            for name in ["a", "b", "c"] {
                let file = fs.open(&Path::new("/d").join(name), &OpenOptions::create_new())?;
                file.write_all_at(name.as_bytes(), 0)?;
            }
            fs.symlink(Path::new("a"), Path::new("/d/link"))
        })
        .await?;
        let start = tokio::time::Instant::now();
        let fs = env.fs().clone();
        let listed = env
            .blocking(move || fs.read_dir_with_metadata(Path::new("/d")))
            .await?;
        let took = start.elapsed();
        let fs = env.fs().clone();
        let one_by_one = env
            .blocking(move || {
                fs.read_dir(Path::new("/d"))?
                    .into_iter()
                    .map(|entry| {
                        let found = fs.metadata(&Path::new("/d").join(&entry.name))?;
                        Ok((entry.name, found))
                    })
                    .collect::<io::Result<Vec<_>>>()
            })
            .await?;
        *out.borrow_mut() = Some((listed, one_by_one, took));
        Ok(())
    })
    .unwrap();
    sim.set_disk_faults("c", faults).unwrap();
    sim.run().unwrap();
    let (listed, one_by_one, took) = found.take().unwrap();
    assert_eq!(listed, one_by_one);
    let kinds: Vec<(&str, EntryKind)> = listed
        .iter()
        .map(|(name, found)| (name.to_str().unwrap(), found.kind))
        .collect();
    assert_eq!(
        kinds,
        [
            ("a", EntryKind::File),
            ("b", EntryKind::File),
            ("c", EntryKind::File),
            ("link", EntryKind::Symlink),
            ("sub", EntryKind::Dir),
        ]
    );
    assert_eq!(took, Duration::from_millis(10), "one operation");
    let events: Vec<String> = sim
        .trace()
        .events()
        .iter()
        .map(|event| event.detail.clone())
        .filter(|detail| detail.starts_with("read_dir_with_metadata "))
        .collect();
    assert_eq!(events, ["read_dir_with_metadata /d -> 5 entries"]);
}

/// A listing with metadata fails whole when the disk fails a read: a fault never leaves an
/// entry out.
#[test]
fn a_listing_with_metadata_fails_whole_on_a_fault() {
    let mut sim = SimBuilder::new(6).epoch(epoch()).build();
    let found: Rc<RefCell<Vec<io::Result<usize>>>> = Rc::default();
    let out = found.clone();
    sim.client("c", move |env| async move {
        let fs = env.fs().clone();
        env.blocking(move || {
            fs.create_dir_all(Path::new("/d"))?;
            for name in ["a", "b", "c"] {
                fs.open(&Path::new("/d").join(name), &OpenOptions::create_new())?;
            }
            Ok::<(), io::Error>(())
        })
        .await?;
        for _ in 0..40 {
            let fs = env.fs().clone();
            let listed = env
                .blocking(move || fs.read_dir_with_metadata(Path::new("/d")))
                .await;
            out.borrow_mut().push(listed.map(|listed| listed.len()));
        }
        Ok(())
    })
    .unwrap();
    let faults = DiskFaults {
        read_error: 0.3,
        ..DiskFaults::default()
    };
    sim.set_disk_faults("c", faults).unwrap();
    sim.run().unwrap();
    let found = found.take();
    assert!(found.iter().any(Result::is_err), "no fault in 40 tries");
    for listed in found.iter().flatten() {
        assert_eq!(*listed, 3, "a listing that succeeds is whole");
    }
}
