//! Specification of the simulated disk: what survives a crash, and the faults it injects.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use urd_env::sim::{CrashMode, DiskFaults, SECTOR_SIZE, Sim, SimEnv, SimError, SimFile, SimRng};
use urd_env::{Env, File, Fs, OpenOptions};

/// Runs `script` once on the host `h` of a simulation, then crashes the host and returns the
/// simulation, to look at what its disk kept.
fn crash_after<F, Fut>(seed: u64, faults: DiskFaults, script: F) -> Sim<'static>
where
    F: Fn(SimEnv) -> Fut + 'static,
    Fut: Future<Output = io::Result<()>> + 'static,
{
    let mut sim = run_on_host(seed, faults, script);
    sim.crash("h").unwrap();
    sim
}

/// Runs `script` once on the host `h` of a simulation, and returns the simulation when the
/// script is done. Later boots of the host do nothing.
fn run_on_host<F, Fut>(seed: u64, faults: DiskFaults, script: F) -> Sim<'static>
where
    F: Fn(SimEnv) -> Fut + 'static,
    Fut: Future<Output = io::Result<()>> + 'static,
{
    let done = Rc::new(Cell::new(false));
    let flag = done.clone();
    let script = Rc::new(script);
    let mut sim = Sim::new(seed);
    sim.host("h", move |env| {
        let flag = flag.clone();
        let script = script.clone();
        async move {
            if !flag.get() {
                script(env).await?;
                flag.set(true);
            }
            std::future::pending().await
        }
    })
    .unwrap();
    sim.set_disk_faults("h", faults).unwrap();
    while !done.get() {
        sim.step().unwrap();
    }
    sim
}

fn read(sim: &Sim<'_>, path: &str) -> Option<Vec<u8>> {
    sim.read_file("h", Path::new(path)).unwrap()
}

/// A directory `/d` and an empty file `/d/log`, both durable.
fn durable_empty_log(env: &SimEnv) -> io::Result<SimFile> {
    let fs = env.fs();
    fs.create_dir_all(Path::new("/d"))?;
    fs.sync_dir(Path::new("/"))?;
    let file = fs.open(Path::new("/d/log"), &OpenOptions::create())?;
    file.sync_data()?;
    fs.sync_dir(Path::new("/d"))?;
    Ok(file)
}

#[test]
fn synced_data_and_entries_survive_a_crash() {
    for seed in 0..20 {
        let sim = crash_after(seed, DiskFaults::default(), |env| async move {
            let file = durable_empty_log(&env)?;
            file.write_all_at(b"durable", 0)?;
            file.sync_data()?;
            Ok(())
        });
        assert_eq!(read(&sim, "/d/log").unwrap(), b"durable");
    }
}

#[test]
fn a_copy_is_durable_as_a_file_written_is() {
    // Its bytes once synced, its name once its directory is; before, a crash may lose them.
    let mut lost = 0;
    for seed in 0..40 {
        let sim = crash_after(seed, DiskFaults::default(), |env| async move {
            let fs = env.fs();
            let log = durable_empty_log(&env)?;
            log.write_all_at(b"original", 0)?;
            log.sync_data()?;
            fs.copy_file(Path::new("/d/log"), Path::new("/d/synced"))?;
            fs.open(Path::new("/d/synced"), &OpenOptions::read_write())?
                .sync_data()?;
            fs.sync_dir(Path::new("/d"))?;
            fs.copy_file(Path::new("/d/log"), Path::new("/d/unsynced"))?;
            Ok(())
        });
        assert_eq!(read(&sim, "/d/synced").unwrap(), b"original");
        lost += usize::from(read(&sim, "/d/unsynced").as_deref() != Some(b"original"));
    }
    assert!(lost > 0, "a crash never lost a copy left unsynced");
}

#[test]
fn a_sync_in_blocking_work_is_durable_only_once_it_has_returned() {
    // A sync takes its time, and a crash meanwhile may lose what it syncs; once it has
    // returned, never. A sync outside blocking work counts at once (see above).
    let faults = DiskFaults {
        min_sync_latency: Duration::from_millis(50),
        max_sync_latency: Duration::from_millis(50),
        ..DiskFaults::default()
    };
    let mut lost = 0;
    for seed in 0..40 {
        for crash_at in [Duration::from_millis(20), Duration::from_millis(80)] {
            let mut sim = Sim::new(seed);
            sim.host("h", |env| async move {
                let file = durable_empty_log(&env)?;
                env.blocking(move || {
                    file.write_all_at(b"data", 0)?;
                    file.sync_data()
                })
                .await?;
                std::future::pending().await
            })
            .unwrap();
            sim.set_disk_faults("h", faults.clone()).unwrap();
            sim.run_for(crash_at).unwrap();
            sim.crash("h").unwrap();
            let kept = read(&sim, "/d/log").unwrap();
            if crash_at < Duration::from_millis(50) {
                // Lost, the file may still have grown, with zeros (see below).
                let synced = kept == b"data";
                assert!(
                    synced || kept.is_empty() || kept == [0; 4],
                    "seed {seed}: {kept:?}"
                );
                lost += usize::from(!synced);
            } else {
                assert_eq!(kept, b"data", "seed {seed}");
            }
        }
    }
    assert!(lost > 0, "a crash during a sync never lost anything");
}

#[test]
fn a_sync_of_the_file_system_in_blocking_work_is_durable_only_once_it_has_returned() {
    // As a sync of one file: what it covers may be lost while it runs, never once it has
    // returned. It covers a new file whose directory was never synced, too.
    let faults = DiskFaults {
        min_sync_latency: Duration::from_millis(50),
        max_sync_latency: Duration::from_millis(50),
        ..DiskFaults::default()
    };
    let mut lost = 0;
    for seed in 0..40 {
        for crash_at in [Duration::from_millis(20), Duration::from_millis(80)] {
            let mut sim = Sim::new(seed);
            sim.host("h", |env| async move {
                let file = durable_empty_log(&env)?;
                let fs = env.fs().clone();
                env.blocking(move || {
                    file.write_all_at(b"data", 0)?;
                    let new = fs.open(Path::new("/d/new"), &OpenOptions::create_new())?;
                    new.write_all_at(b"new", 0)?;
                    fs.sync_fs(Path::new("/d"))
                })
                .await?;
                std::future::pending().await
            })
            .unwrap();
            sim.set_disk_faults("h", faults.clone()).unwrap();
            sim.run_for(crash_at).unwrap();
            sim.crash("h").unwrap();
            let (log, new) = (read(&sim, "/d/log").unwrap(), read(&sim, "/d/new"));
            if crash_at < Duration::from_millis(50) {
                lost += usize::from(log != b"data" || new.as_deref() != Some(b"new"));
            } else {
                assert_eq!(log, b"data", "seed {seed}");
                assert_eq!(new.as_deref(), Some(&b"new"[..]), "seed {seed}");
            }
        }
    }
    assert!(lost > 0, "a crash during a sync never lost anything");
}

/// The disk events of the host `h` that name `what`.
fn events_of(sim: &Sim<'_>, what: &str) -> Vec<String> {
    sim.trace()
        .events()
        .iter()
        .filter(|event| event.host == "h" && event.detail.starts_with(what))
        .map(|event| event.detail.clone())
        .collect()
}

#[test]
fn a_sync_of_the_file_system_is_traced_and_fails_as_a_sync_does() {
    let script = |env: SimEnv| async move {
        durable_empty_log(&env)?;
        let found = env.fs().sync_fs(Path::new("/d/log"));
        assert!(found.is_ok(), "{found:?}");
        Ok(())
    };
    let sim = run_on_host(1, DiskFaults::default(), script);
    assert_eq!(events_of(&sim, "sync_fs"), ["sync_fs /d/log -> ok"]);

    // A failed sync makes nothing durable: the write before it may be lost.
    let failing = DiskFaults {
        sync_error: 1.0,
        ..DiskFaults::default()
    };
    let mut lost = 0;
    for seed in 0..40 {
        let sim = crash_after(seed, failing.clone(), |env| async move {
            let file = env.fs().open(Path::new("/log"), &OpenOptions::create())?;
            file.write_all_at(b"data", 0)?;
            let err = env.fs().sync_fs(Path::new("/log")).unwrap_err();
            assert_eq!(err.to_string(), "injected sync fault");
            Ok(())
        });
        lost += usize::from(read(&sim, "/log").as_deref() != Some(b"data"));
    }
    assert!(lost > 0, "a failed sync of the file system kept everything");
}

#[test]
fn a_sync_of_the_file_system_is_unsupported_where_the_option_says() {
    let mut sim = urd_env::sim::SimBuilder::new(1).sync_fs(false).build();
    sim.client("h", |env| async move {
        let fs = env.fs();
        fs.create_dir_all(Path::new("/d"))?;
        for path in ["/d", "/missing"] {
            let err = fs.sync_fs(Path::new(path)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{path}");
        }
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    let traced = events_of(&sim, "sync_fs");
    assert_eq!(traced.len(), 2, "{traced:?}");
    assert!(
        traced[0].starts_with("sync_fs /d -> Unsupported"),
        "{traced:?}"
    );
}

const WRITE_LEN: usize = 700;
const WRITES: usize = 4;

fn block(i: usize) -> Vec<u8> {
    vec![b'a' + u8::try_from(i).unwrap(); WRITE_LEN]
}

async fn unsynced_appends(env: SimEnv) -> io::Result<()> {
    let file = durable_empty_log(&env)?;
    for i in 0..WRITES {
        file.write_all_at(&block(i), (i * WRITE_LEN) as u64)?;
    }
    Ok(())
}

#[test]
fn unsynced_writes_survive_as_a_prefix_torn_at_a_sector_boundary() {
    let full: Vec<u8> = (0..WRITES).flat_map(block).collect();
    let whole: BTreeSet<usize> = (0..=WRITES).map(|i| i * WRITE_LEN).collect();
    // The sector boundaries strictly inside a write.
    let sector = usize::try_from(SECTOR_SIZE).unwrap();
    let torn: BTreeSet<usize> = (1..full.len().div_ceil(sector))
        .map(|i| i * sector)
        .filter(|b| !whole.contains(b))
        .collect();

    let mut seen = BTreeSet::new();
    for seed in 0..300 {
        let sim = crash_after(seed, DiskFaults::default(), unsynced_appends);
        let kept = read(&sim, "/d/log").unwrap();
        // A prefix of the writes, maybe followed by a zero tail (see below).
        let len = kept.iter().zip(&full).take_while(|(a, b)| a == b).count();
        assert!(
            kept[len..].iter().all(|&b| b == 0) && kept.len() <= full.len(),
            "seed {seed}: a prefix of the writes, then zeros"
        );
        assert!(
            whole.contains(&len) || torn.contains(&len),
            "seed {seed}: cut at {len}, neither between writes nor at a sector boundary"
        );
        seen.insert(len);
    }
    assert!(whole.is_subset(&seen), "every prefix happens: {seen:?}");
    assert!(!seen.is_disjoint(&torn), "some writes are torn: {seen:?}");
}

#[test]
fn any_subset_of_unsynced_writes_survives_in_the_harder_mode() {
    let faults = DiskFaults {
        crash_mode: CrashMode::AnySubset,
        ..DiskFaults::default()
    };
    let sector = usize::try_from(SECTOR_SIZE).unwrap();
    let mut holes = 0;
    for seed in 0..200 {
        let sim = crash_after(seed, faults.clone(), unsynced_appends);
        let kept = read(&sim, "/d/log").unwrap();
        let mut zero_before_data = false;
        let mut saw_zero_block = false;
        for i in 0..WRITES {
            let start = i * WRITE_LEN;
            let end = (start + WRITE_LEN).min(kept.len());
            if start >= end {
                continue;
            }
            let part = &kept[start..end];
            // Each write is there whole, missing, or cut at a sector boundary.
            let cut = part
                .iter()
                .position(|&b| b != block(i)[0])
                .unwrap_or(part.len());
            assert!(
                part[cut..].iter().all(|&b| b == 0),
                "seed {seed}: write {i} is not its bytes then zeros"
            );
            assert!(
                cut == 0 || cut == part.len() || (start + cut).is_multiple_of(sector),
                "seed {seed}: write {i} cut at {}, not a sector boundary",
                start + cut
            );
            if cut == 0 {
                saw_zero_block = true;
            } else if saw_zero_block {
                zero_before_data = true;
            }
        }
        holes += usize::from(zero_before_data);
    }
    assert!(
        holes > 0,
        "a later write survives where an earlier one doesn't"
    );
}

const SYNCED: [u8; 300] = [b's'; 300];

/// Synced bytes, then unsynced appends after them.
async fn synced_then_unsynced_appends(env: SimEnv) -> io::Result<()> {
    let file = durable_empty_log(&env)?;
    file.write_all_at(&SYNCED, 0)?;
    file.sync_data()?;
    for i in 0..WRITES {
        file.write_all_at(&block(i), (SYNCED.len() + i * WRITE_LEN) as u64)?;
    }
    Ok(())
}

#[test]
fn a_crash_may_leave_the_length_ahead_of_the_data_with_zeros_after_it() {
    // Some file systems make a file's new length durable before its data: after a crash,
    // the file may be longer than what survived of its writes, with zeros in the rest. Its
    // length is still one that its writes gave it, in order, or a sector boundary inside the
    // last of them.
    let ends: Vec<usize> = (0..=WRITES).map(|i| SYNCED.len() + i * WRITE_LEN).collect();
    let sector = usize::try_from(SECTOR_SIZE).unwrap();
    let crashes = 300;
    for mode in MODES {
        let faults = DiskFaults {
            crash_mode: mode,
            ..DiskFaults::default()
        };
        let mut tails = 0;
        for seed in 0..crashes {
            let sim = crash_after(seed, faults.clone(), synced_then_unsynced_appends);
            let kept = read(&sim, "/d/log").unwrap();
            assert!(
                kept.len() >= SYNCED.len() && kept[..SYNCED.len()] == SYNCED,
                "{mode:?}, seed {seed}: the synced bytes, as they were"
            );
            assert!(
                kept.len() <= ends[WRITES]
                    && (ends.contains(&kept.len()) || kept.len().is_multiple_of(sector)),
                "{mode:?}, seed {seed}: a length of {}, that no write gave",
                kept.len()
            );
            // The writes whose change of length survived: those that start before the end.
            let lengths = ends[..WRITES]
                .iter()
                .filter(|&&start| start < kept.len())
                .count();
            assert!(
                power_loss(&sim).contains(&format!("lengths of {lengths}/{WRITES}")),
                "{mode:?}, seed {seed}: the trace says how many lengths survived: {}",
                power_loss(&sim)
            );
            // Every byte written is not zero, so what survived ends at the last byte that
            // is not zero, and only zeros can follow it.
            let survived = kept.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            tails += u64::from(survived < kept.len());
        }
        assert!(
            0 < tails && tails < crashes,
            "{mode:?}: {tails} zero tails in {crashes} crashes"
        );
    }
}

#[test]
fn a_crash_changes_nothing_of_a_file_whose_operations_were_all_synced() {
    for mode in MODES {
        let faults = DiskFaults {
            crash_mode: mode,
            ..DiskFaults::default()
        };
        for seed in 0..200 {
            let sim = crash_after(seed, faults.clone(), |env| async move {
                let file = durable_empty_log(&env)?;
                file.write_all_at(&SYNCED, 0)?;
                file.sync_data()
            });
            assert_eq!(
                read(&sim, "/d/log").unwrap(),
                SYNCED,
                "{mode:?}, seed {seed}"
            );
            let detail = power_loss(&sim);
            assert!(!detail.contains("node"), "{mode:?}, seed {seed}: {detail}");
        }
    }
}

#[test]
fn a_new_file_needs_its_directory_synced() {
    let mut outcomes = BTreeSet::new();
    for seed in 0..60 {
        let sim = crash_after(seed, DiskFaults::default(), |env| async move {
            let fs = env.fs();
            fs.create_dir_all(Path::new("/d"))?;
            fs.sync_dir(Path::new("/"))?;
            let file = fs.open(Path::new("/d/new"), &OpenOptions::create_new())?;
            file.write_all_at(b"data", 0)?;
            file.sync_data()?;
            Ok(())
        });
        let kept = read(&sim, "/d/new");
        assert!(matches!(kept.as_deref(), None | Some(b"data")), "{kept:?}");
        outcomes.insert(kept);
    }
    assert_eq!(
        outcomes.len(),
        2,
        "the file sometimes vanishes: {outcomes:?}"
    );

    for seed in 0..20 {
        let sim = crash_after(seed, DiskFaults::default(), |env| async move {
            let fs = env.fs();
            fs.create_dir_all(Path::new("/d"))?;
            fs.sync_dir(Path::new("/"))?;
            let file = fs.open(Path::new("/d/new"), &OpenOptions::create_new())?;
            file.write_all_at(b"data", 0)?;
            file.sync_data()?;
            fs.sync_dir(Path::new("/d"))?;
            Ok(())
        });
        assert_eq!(read(&sim, "/d/new").unwrap(), b"data", "seed {seed}");
    }
}

fn two_durable_files(env: &SimEnv) -> io::Result<()> {
    let fs = env.fs();
    fs.create_dir_all(Path::new("/d"))?;
    fs.sync_dir(Path::new("/"))?;
    for (name, content) in [("/d/a", b"A"), ("/d/b", b"B")] {
        let file = fs.open(Path::new(name), &OpenOptions::create_new())?;
        file.write_all_at(content, 0)?;
        file.sync_data()?;
    }
    fs.sync_dir(Path::new("/d"))
}

#[test]
fn an_unsynced_rename_may_be_undone_but_never_half_done() {
    let mut outcomes = BTreeSet::new();
    for seed in 0..60 {
        let sim = crash_after(seed, DiskFaults::default(), |env| async move {
            two_durable_files(&env)?;
            env.fs().rename(Path::new("/d/b"), Path::new("/d/a"))
        });
        let state = (read(&sim, "/d/a"), read(&sim, "/d/b"));
        let undone = (Some(b"A".to_vec()), Some(b"B".to_vec()));
        let done = (Some(b"B".to_vec()), None);
        assert!(state == undone || state == done, "seed {seed}: {state:?}");
        outcomes.insert(state);
    }
    assert_eq!(outcomes.len(), 2, "{outcomes:?}");

    for seed in 0..20 {
        let sim = crash_after(seed, DiskFaults::default(), |env| async move {
            two_durable_files(&env)?;
            env.fs().rename(Path::new("/d/b"), Path::new("/d/a"))?;
            env.fs().sync_dir(Path::new("/d"))
        });
        assert_eq!(read(&sim, "/d/a").unwrap(), b"B");
        assert_eq!(read(&sim, "/d/b"), None);
    }
}

#[test]
fn an_unsynced_truncation_may_be_undone() {
    let mut lengths = BTreeSet::new();
    for seed in 0..40 {
        let sim = crash_after(seed, DiskFaults::default(), |env| async move {
            let file = durable_empty_log(&env)?;
            file.write_all_at(&[7; 1000], 0)?;
            file.sync_data()?;
            file.set_len(10)
        });
        let kept = read(&sim, "/d/log").unwrap();
        assert!(kept.iter().all(|&b| b == 7));
        lengths.insert(kept.len());
    }
    assert_eq!(lengths, BTreeSet::from([10, 1000]));
}

#[test]
fn a_restart_without_a_crash_keeps_unsynced_writes() {
    let mut sim = run_on_host(1, DiskFaults::default(), |env| async move {
        let file = durable_empty_log(&env)?;
        file.write_all_at(b"in the page cache", 0)
    });
    sim.restart("h").unwrap();
    sim.run_for(Duration::from_millis(10)).unwrap();
    assert_eq!(read(&sim, "/d/log").unwrap(), b"in the page cache");
}

#[test]
fn hosts_have_their_own_disks() {
    let mut sim = Sim::new(1);
    sim.client("a", |env| async move {
        let file = env.fs().open(Path::new("/f"), &OpenOptions::create())?;
        file.write_all_at(b"mine", 0)
    })
    .unwrap();
    sim.client("b", |env| async move {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let err = env
            .fs()
            .open(Path::new("/f"), &OpenOptions::read_only())
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    assert_eq!(
        sim.read_file("a", Path::new("/f")).unwrap().unwrap(),
        b"mine"
    );
    assert_eq!(sim.read_file("b", Path::new("/f")).unwrap(), None);
    assert!(matches!(
        sim.read_file("nobody", Path::new("/f")),
        Err(SimError::UnknownHost(_))
    ));
}

#[test]
fn a_handle_from_before_a_crash_is_refused() {
    let kept: Rc<RefCell<Option<(SimEnv, SimFile)>>> = Rc::default();
    let stash = kept.clone();
    let mut sim = run_on_host(1, DiskFaults::default(), move |env| {
        let stash = stash.clone();
        async move {
            let file = durable_empty_log(&env)?;
            stash.replace(Some((env, file)));
            Ok(())
        }
    });
    sim.crash("h").unwrap();
    sim.restart("h").unwrap();
    sim.run_for(Duration::from_millis(10)).unwrap();

    let (env, file) = kept.take().unwrap();
    assert!(file.write_all_at(b"late", 0).is_err());
    assert!(
        env.fs()
            .open(Path::new("/d/log"), &OpenOptions::read_only())
            .is_err()
    );
    assert_eq!(read(&sim, "/d/log").unwrap(), b"");
}

/// Runs `setup` on host `h`, then sets `faults`, then runs `probe` and returns its result.
fn with_faults_after_setup<S, SF, P, PF, T>(faults: DiskFaults, setup: S, probe: P) -> T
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
    let mut sim = Sim::new(1);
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
    while phase.get() == 0 {
        sim.step().unwrap();
    }
    sim.set_disk_faults("h", faults).unwrap();
    phase.set(2);
    while outcome.borrow().is_none() {
        sim.step().unwrap();
    }
    outcome.take().unwrap()
}

async fn setup_file(env: SimEnv) -> io::Result<()> {
    let file = durable_empty_log(&env)?;
    file.write_all_at(b"content", 0)?;
    file.sync_data()
}

fn open_log(env: &SimEnv) -> SimFile {
    env.fs()
        .open(Path::new("/d/log"), &OpenOptions::read_write())
        .unwrap()
}

#[test]
fn injected_faults_fail_the_operations_they_target() {
    let always = |kind: &str| match kind {
        "read" => DiskFaults {
            read_error: 1.0,
            ..DiskFaults::default()
        },
        "write" => DiskFaults {
            write_error: 1.0,
            ..DiskFaults::default()
        },
        _ => DiskFaults {
            sync_error: 1.0,
            ..DiskFaults::default()
        },
    };

    let results = with_faults_after_setup(always("read"), setup_file, |env| async move {
        let file = open_log(&env);
        let mut buf = [0; 7];
        (
            file.read_at(&mut buf, 0).is_err(),
            env.fs().read_dir(Path::new("/d")).is_err(),
            file.write_all_at(b"x", 0).is_ok(),
            file.sync_data().is_ok(),
        )
    });
    assert_eq!(
        results,
        (true, true, true, true),
        "reads fail, the rest works"
    );

    let results = with_faults_after_setup(always("write"), setup_file, |env| async move {
        let file = open_log(&env);
        let mut buf = [0; 7];
        let fs = env.fs();
        (
            file.write_all_at(b"x", 0).is_err(),
            file.set_len(0).is_err(),
            fs.open(Path::new("/d/other"), &OpenOptions::create())
                .is_err(),
            fs.rename(Path::new("/d/log"), Path::new("/d/moved"))
                .is_err(),
            file.read_exact_at(&mut buf, 0).is_ok() && &buf == b"content",
            file.sync_data().is_ok(),
        )
    });
    assert_eq!(results, (true, true, true, true, true, true));

    let results = with_faults_after_setup(always("sync"), setup_file, |env| async move {
        let file = open_log(&env);
        (
            file.sync_data().is_err(),
            env.fs().sync_dir(Path::new("/d")).is_err(),
            file.write_all_at(b"x", 0).is_ok(),
        )
    });
    assert_eq!(results, (true, true, true));

    // A rate between the extremes fails some operations, as the seed decides.
    let failures = with_faults_after_setup(
        DiskFaults {
            write_error: 0.5,
            ..DiskFaults::default()
        },
        setup_file,
        |env| async move {
            let file = open_log(&env);
            (0..200)
                .filter(|_| file.write_all_at(b"x", 0).is_err())
                .count()
        },
    );
    assert!((60..140).contains(&failures), "{failures} of 200");
}

#[test]
fn a_full_disk_refuses_to_grow() {
    let faults = DiskFaults {
        capacity: Some(1000),
        ..DiskFaults::default()
    };
    run_on_host(1, faults, |env| async move {
        let file = durable_empty_log(&env)?;
        file.write_all_at(&[1; 600], 0)?;
        let err = file.write_all_at(&[2; 600], 600).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        let err = file.set_len(2000).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        // Overwriting and shrinking take no new space.
        file.write_all_at(&[3; 600], 0)?;
        file.set_len(100)?;
        file.write_all_at(&[4; 900], 100)?;
        assert_eq!(file.len()?, 1000);
        Ok(())
    });
}

#[test]
fn disk_operations_take_simulated_time() {
    let faults = DiskFaults {
        min_latency: Duration::from_millis(10),
        max_latency: Duration::from_millis(10),
        min_sync_latency: Duration::from_millis(40),
        max_sync_latency: Duration::from_millis(40),
        ..DiskFaults::default()
    };
    let took = Rc::new(Cell::new(Duration::ZERO));
    let out = took.clone();
    run_on_host(1, faults, move |env| {
        let out = out.clone();
        async move {
            let start = tokio::time::Instant::now();
            let fs = env.fs().clone();
            env.blocking(move || {
                let file = fs.open(Path::new("/f"), &OpenOptions::create())?;
                file.write_all_at(b"x", 0)?;
                file.sync_data()
            })
            .await?;
            out.set(start.elapsed());
            Ok(())
        }
    });
    let took = took.get();
    assert!(
        took >= Duration::from_millis(60) && took < Duration::from_millis(62),
        "two operations of 10 ms and a sync of 40 ms took {took:?}"
    );
}

#[test]
fn corruption_flips_one_durable_byte() {
    let original: Vec<u8> = (0..=255).collect();
    let mut offsets = BTreeSet::new();
    for seed in 0..20 {
        let content = original.clone();
        let mut sim = crash_after(seed, DiskFaults::default(), move |env| {
            let content = content.clone();
            async move {
                let file = durable_empty_log(&env)?;
                file.write_all_at(&content, 0)?;
                file.sync_data()
            }
        });
        let offset = sim.corrupt("h", Path::new("/d/log")).unwrap().unwrap();
        let damaged = read(&sim, "/d/log").unwrap();
        let differ: Vec<usize> = (0..original.len())
            .filter(|&i| damaged[i] != original[i])
            .collect();
        assert_eq!(differ, [usize::try_from(offset).unwrap()]);
        offsets.insert(offset);
    }
    assert!(offsets.len() > 10, "the seed picks the byte: {offsets:?}");

    let mut sim = crash_after(1, DiskFaults::default(), |env| async move {
        durable_empty_log(&env).map(drop)
    });
    assert_eq!(
        sim.corrupt("h", Path::new("/d/log")).unwrap(),
        None,
        "empty"
    );
    assert_eq!(
        sim.corrupt("h", Path::new("/d/none")).unwrap(),
        None,
        "missing"
    );
}

// ----- a crash inside blocking work, and lengths in order -----

const fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// Both crash modes, for the tests that sweep them.
const MODES: [CrashMode; 2] = [CrashMode::Prefix, CrashMode::AnySubset];

/// The seeds of a sweep over the time of a crash.
const SWEEP_SEEDS: u64 = 300;

/// A disk whose operations take milliseconds, so that a crash at each step of the
/// simulation falls at another point of a blocking work: 1 to 3 ms an operation, 2 to 6 ms
/// a sync.
fn slow_disk(mode: CrashMode) -> DiskFaults {
    DiskFaults {
        min_latency: ms(1),
        max_latency: ms(3),
        min_sync_latency: ms(2),
        max_sync_latency: ms(6),
        crash_mode: mode,
        ..DiskFaults::default()
    }
}

/// A disk whose operations, syncs included, take 10 ms each.
fn steady_disk(mode: CrashMode) -> DiskFaults {
    DiskFaults {
        min_latency: ms(10),
        max_latency: ms(10),
        min_sync_latency: ms(10),
        max_sync_latency: ms(10),
        crash_mode: mode,
        ..DiskFaults::default()
    }
}

/// When a sweep cuts the power, for `seed`: each millisecond from 1 to 30 in turn, so
/// that crashes fall all along a blocking work of [`slow_disk`], and after it.
fn crash_time(seed: u64) -> Duration {
    ms(1 + seed % 30)
}

/// Runs `setup` on the host `h`, outside blocking work, where it takes no time; then `work`
/// as one blocking work, from the start of the simulation; cuts the power `crash_at` after
/// the start, and returns the simulation, to look at what its disk kept.
fn crash_during<S, W>(
    seed: u64,
    faults: DiskFaults,
    setup: S,
    work: W,
    crash_at: Duration,
) -> Sim<'static>
where
    S: Fn(&SimEnv) -> io::Result<()> + 'static,
    W: Fn(&SimEnv) -> io::Result<()> + Send + Sync + 'static,
{
    let setup = Rc::new(setup);
    let work = Arc::new(work);
    let mut sim = Sim::new(seed);
    sim.host("h", move |env| {
        let (setup, work) = (setup.clone(), work.clone());
        async move {
            setup(&env)?;
            let inside = env.clone();
            env.blocking(move || work(&inside)).await?;
            std::future::pending().await
        }
    })
    .unwrap();
    sim.set_disk_faults("h", faults).unwrap();
    sim.run_for(crash_at).unwrap();
    sim.crash("h").unwrap();
    sim
}

/// The durable directory `/d`.
fn durable_d(env: &SimEnv) -> io::Result<()> {
    env.fs().create_dir_all(Path::new("/d"))?;
    env.fs().sync_dir(Path::new("/"))
}

/// The durable directory `/d`, with a durable empty file at each of `names`.
fn durable_files(env: &SimEnv, names: &[&str]) -> io::Result<()> {
    durable_d(env)?;
    for name in names {
        let file = env.fs().open(Path::new(name), &OpenOptions::create_new())?;
        file.sync_data()?;
    }
    env.fs().sync_dir(Path::new("/d"))
}

const A: [u8; 700] = [b'a'; 700];
const B: [u8; 700] = [b'b'; 700];

/// `write A; sync; write B` in blocking work: A in the file `a`, then B after A in the same
/// file, or in the file `b`.
fn write_sync_write(env: &SimEnv, a: &str, b: Option<&str>) -> io::Result<()> {
    let fs = env.fs();
    let file = fs.open(Path::new(a), &OpenOptions::read_write())?;
    file.write_all_at(&A, 0)?;
    file.sync_data()?;
    match b {
        None => file.write_all_at(&B, A.len() as u64),
        Some(b) => fs
            .open(Path::new(b), &OpenOptions::read_write())?
            .write_all_at(&B, 0),
    }
}

/// How many bytes of A and of B a crash left: A in the file `a`, B after it or in `b`.
fn a_and_b(sim: &Sim<'_>, a: &str, b: Option<&str>) -> (usize, usize) {
    let in_a = read(sim, a).unwrap();
    let in_b = match b {
        None => in_a.get(A.len()..).unwrap_or_default().to_vec(),
        Some(b) => read(sim, b).unwrap(),
    };
    let count = |bytes: &[u8], byte| bytes.iter().map(|&x| usize::from(x == byte)).sum::<usize>();
    (count(&in_a, b'a'), count(&in_b, b'b'))
}

#[test]
fn a_write_after_a_sync_in_blocking_work_never_survives_without_what_the_sync_covered() {
    // B is issued only once the sync of A has returned, so a crash never keeps B and loses
    // A, wherever it cuts the work.
    for b in [Some("/d/b"), None] {
        for mode in MODES {
            for seed in 0..SWEEP_SEEDS {
                let sim = crash_during(
                    seed,
                    slow_disk(mode),
                    |env| durable_files(env, &["/d/a", "/d/b"]),
                    move |env| write_sync_write(env, "/d/a", b),
                    crash_time(seed),
                );
                let (a, kept_b) = a_and_b(&sim, "/d/a", b);
                assert!(
                    kept_b == 0 || a == A.len(),
                    "{mode:?}, B in {b:?}, seed {seed}: {kept_b} bytes of B with {a} of A"
                );
            }
        }
    }
}

const CONTENT: [u8; 1400] = [b'c'; 1400];

#[test]
fn a_file_renamed_into_place_after_its_sync_is_never_seen_without_its_content() {
    for mode in MODES {
        let mut seen = 0;
        for seed in 0..SWEEP_SEEDS {
            let sim = crash_during(
                seed,
                slow_disk(mode),
                durable_d,
                |env| {
                    let fs = env.fs();
                    let tmp = fs.open(Path::new("/d/tmp"), &OpenOptions::create_new())?;
                    tmp.write_all_at(&CONTENT, 0)?;
                    tmp.sync_data()?;
                    fs.rename(Path::new("/d/tmp"), Path::new("/d/final"))?;
                    fs.sync_dir(Path::new("/d"))
                },
                crash_time(seed),
            );
            let found = read(&sim, "/d/final");
            assert!(
                found.is_none() || found.as_deref() == Some(&CONTENT[..]),
                "{mode:?}, seed {seed}: {:?} bytes in /d/final",
                found.map(|bytes| bytes.len())
            );
            seen += usize::from(found.is_some());
        }
        assert!(seen > 0, "{mode:?}: the rename never survived");
    }
}

const OLD: [u8; 1000] = [b's'; 1000];

/// The durable directory `/d`, with the durable file `/d/f` holding [`OLD`].
fn durable_old(env: &SimEnv) -> io::Result<()> {
    durable_d(env)?;
    let file = env
        .fs()
        .open(Path::new("/d/f"), &OpenOptions::create_new())?;
    file.write_all_at(&OLD, 0)?;
    file.sync_data()?;
    env.fs().sync_dir(Path::new("/d"))
}

fn open_f(env: &SimEnv) -> io::Result<SimFile> {
    env.fs().open(Path::new("/d/f"), &OpenOptions::read_write())
}

#[test]
fn a_file_made_longer_then_written_has_its_old_length_or_its_new_one_after_a_crash() {
    for mode in MODES {
        let mut lengths = BTreeSet::new();
        for seed in 0..SWEEP_SEEDS {
            let sim = crash_during(
                seed,
                slow_disk(mode),
                durable_old,
                |env| {
                    let file = open_f(env)?;
                    file.set_len(3000)?;
                    file.write_all_at(&[b'x'; 1000], 1000)?;
                    file.write_all_at(&[b'y'; 1000], 2000)
                },
                crash_time(seed),
            );
            let kept = read(&sim, "/d/f").unwrap();
            assert!(
                kept.len() == OLD.len() || kept.len() == 3000,
                "{mode:?}, seed {seed}: a length of {}",
                kept.len()
            );
            if kept.len() == OLD.len() {
                assert_eq!(
                    kept, OLD,
                    "{mode:?}, seed {seed}: the old length, new bytes"
                );
            }
            lengths.insert(kept.len());
        }
        assert_eq!(lengths, BTreeSet::from([1000, 3000]), "{mode:?}");
    }
}

#[test]
fn a_file_cut_to_nothing_then_written_never_shows_the_new_bytes_over_the_old_ones() {
    for mode in MODES {
        let mut outcomes = BTreeSet::new();
        for seed in 0..SWEEP_SEEDS {
            let sim = crash_during(
                seed,
                slow_disk(mode),
                durable_old,
                |env| {
                    let file = open_f(env)?;
                    file.set_len(0)?;
                    file.write_all_at(&[b'n'; 300], 0)
                },
                crash_time(seed),
            );
            let kept = read(&sim, "/d/f").unwrap();
            let (new, old) = (kept.contains(&b'n'), kept.contains(&b's'));
            assert!(
                !(new && old),
                "{mode:?}, seed {seed}: new bytes over the old ones, {} long",
                kept.len()
            );
            outcomes.insert((new, old));
        }
        assert!(
            outcomes.contains(&(true, false)) && outcomes.contains(&(false, true)),
            "{mode:?}: {outcomes:?}"
        );
    }
}

#[test]
fn any_subset_lands_a_write_whose_length_was_lost_only_where_a_lost_cut_left_bytes() {
    // Over the durable file of 1000 bytes: `set_len(100)`, then a write over 50..500, neither
    // synced. When the file comes back 1000 long, the cut was lost, and so was what the
    // write added after it: its bytes may be on 50..100, which the file held all along,
    // never on 100..500, which the cut had taken away.
    let faults = DiskFaults {
        crash_mode: CrashMode::AnySubset,
        ..DiskFaults::default()
    };
    let mut landed = 0;
    for seed in 0..SWEEP_SEEDS {
        let sim = crash_after(seed, faults.clone(), |env| async move {
            durable_old(&env)?;
            let file = open_f(&env)?;
            file.set_len(100)?;
            file.write_all_at(&[b'n'; 450], 50)
        });
        let kept = read(&sim, "/d/f").unwrap();
        if kept.len() == OLD.len() {
            assert!(
                kept[100..].iter().all(|&b| b == b's'),
                "seed {seed}: new bytes past what the lost cut left: {}",
                power_loss(&sim)
            );
            landed += usize::from(kept[50..100].contains(&b'n'));
        }
    }
    assert!(
        landed > 0,
        "the write never landed on the bytes that the lost cut left"
    );
}

// What a crash may still do: the disk is no kinder than a real one.

#[test]
fn a_crash_in_write_sync_write_may_lose_both_keep_a_alone_or_keep_both() {
    for mode in MODES {
        let mut outcomes = BTreeSet::new();
        for seed in 0..SWEEP_SEEDS {
            let sim = crash_during(
                seed,
                slow_disk(mode),
                |env| durable_files(env, &["/d/a", "/d/b"]),
                |env| write_sync_write(env, "/d/a", Some("/d/b")),
                crash_time(seed),
            );
            outcomes.insert(a_and_b(&sim, "/d/a", Some("/d/b")));
        }
        for wanted in [(0, 0), (A.len(), 0), (A.len(), B.len())] {
            assert!(
                outcomes.contains(&wanted),
                "{mode:?}: {wanted:?} never happens: {outcomes:?}"
            );
        }
    }
}

/// What a crash left of one write of [`CONTENT`] at the start of an empty file: how many of
/// its bytes are there, and the length. Checks that only zeros follow its bytes, and that
/// both end where the write did or at a sector boundary inside it.
fn content_and_length(kept: &[u8]) -> (usize, usize) {
    let data = kept.iter().take_while(|&&b| b == b'c').count();
    assert!(
        kept[data..].iter().all(|&b| b == 0),
        "not zeros after the data"
    );
    let sector = usize::try_from(SECTOR_SIZE).unwrap();
    for end in [data, kept.len()] {
        assert!(
            end == CONTENT.len() || end % sector == 0,
            "an end at {end}, neither the write's nor a sector boundary"
        );
    }
    (data, kept.len())
}

#[test]
fn a_write_whose_sync_did_not_return_may_be_lost_kept_or_torn() {
    for mode in MODES {
        let mut outcomes = BTreeSet::new();
        for seed in 0..SWEEP_SEEDS {
            let sim = crash_during(
                seed,
                slow_disk(mode),
                |env| durable_files(env, &["/d/a"]),
                |env| {
                    let file = env
                        .fs()
                        .open(Path::new("/d/a"), &OpenOptions::read_write())?;
                    file.write_all_at(&CONTENT, 0)?;
                    file.sync_data()
                },
                crash_time(seed),
            );
            outcomes.insert(content_and_length(&read(&sim, "/d/a").unwrap()));
        }
        let lost = outcomes.contains(&(0, 0));
        let kept = outcomes.contains(&(CONTENT.len(), CONTENT.len()));
        // Its bytes stop at a sector boundary, and so may its length.
        let torn = outcomes
            .iter()
            .any(|&(data, _)| 0 < data && data < CONTENT.len());
        assert!(lost && kept && torn, "{mode:?}: {outcomes:?}");
    }
}

#[test]
fn an_appended_write_may_be_lost_kept_torn_or_only_its_length_kept() {
    for mode in MODES {
        let mut outcomes = BTreeSet::new();
        for seed in 0..SWEEP_SEEDS {
            let sim = crash_during(
                seed,
                slow_disk(mode),
                |env| durable_files(env, &["/d/a"]),
                |env| {
                    let file = env
                        .fs()
                        .open(Path::new("/d/a"), &OpenOptions::read_write())?;
                    file.write_all_at(&CONTENT, 0)
                },
                crash_time(seed),
            );
            outcomes.insert(content_and_length(&read(&sim, "/d/a").unwrap()));
        }
        let all = CONTENT.len();
        let lost = outcomes.contains(&(0, 0));
        let kept = outcomes.contains(&(all, all));
        let torn = outcomes
            .iter()
            .any(|&(data, len)| data == len && 0 < len && len < all);
        let zeros = outcomes.contains(&(0, all));
        assert!(lost && kept && torn && zeros, "{mode:?}: {outcomes:?}");
    }
}

#[test]
fn any_subset_may_keep_an_overwrite_and_lose_an_append_made_before_it() {
    let mut seen = 0;
    for seed in 0..SWEEP_SEEDS {
        let sim = crash_during(
            seed,
            slow_disk(CrashMode::AnySubset),
            durable_old,
            |env| {
                let file = open_f(env)?;
                file.write_all_at(&[b'1'; 700], OLD.len() as u64)?;
                file.write_all_at(&[b'2'; 100], 0)
            },
            crash_time(seed),
        );
        let kept = read(&sim, "/d/f").unwrap();
        let overwritten = kept.len() == OLD.len()
            && kept[..100] == [b'2'; 100]
            && kept[100..].iter().all(|&b| b == b's');
        seen += usize::from(overwritten);
    }
    assert!(seen > 0, "the overwrite never survives alone");
}

#[test]
fn any_subset_may_keep_either_of_two_overwrites_both_or_none() {
    let mut outcomes = BTreeSet::new();
    for seed in 0..SWEEP_SEEDS {
        let sim = crash_during(
            seed,
            slow_disk(CrashMode::AnySubset),
            durable_old,
            |env| {
                let file = open_f(env)?;
                // Neither crosses a sector boundary, so neither is torn.
                file.write_all_at(&[b'1'; 100], 0)?;
                file.write_all_at(&[b'2'; 100], 600)
            },
            crash_time(seed),
        );
        let kept = read(&sim, "/d/f").unwrap();
        assert_eq!(kept.len(), OLD.len(), "seed {seed}");
        let first = kept[..100] == [b'1'; 100];
        let second = kept[600..700] == [b'2'; 100];
        assert!(first || kept[..100] == OLD[..100], "seed {seed}");
        assert!(second || kept[600..700] == OLD[600..700], "seed {seed}");
        outcomes.insert((first, second));
    }
    assert_eq!(outcomes.len(), 4, "{outcomes:?}");
}

#[test]
fn a_new_file_renamed_into_place_without_a_sync_of_its_directory_may_lose_the_rename() {
    for mode in MODES {
        let mut outcomes = BTreeSet::new();
        for seed in 0..100 {
            // Long after the work: the rename was issued.
            let sim = crash_during(
                seed,
                slow_disk(mode),
                durable_d,
                |env| {
                    let fs = env.fs();
                    let tmp = fs.open(Path::new("/d/tmp"), &OpenOptions::create_new())?;
                    tmp.write_all_at(&CONTENT, 0)?;
                    tmp.sync_data()?;
                    fs.rename(Path::new("/d/tmp"), Path::new("/d/final"))
                },
                ms(40),
            );
            let found = read(&sim, "/d/final");
            assert!(
                found.is_none() || found.as_deref() == Some(&CONTENT[..]),
                "{mode:?}, seed {seed}"
            );
            outcomes.insert(found.is_some());
        }
        assert_eq!(outcomes, BTreeSet::from([false, true]), "{mode:?}");
    }
}

#[test]
fn a_rename_may_survive_without_the_content_when_no_sync_of_the_file_came_before() {
    // A real state, and a real bug of whoever relies on the rename alone.
    for mode in MODES {
        let mut emptied = 0;
        for seed in 0..100 {
            let sim = crash_during(
                seed,
                slow_disk(mode),
                durable_d,
                |env| {
                    let fs = env.fs();
                    let tmp = fs.open(Path::new("/d/tmp"), &OpenOptions::create_new())?;
                    tmp.write_all_at(&CONTENT, 0)?;
                    fs.rename(Path::new("/d/tmp"), Path::new("/d/final"))?;
                    fs.sync_dir(Path::new("/d"))
                },
                ms(40),
            );
            let found = read(&sim, "/d/final").unwrap();
            emptied += usize::from(found != CONTENT);
        }
        assert!(emptied > 0, "{mode:?}: the content always survived");
    }
}

// Works in flight together, and the end of a process.

/// The first power loss of the trace.
fn power_loss(sim: &Sim<'_>) -> String {
    sim.trace()
        .events()
        .iter()
        .find(|event| event.detail.starts_with("power loss"))
        .unwrap()
        .detail
        .clone()
}

/// Where the power loss of `sim` cut each blocking work in flight: `issued/operations`.
fn cuts(sim: &Sim<'_>) -> Vec<String> {
    let detail = power_loss(sim);
    detail
        .trim_start_matches("power loss: ")
        .split("; ")
        .filter(|part| part.starts_with("blocking work"))
        .filter_map(|part| part.split(": ").nth(1))
        .filter_map(|cut| cut.split(' ').next())
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_power_loss_says_where_it_cut_the_work_in_flight() {
    // Five operations of 10 ms each, from the start: the first three were done at 35 ms.
    let sim = crash_during(
        1,
        steady_disk(CrashMode::Prefix),
        |env| durable_files(env, &["/d/a", "/d/b"]),
        |env| write_sync_write(env, "/d/a", Some("/d/b")),
        ms(35),
    );
    assert_eq!(cuts(&sim), ["3/5"], "{}", power_loss(&sim));
    assert_eq!(a_and_b(&sim, "/d/a", Some("/d/b")), (A.len(), 0));
}

#[test]
fn works_that_sleep_at_the_same_time_are_each_cut_at_their_own_point() {
    for mode in MODES {
        let mut apart = 0;
        for seed in 0..SWEEP_SEEDS {
            let mut sim = Sim::new(seed);
            sim.host("h", |env| async move {
                durable_files(&env, &["/d/a1", "/d/b1", "/d/a2", "/d/b2"])?;
                let second = env.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(ms(3)).await;
                    let inside = second.clone();
                    second
                        .blocking(move || write_sync_write(&inside, "/d/a2", Some("/d/b2")))
                        .await
                });
                let inside = env.clone();
                env.blocking(move || write_sync_write(&inside, "/d/a1", Some("/d/b1")))
                    .await?;
                std::future::pending().await
            })
            .unwrap();
            sim.set_disk_faults("h", slow_disk(mode)).unwrap();
            sim.run_for(crash_time(seed)).unwrap();
            sim.crash("h").unwrap();
            for (a, b) in [("/d/a1", "/d/b1"), ("/d/a2", "/d/b2")] {
                let (in_a, in_b) = a_and_b(&sim, a, Some(b));
                assert!(
                    in_b == 0 || in_a == A.len(),
                    "{mode:?}, seed {seed}: {in_b} bytes of {b} with {in_a} of {a}"
                );
            }
            let cut = cuts(&sim);
            apart += usize::from(cut.len() == 2 && cut[0] != cut[1]);
        }
        assert!(
            apart > 0,
            "{mode:?}: two works never cut at different points"
        );
    }
}

#[test]
fn an_operation_that_another_sync_made_durable_was_issued_with_all_before_it() {
    // The work `write A; sync; write B` takes 10 ms an operation. Another work syncs B's
    // file, and returns, while the first still sleeps: B is durable, so it was issued, and
    // so the sync of A had returned before.
    for mode in MODES {
        for seed in 0..100 {
            let mut sim = Sim::new(seed);
            sim.host("h", |env| async move {
                durable_files(&env, &["/d/a", "/d/b"])?;
                let other = env.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(ms(1)).await;
                    let fs = other.fs().clone();
                    other
                        .blocking(move || {
                            let file = fs.open(Path::new("/d/b"), &OpenOptions::read_write())?;
                            file.sync_data()
                        })
                        .await
                });
                let inside = env.clone();
                env.blocking(move || write_sync_write(&inside, "/d/a", Some("/d/b")))
                    .await?;
                std::future::pending().await
            })
            .unwrap();
            sim.set_disk_faults("h", steady_disk(mode)).unwrap();
            // After the other work returned, before the sync of A had.
            sim.run_for(ms(23 + seed % 6)).unwrap();
            sim.crash("h").unwrap();
            assert_eq!(
                a_and_b(&sim, "/d/a", Some("/d/b")),
                (A.len(), B.len()),
                "{mode:?}, seed {seed}: {}",
                power_loss(&sim)
            );
        }
    }
}

#[test]
fn a_directory_change_made_after_one_that_was_never_issued_is_lost_with_it() {
    // A work creates `/d/x` as its second operation, of 10 ms each; another renames it to
    // `/d/y` in the meantime. A crash before the creation was issued loses the rename too.
    for mode in MODES {
        for seed in 0..100 {
            let mut sim = Sim::new(seed);
            sim.host("h", |env| async move {
                durable_d(&env)?;
                let other = env.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(ms(1)).await;
                    let fs = other.fs().clone();
                    other
                        .blocking(move || fs.rename(Path::new("/d/x"), Path::new("/d/y")))
                        .await
                });
                let fs = env.fs().clone();
                env.blocking(move || {
                    fs.metadata(Path::new("/d"))?;
                    fs.open(Path::new("/d/x"), &OpenOptions::create_new())
                })
                .await?;
                std::future::pending().await
            })
            .unwrap();
            sim.set_disk_faults("h", steady_disk(mode)).unwrap();
            sim.run_for(ms(13 + seed % 6)).unwrap();
            sim.crash("h").unwrap();
            assert_eq!(read(&sim, "/d/y"), None, "{mode:?}, seed {seed}");
            assert_eq!(read(&sim, "/d/x"), None, "{mode:?}, seed {seed}");
        }
    }
}

#[test]
fn a_sync_that_returned_holds_when_the_process_stops_before_its_work_returns() {
    // A process that stops, here a restart, leaves the machine running: the work in flight
    // had issued its operations, and its syncs hold through a later crash.
    for mode in MODES {
        for seed in 0..100 {
            let boots = Rc::new(Cell::new(0));
            let counter = boots.clone();
            let mut sim = Sim::new(seed);
            sim.host("h", move |env| {
                counter.set(counter.get() + 1);
                let first = counter.get() == 1;
                async move {
                    if first {
                        durable_files(&env, &["/d/a", "/d/b"])?;
                        let inside = env.clone();
                        env.blocking(move || write_sync_write(&inside, "/d/a", Some("/d/b")))
                            .await?;
                    }
                    std::future::pending().await
                }
            })
            .unwrap();
            sim.set_disk_faults("h", slow_disk(mode)).unwrap();
            sim.run_for(crash_time(seed)).unwrap();
            sim.restart("h").unwrap();
            sim.run_for(ms(5)).unwrap();
            sim.crash("h").unwrap();
            assert_eq!(boots.get(), 2);
            let (a, _) = a_and_b(&sim, "/d/a", Some("/d/b"));
            assert_eq!(a, A.len(), "{mode:?}, seed {seed}");
        }
    }
}

/// When the first event whose detail starts with `start` happened, if one did.
fn time_of(sim: &Sim<'_>, start: &str) -> Option<Duration> {
    sim.trace()
        .events()
        .iter()
        .find(|event| event.detail.starts_with(start))
        .map(|event| event.at)
}

#[test]
fn an_operation_done_exactly_at_the_crash_was_issued() {
    // With 10 ms an operation, the sync of A is done exactly 30 ms after the work started: a
    // crash at that instant comes after it, so A is always there.
    for mode in MODES {
        for seed in 0..100 {
            let mut sim = Sim::new(seed);
            sim.host("h", |env| async move {
                durable_files(&env, &["/d/a", "/d/b"])?;
                let inside = env.clone();
                env.blocking(move || write_sync_write(&inside, "/d/a", Some("/d/b")))
                    .await?;
                std::future::pending().await
            })
            .unwrap();
            sim.set_disk_faults("h", steady_disk(mode)).unwrap();
            // The work runs at once, then sleeps: its write of A shows when it started.
            let started = loop {
                sim.step().unwrap();
                if let Some(at) = time_of(&sim, "write /d/a") {
                    break at;
                }
            };
            // Open, write A, sync.
            let sync_done = started + ms(30);
            while sim.elapsed() < sync_done {
                sim.step().unwrap();
            }
            assert_eq!(sim.elapsed(), sync_done, "no step ends with the sync");
            sim.crash("h").unwrap();
            assert_eq!(
                a_and_b(&sim, "/d/a", Some("/d/b")).0,
                A.len(),
                "{mode:?}, seed {seed}: {}",
                power_loss(&sim)
            );
            assert_eq!(cuts(&sim), ["3/5"], "{mode:?}, seed {seed}");
        }
    }
}

#[test]
fn a_sync_that_makes_two_operations_of_a_work_durable_shows_it_issued_up_to_the_last() {
    // The work `write F; write H; sync H; write F again` takes 10 ms an operation, and the
    // crash at 5 ms comes before its first was done. But at 1 ms a sync of F outside blocking
    // work made both writes to F durable: the second had been issued, so the sync of H
    // before it had returned, and H is there.
    for mode in MODES {
        for seed in 0..100 {
            let mut sim = Sim::new(seed);
            sim.host("h", |env| async move {
                durable_files(&env, &["/d/f", "/d/h"])?;
                let other = env.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(ms(1)).await;
                    let f = other
                        .fs()
                        .open(Path::new("/d/f"), &OpenOptions::read_write())?;
                    f.sync_data()
                });
                let open = |name: &str| env.fs().open(Path::new(name), &OpenOptions::read_write());
                let (f, h) = (open("/d/f")?, open("/d/h")?);
                env.blocking(move || {
                    f.write_all_at(&A, 0)?;
                    h.write_all_at(&B, 0)?;
                    h.sync_data()?;
                    f.write_all_at(&A, A.len() as u64)
                })
                .await?;
                std::future::pending().await
            })
            .unwrap();
            sim.set_disk_faults("h", steady_disk(mode)).unwrap();
            sim.run_for(ms(5)).unwrap();
            sim.crash("h").unwrap();
            let kept = read(&sim, "/d/h").unwrap();
            assert!(
                kept == B,
                "{mode:?}, seed {seed}: H is {} bytes, not B; {}",
                kept.len(),
                power_loss(&sim)
            );
            assert_eq!(cuts(&sim), ["4/4"], "{mode:?}, seed {seed}");
        }
    }
}

#[test]
fn a_sync_of_a_later_work_that_had_returned_shows_an_earlier_work_issued() {
    // Operations take 10 ms, syncs 2 ms. The first work, `write H; sync H; write F`, is cut
    // at 5 ms, before its first operation was done. The second, begun at 1 ms, had synced F
    // by 3 ms and still sleeps on a slow read: its sync had returned and made the write to F
    // durable, so that write was issued, and the sync of H before it had returned.
    let faults = |mode| DiskFaults {
        min_latency: ms(10),
        max_latency: ms(10),
        min_sync_latency: ms(2),
        max_sync_latency: ms(2),
        crash_mode: mode,
        ..DiskFaults::default()
    };
    for mode in MODES {
        for seed in 0..100 {
            let mut sim = Sim::new(seed);
            sim.host("h", |env| async move {
                durable_files(&env, &["/d/f", "/d/h"])?;
                let open = |name: &str| env.fs().open(Path::new(name), &OpenOptions::read_write());
                let (f, h) = (open("/d/f")?, open("/d/h")?);
                let other = env.clone();
                let synced = open("/d/f")?;
                tokio::spawn(async move {
                    tokio::time::sleep(ms(1)).await;
                    other
                        .blocking(move || {
                            synced.sync_data()?;
                            synced.len()
                        })
                        .await
                });
                env.blocking(move || {
                    h.write_all_at(&B, 0)?;
                    h.sync_data()?;
                    f.write_all_at(&A, 0)
                })
                .await?;
                std::future::pending().await
            })
            .unwrap();
            sim.set_disk_faults("h", faults(mode)).unwrap();
            sim.run_for(ms(5)).unwrap();
            sim.crash("h").unwrap();
            let kept = read(&sim, "/d/h").unwrap();
            assert!(
                kept == B,
                "{mode:?}, seed {seed}: H is {} bytes, not B; {}",
                kept.len(),
                power_loss(&sim)
            );
            assert_eq!(cuts(&sim), ["3/3", "1/2"], "{mode:?}, seed {seed}");
        }
    }
}

// The law, over random operations.

/// An operation of a random script on one file. A write puts the same byte everywhere.
#[derive(Clone, Copy, Debug)]
enum FileOp {
    Write { offset: u64, len: u64, byte: u8 },
    SetLen(u64),
    Sync,
}

fn index(at: u64) -> usize {
    usize::try_from(at).unwrap()
}

/// Applies `op` to `image`, as a live file does.
fn apply_op(image: &mut Vec<u8>, op: FileOp) {
    match op {
        FileOp::Write { offset, len, byte } => {
            let end = index(offset + len);
            if image.len() < end {
                image.resize(end, 0);
            }
            image[index(offset)..end].fill(byte);
        }
        FileOp::SetLen(len) => image.resize(index(len), 0),
        FileOp::Sync => {}
    }
}

fn run_op(file: &SimFile, op: FileOp) -> io::Result<()> {
    match op {
        FileOp::Write { offset, len, byte } => file.write_all_at(&vec![byte; index(len)], offset),
        FileOp::SetLen(len) => file.set_len(len),
        FileOp::Sync => file.sync_data(),
    }
}

/// One to six operations: writes up to 4300 bytes into the file, changes of length up and
/// down, syncs.
fn random_ops(rng: &mut SimRng) -> Vec<FileOp> {
    (0..=rng.below(6))
        .map(|_| match rng.below(10) {
            0..=4 => FileOp::Write {
                offset: rng.below(3000),
                len: 1 + rng.below(1300),
                byte: u8::try_from(1 + rng.below(255)).unwrap(),
            },
            5..=7 => FileOp::SetLen(rng.below(3500)),
            _ => FileOp::Sync,
        })
        .collect()
}

/// Checks that `kept` is a state that a crash may leave of a file whose durable image was
/// `initial`, and whose operations since were `issued`, in order.
fn check_crash_state(kept: &[u8], initial: &[u8], issued: &[FileOp]) -> Result<(), String> {
    // A sync that returned made durable everything before it; the rest is pending.
    let synced = issued
        .iter()
        .rposition(|op| matches!(op, FileOp::Sync))
        .map_or(0, |at| at + 1);
    let mut durable = initial.to_vec();
    for &op in &issued[..synced] {
        apply_op(&mut durable, op);
    }
    let pending = &issued[synced..];

    // The lengths that the first `q` pending operations leave, for each `q`: the length after
    // them, or a sector boundary inside what the last of them, a write, added.
    let mut len = durable.len() as u64;
    let mut ends = vec![len];
    let mut lengths = vec![BTreeSet::from([len])];
    for &op in pending {
        let before = len;
        let mut image = vec![0; index(len)];
        apply_op(&mut image, op);
        len = image.len() as u64;
        let mut left = BTreeSet::from([len]);
        if let FileOp::Write { offset, len: n, .. } = op {
            let mut boundary = (offset.max(before) / SECTOR_SIZE + 1) * SECTOR_SIZE;
            while boundary < offset + n {
                left.insert(boundary);
                boundary += SECTOR_SIZE;
            }
        }
        ends.push(len);
        lengths.push(left);
    }
    let prefixes: Vec<usize> = (0..lengths.len())
        .filter(|&q| lengths[q].contains(&(kept.len() as u64)))
        .collect();
    if prefixes.is_empty() {
        return Err(format!(
            "a length of {}, not one of {lengths:?}",
            kept.len()
        ));
    }

    // Each byte is the durable one, a zero where the file had none or a pending change of
    // length cut it, or a byte that a pending write put there: one of the first `q`, whose
    // changes of length survived, anywhere it wrote; a later one only on bytes that the
    // file held without a break since the `q`-th. So a byte that nothing pending touched is
    // the durable one.
    let bytes_after = |q: usize| -> Result<(), String> {
        for (i, &byte) in kept.iter().enumerate() {
            let at = i as u64;
            let mut held = ends[q];
            let mut allowed = BTreeSet::new();
            for (j, &op) in pending.iter().enumerate() {
                match op {
                    FileOp::SetLen(to) if j >= q => held = held.min(to),
                    FileOp::Write { offset, len, byte }
                        if offset <= at && at < offset + len && (j < q || at < held) =>
                    {
                        allowed.insert(byte);
                    }
                    _ => {}
                }
            }
            let old = durable.get(i).copied();
            allowed.extend(old);
            let cut = pending
                .iter()
                .any(|&op| matches!(op, FileOp::SetLen(to) if to <= at));
            if old.is_none() || cut {
                allowed.insert(0);
            }
            if !allowed.contains(&byte) {
                return Err(format!(
                    "with the lengths of {q} operations, byte {i} is {byte}, not one of {allowed:?}"
                ));
            }
        }
        Ok(())
    };
    let errors: Vec<String> = prefixes
        .iter()
        .filter_map(|&q| bytes_after(q).err())
        .collect();
    if errors.len() < prefixes.len() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

#[test]
fn after_a_crash_a_file_has_a_length_and_bytes_that_its_operations_gave_it_in_order() {
    let seeds = 200;
    let mut inside = 0;
    for mode in MODES {
        for seed in 0..seeds {
            let mut sim = Sim::new(seed);
            let mut rng = sim.rng("script");
            let initial: Vec<u8> = (0..rng.below(2000))
                .map(|i| u8::try_from(1 + i % 251).unwrap())
                .collect();
            // Most works are blocking work; some run outside it, where they take no time.
            let works: Vec<(bool, Vec<FileOp>)> = (0..=rng.below(5))
                .map(|_| (rng.below(5) > 0, random_ops(&mut rng)))
                .collect();
            let all: Vec<FileOp> = works.iter().flat_map(|(_, ops)| ops.clone()).collect();
            let crash_at = ms(1 + rng.below(60));
            // How many operations had started, and how many had surely returned.
            let started = Rc::new(Cell::new(0));
            let done = Rc::new(Cell::new(0));
            let (content, script, begun, ended) =
                (initial.clone(), works, started.clone(), done.clone());
            sim.host("h", move |env| {
                let (content, script) = (content.clone(), script.clone());
                let (begun, ended) = (begun.clone(), ended.clone());
                async move {
                    durable_d(&env)?;
                    let file = env
                        .fs()
                        .open(Path::new("/d/f"), &OpenOptions::create_new())?;
                    file.write_all_at(&content, 0)?;
                    file.sync_data()?;
                    env.fs().sync_dir(Path::new("/d"))?;
                    let file = Arc::new(file);
                    for (blocking, ops) in script {
                        begun.set(begun.get() + ops.len());
                        if blocking {
                            let file = file.clone();
                            env.blocking(move || ops.iter().try_for_each(|&op| run_op(&file, op)))
                                .await?;
                        } else {
                            ops.iter().try_for_each(|&op| run_op(&file, op))?;
                        }
                        ended.set(begun.get());
                    }
                    std::future::pending().await
                }
            })
            .unwrap();
            let faults = DiskFaults {
                min_latency: Duration::from_micros(500),
                max_latency: ms(3),
                min_sync_latency: ms(1),
                max_sync_latency: ms(8),
                crash_mode: mode,
                ..DiskFaults::default()
            };
            sim.set_disk_faults("h", faults).unwrap();
            sim.run_for(crash_at).unwrap();
            sim.crash("h").unwrap();

            let kept = read(&sim, "/d/f").unwrap();
            let (from, to) = (done.get(), started.get());
            inside += usize::from(from < to);
            // The crash cut the work in flight somewhere: some cut must explain the state.
            let errors: Vec<String> = (from..=to)
                .filter_map(|cut| check_crash_state(&kept, &initial, &all[..cut]).err())
                .collect();
            assert!(
                errors.len() <= to - from,
                "{mode:?}, seed {seed}: cut between {from} and {to} of {all:?}: {errors:?}"
            );
        }
    }
    let runs = 2 * usize::try_from(seeds).unwrap();
    assert!(
        inside > runs / 4,
        "only {inside} of {runs} crashes fell inside blocking work"
    );
}
