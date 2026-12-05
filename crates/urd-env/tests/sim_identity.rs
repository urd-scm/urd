//! Specification of what the simulation says of a host's boot (a power loss changes it,
//! and nothing else does) and of its files' ids (a file keeps its id across a crash, and no
//! two files ever share one). The behaviour every implementation shares is in the contract;
//! this is the simulation's own.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use urd_env::sim::{Sim, SimBuilder, SimEnv, Trace};
use urd_env::{Boot, Env, File, FileId, Fs, OpenOptions};

/// A tick of the simulation, for a host to run its software.
const A_MOMENT: Duration = Duration::from_millis(5);

#[test]
fn a_power_loss_changes_the_boot_and_nothing_else_does() {
    let boots: Rc<RefCell<Vec<Boot>>> = Rc::default();
    let lives: Rc<RefCell<Vec<SimEnv>>> = Rc::default();
    let exit = Rc::new(Cell::new(false));
    let (seen, kept, exiting) = (boots.clone(), lives.clone(), exit.clone());
    let mut sim = Sim::new(1);
    sim.host("h", move |env| {
        let first = env.boot().unwrap();
        seen.borrow_mut().push(first);
        kept.borrow_mut().push(env.clone());
        let exit = exiting.get();
        async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(env.boot().unwrap(), first, "later in the same life");
            if exit {
                return Ok(());
            }
            std::future::pending().await
        }
    })
    .unwrap();
    sim.run_for(A_MOMENT).unwrap();

    // A process restart.
    sim.restart("h").unwrap();
    sim.run_for(A_MOMENT).unwrap();
    // The software returns, and starts again.
    exit.set(true);
    sim.restart("h").unwrap();
    sim.run_for(A_MOMENT).unwrap();
    assert!(!sim.is_running("h").unwrap(), "the software returned");
    exit.set(false);
    sim.restart("h").unwrap();
    sim.run_for(A_MOMENT).unwrap();
    // Two power losses.
    for _ in 0..2 {
        sim.crash("h").unwrap();
        sim.restart("h").unwrap();
        sim.run_for(A_MOMENT).unwrap();
    }

    let boots = boots.borrow();
    assert_eq!(boots.len(), 6);
    let first = boots[0];
    assert_eq!(boots[1..4], [first; 3], "restarts and exits keep the boot");
    assert_ne!(boots[4], first, "a power loss");
    assert_ne!(boots[5], boots[4], "another power loss");
    assert_ne!(boots[5], first);

    // A process never outlives its boot: the environment of a past life has none.
    let err = lives.borrow()[3].boot().unwrap_err();
    assert_ne!(err.kind(), io::ErrorKind::Unsupported, "{err}");
}

/// The boot that each of `hosts`, and a client `c`, reads in a simulation of `seed`.
fn boots_of(seed: u64, hosts: &[&str]) -> BTreeMap<String, Boot> {
    let found: Rc<RefCell<BTreeMap<String, Boot>>> = Rc::default();
    let mut sim = Sim::new(seed);
    for &name in hosts {
        let found = found.clone();
        sim.host(name, move |env| {
            found
                .borrow_mut()
                .insert(name.to_owned(), env.boot().unwrap());
            std::future::pending()
        })
        .unwrap();
    }
    let into = found.clone();
    sim.client("c", move |env| async move {
        into.borrow_mut().insert("c".to_owned(), env.boot()?);
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    found.take()
}

#[test]
fn hosts_and_seeds_have_boots_of_their_own() {
    let boots = boots_of(1, &["a", "b"]);
    assert_eq!(boots.len(), 3);
    assert_ne!(boots["a"], boots["b"], "two hosts");
    assert_ne!(boots["a"], boots["c"], "a host and a client");
    assert_ne!(boots["b"], boots["c"]);

    assert_eq!(boots_of(1, &["a", "b"]), boots, "the same seed");
    assert_ne!(boots_of(2, &["a", "b"])["a"], boots["a"], "another seed");
    // A host's boot is its own: the other hosts don't change it.
    assert_eq!(boots_of(1, &["a"])["a"], boots["a"]);
}

#[test]
fn a_host_whose_system_cannot_tell_has_no_boot() {
    let errors: Rc<RefCell<Vec<io::ErrorKind>>> = Rc::default();
    let into = errors.clone();
    let mut sim = SimBuilder::new(1).boot_ids(false).build();
    sim.host("h", move |env| {
        into.borrow_mut().push(env.boot().unwrap_err().kind());
        std::future::pending()
    })
    .unwrap();
    sim.run_for(A_MOMENT).unwrap();
    sim.crash("h").unwrap();
    sim.restart("h").unwrap();
    sim.run_for(A_MOMENT).unwrap();
    assert_eq!(errors.take(), [io::ErrorKind::Unsupported; 2]);
}

/// The trace of a run whose host draws random numbers across a power loss, reading its
/// boot in between if `read_boot`, and the numbers it drew.
fn draws(read_boot: bool) -> (Trace, Vec<u64>) {
    let drawn: Rc<RefCell<Vec<u64>>> = Rc::default();
    let into = drawn.clone();
    let mut sim = Sim::new(9);
    sim.host("h", move |env| {
        let into = into.clone();
        async move {
            for _ in 0..3 {
                if read_boot {
                    env.boot()?;
                }
                into.borrow_mut().push(env.random_u64()?);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            std::future::pending().await
        }
    })
    .unwrap();
    sim.run_for(A_MOMENT).unwrap();
    sim.crash("h").unwrap();
    sim.restart("h").unwrap();
    sim.run_for(A_MOMENT).unwrap();
    let trace = sim.trace();
    (trace, drawn.take())
}

#[test]
fn reading_the_boot_draws_nothing_and_traces_nothing() {
    let (with, drawn) = draws(true);
    let (without, drawn_without) = draws(false);
    assert_eq!(drawn.len(), 6);
    assert_eq!(drawn, drawn_without, "the same random numbers");
    assert!(with == without, "the same trace");
}

// ----- file ids -----

/// Steps `sim` until `done`, and fails if the host `h` stops on the way.
fn step_until(sim: &mut Sim<'_>, done: impl Fn() -> bool) {
    while !done() {
        sim.step().unwrap();
        assert!(sim.is_running("h").unwrap(), "the host stopped");
    }
}

/// Runs `script` on the host `h` of a simulation of `seed`, cuts its power, boots it again,
/// and returns what `probe` finds then.
fn across_a_crash<T: 'static>(
    seed: u64,
    script: impl Fn(&SimEnv) -> io::Result<()> + 'static,
    probe: impl Fn(&SimEnv) -> io::Result<T> + 'static,
) -> T {
    let lives = Rc::new(Cell::new(0));
    let done = Rc::new(Cell::new(false));
    let found: Rc<RefCell<Option<T>>> = Rc::default();
    let (script, probe) = (Rc::new(script), Rc::new(probe));
    let (count, flag, out) = (lives.clone(), done.clone(), found.clone());
    let mut sim = Sim::new(seed);
    sim.host("h", move |env| {
        count.set(count.get() + 1);
        let life = count.get();
        let (script, probe) = (script.clone(), probe.clone());
        let (flag, out) = (flag.clone(), out.clone());
        async move {
            if life == 1 {
                script(&env)?;
                flag.set(true);
            } else {
                out.replace(Some(probe(&env)?));
            }
            std::future::pending().await
        }
    })
    .unwrap();
    step_until(&mut sim, || done.get());
    sim.crash("h").unwrap();
    sim.restart("h").unwrap();
    step_until(&mut sim, || found.borrow().is_some());
    found.take().unwrap()
}

fn id_of(env: &SimEnv, path: &str) -> io::Result<Option<FileId>> {
    Ok(env.fs().metadata(Path::new(path))?.id)
}

/// Creates the file at `path`, holding `content`, synced.
fn write_synced(env: &SimEnv, path: &str, content: &[u8]) -> io::Result<()> {
    let file = env.fs().open(Path::new(path), &OpenOptions::create_new())?;
    file.write_all_at(content, 0)?;
    file.sync_data()
}

#[test]
fn a_file_that_survives_a_crash_keeps_its_id() {
    for seed in 0..10 {
        let before: Rc<RefCell<Vec<Option<FileId>>>> = Rc::default();
        let noted = before.clone();
        let after = across_a_crash(
            seed,
            move |env| {
                env.fs().create_dir_all(Path::new("/d"))?;
                write_synced(env, "/d/f", b"content")?;
                // Not synced since: a crash may undo the rename, never lose the file.
                env.fs().sync_dir(Path::new("/d"))?;
                env.fs().rename(Path::new("/d/f"), Path::new("/d/g"))?;
                let ids = [id_of(env, "/"), id_of(env, "/d"), id_of(env, "/d/g")];
                noted
                    .borrow_mut()
                    .extend(ids.into_iter().map(Result::unwrap));
                Ok(())
            },
            |env| {
                let name = if env.fs().metadata(Path::new("/d/g")).is_ok() {
                    "/d/g"
                } else {
                    "/d/f"
                };
                Ok(vec![id_of(env, "/")?, id_of(env, "/d")?, id_of(env, name)?])
            },
        );
        assert!(after.iter().all(Option::is_some), "seed {seed}: {after:?}");
        assert_eq!(after, before.take(), "seed {seed}");
    }
}

#[test]
fn a_name_whose_file_a_crash_lost_goes_to_a_new_file_with_another_id() {
    let (mut kept, mut lost) = (0, 0);
    for seed in 0..40 {
        let before: Rc<Cell<Option<FileId>>> = Rc::default();
        let noted = before.clone();
        let (survived, after) = across_a_crash(
            seed,
            move |env| {
                env.fs().create_dir_all(Path::new("/d"))?;
                env.fs().sync_dir(Path::new("/"))?;
                // Its data synced, not its name.
                write_synced(env, "/d/f", b"lost?")?;
                noted.set(id_of(env, "/d/f")?);
                Ok(())
            },
            |env| {
                let survived = env.fs().metadata(Path::new("/d/f")).is_ok();
                if !survived {
                    write_synced(env, "/d/f", b"new")?;
                }
                Ok((survived, id_of(env, "/d/f")?))
            },
        );
        let before = before.get();
        assert!(before.is_some() && after.is_some(), "seed {seed}");
        if survived {
            kept += 1;
            assert_eq!(after, before, "seed {seed}: the same file");
        } else {
            lost += 1;
            assert_ne!(after, before, "seed {seed}: another file");
        }
    }
    assert!(kept > 0 && lost > 0, "kept {kept}, lost {lost}");
}

#[test]
fn ids_are_never_given_again_and_never_shared_by_two_hosts() {
    let ids: Rc<RefCell<BTreeMap<String, Vec<FileId>>>> = Rc::default();
    let mut sim = Sim::new(1);
    for name in ["a", "b"] {
        let ids = ids.clone();
        sim.client(name, move |env| async move {
            let mut seen = Vec::new();
            for _ in 0..3 {
                write_synced(&env, "/f", b"again")?;
                seen.push(id_of(&env, "/f")?.unwrap());
                env.fs().remove_file(Path::new("/f"))?;
            }
            seen.push(id_of(&env, "/")?.unwrap());
            ids.borrow_mut().insert(name.to_owned(), seen);
            Ok(())
        })
        .unwrap();
    }
    sim.run().unwrap();
    let ids = ids.take();
    let all: BTreeSet<FileId> = ids.values().flatten().copied().collect();
    assert_eq!(all.len(), 8, "{ids:?}");
}
