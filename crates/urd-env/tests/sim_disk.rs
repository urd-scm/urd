//! Specification of the simulated disk: what survives a crash, and the faults it injects.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use urd_env::sim::{CrashMode, DiskFaults, SECTOR_SIZE, Sim, SimEnv, SimError};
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
fn durable_empty_log(env: &SimEnv) -> io::Result<urd_env::sim::SimFile> {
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
fn a_sync_in_blocking_work_is_durable_only_once_the_work_returns() {
    // A sync takes its time, and a crash meanwhile may lose what it syncs; once the call
    // has returned, never. A sync outside blocking work counts at once (see above).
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
                    synced || (kept.len() <= 4 && kept.iter().all(|&b| b == 0)),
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
fn a_crash_may_leave_a_zero_filled_tail_up_to_the_live_length() {
    // Some file systems make a file's new length durable before its data: after a crash,
    // the file may be longer than what survived of its writes, with zeros in the rest.
    let live_len = SYNCED.len() + WRITES * WRITE_LEN;
    let crashes = 300;
    for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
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
                kept.len() <= live_len,
                "{mode:?}, seed {seed}: {} bytes, longer than the file ever was",
                kept.len()
            );
            // Every byte written is not zero, so what survived ends at the last byte that
            // is not zero, and only a zero tail can follow it.
            let survived = kept.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            let reported = sim.trace().events().iter().any(|event| {
                event
                    .to_string()
                    .contains(&format!("zero tail {survived}..{}", kept.len()))
            });
            if survived < kept.len() {
                tails += 1;
                assert!(
                    reported,
                    "{mode:?}, seed {seed}: the trace reports the tail"
                );
            }
        }
        assert!(
            0 < tails && tails < crashes,
            "{mode:?}: {tails} zero tails in {crashes} crashes"
        );
    }
}

#[test]
fn a_zero_tail_never_follows_synced_data() {
    for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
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
            let tail = sim
                .trace()
                .events()
                .iter()
                .any(|event| event.to_string().contains("zero tail"));
            assert!(!tail, "{mode:?}, seed {seed}");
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
    let kept: Rc<RefCell<Option<(SimEnv, urd_env::sim::SimFile)>>> = Rc::default();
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

fn open_log(env: &SimEnv) -> urd_env::sim::SimFile {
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
