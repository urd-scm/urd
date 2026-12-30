//! Making a repository: what it syncs and in which order, and what a power cut at any
//! moment of it leaves: either no repository, which `init` then makes, or a whole one.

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

use support::{
    HOST, Machine, Object, dir_syncs, disk_events, find, init, listing, mark, open, repo, write,
};
use urd_env::sim::{CrashMode, DirSync, DiskFaults, EventKind, SimBuilder, SimEnv, Trace};
use urd_env::{EntryKind, Env, Fs};
use urd_local::{Local, OpenError, Options};
use urd_meta::MetaError;
use urd_store::{ObjectBackend, Put, SetOnce};

fn display(path: &Path) -> String {
    path.display().to_string()
}

/// The disk events of making a repository in `dir`, in a machine where `premade` exists
/// first, durably: from the start of `init` to its return.
fn events_of_init(premade: Option<&'static str>, dir: &'static str) -> Vec<String> {
    let mut machine = Machine::new(3);
    let from = machine.events();
    machine.run(move |env| async move {
        if let Some(premade) = premade {
            write(env.fs(), &Path::new(premade).join("x"), b"");
        }
        mark(&env, "/start");
        let local = Local::init(env.clone(), Path::new(dir), Options::default())
            .await
            .unwrap();
        mark(&env, "/end");
        local.close().await.unwrap();
    });
    let events = machine.disk_events(from);
    let start = find(&events, 0, "create_dir_all /start ").unwrap();
    let end = find(&events, start, "create_dir_all /end ").unwrap();
    events[start + 1..end].to_vec()
}

#[test]
fn init_makes_the_entry_of_its_directory_durable_whether_it_made_it_or_found_it() {
    let cases = [
        (None, "/repo", "/"),
        (Some("/repo"), "/repo", "/"),
        (Some("/a"), "/a/repo", "/a"),
        (Some("/a/repo"), "/a/repo", "/a"),
    ];
    for (premade, dir, parent) in cases {
        let events = events_of_init(premade, dir);
        let draft = display(&Path::new(dir).join("format.new"));
        let written = find(&events, 0, &format!("open {draft} ")).unwrap();
        let synced = dir_syncs(&events[..written]);
        assert!(
            synced.iter().any(|synced| synced == parent),
            "{dir} over {premade:?}: synced {synced:?} before writing the mark"
        );
    }
}

#[test]
fn the_mark_is_written_last_whole_and_durable() {
    let events = events_of_init(None, "/repo");
    let at = |start: &str| {
        find(&events, 0, start).unwrap_or_else(|| panic!("no {start:?} in {events:#?}"))
    };
    let (draft, format) = (repo().join("format.new"), repo().join("format"));
    let meta_file = repo().join("meta").join("meta.redb");
    // Both stores are made, durably in the repository's directory.
    let meta = at(&format!(
        "rename {} ",
        display(&repo().join("meta").join("meta.redb.new"))
    ));
    let objects = at(&format!(
        "create_dir_all {} ",
        display(&repo().join("objects"))
    ));
    let opened = at(&format!("open {} ", display(&draft)));
    assert!(meta < opened && objects < opened, "{events:#?}");
    let last_store = events
        .iter()
        .rposition(|event| event.contains(&display(&meta_file)) || event.contains("objects"))
        .unwrap();
    assert!(last_store < opened, "{events:#?}");
    // Then the mark, whole, synced, renamed into place, and the directory synced.
    let written = at(&format!("write {} @0 +12 ", display(&draft)));
    let synced = at(&format!("sync {} -> ok", display(&draft)));
    let renamed = at(&format!("rename {} {} ", display(&draft), display(&format)));
    let dir_synced = renamed
        + find(
            &events[renamed..],
            0,
            &format!("sync_dir {} -> ok", display(&repo())),
        )
        .unwrap();
    assert!(
        opened < written && written < synced && synced < renamed && renamed < dir_synced,
        "{events:#?}"
    );
    assert_eq!(dir_synced, events.len() - 1, "{events:#?}");
}

/// What a boot of the machine did with the repository.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Boot {
    /// The first boot's `init` returned.
    Made,
    /// A later boot opened the repository.
    Opened,
    /// A later boot found no repository, and made it.
    Finished,
}

/// Checks a repository: an object and a record go in, survive a close, and come out.
async fn use_it(env: &SimEnv, local: Local<SimEnv>) -> Result<(), String> {
    let object = Object::numbered(7, 300);
    let put = local.put(object.ty, object.id, object.bytes.clone()).await;
    let set = local.set_record(b"k".to_vec(), b"v".to_vec()).await;
    if !matches!(put, Ok(Put::Stored)) || !matches!(set, Ok(SetOnce::Stored)) {
        return Err(format!("a new repository answered {put:?} and {set:?}"));
    }
    local.close().await.map_err(|e| e.to_string())?;
    let local = open(env).await.map_err(|e| e.to_string())?;
    let got = local.get(object.id).await.map_err(|e| e.to_string())?;
    let record = local.record(b"k").await.map_err(|e| e.to_string())?;
    if got.map(|stored| stored.bytes) != Some(object.bytes) || record != Some(b"v".to_vec()) {
        return Err("the repository lost what it was given".to_owned());
    }
    local.close().await.map_err(|e| e.to_string())
}

/// A boot after the first: opens the repository, or makes it if there is none; then uses
/// it.
async fn reboot(env: &SimEnv) -> Result<Boot, String> {
    let (local, boot) = match open(env).await {
        Ok(local) => (local, Boot::Opened),
        Err(OpenError::NotARepository { .. }) => {
            let local = init(env)
                .await
                .map_err(|e| format!("init after a crash: {e}"))?;
            (local, Boot::Finished)
        }
        Err(error) => return Err(format!("open after a crash: {error}")),
    };
    use_it(env, local).await?;
    Ok(boot)
}

/// The moments of `init`, in order, as its disk events show them: a crash lands in the
/// step after the last moment it reached.
fn moments() -> Vec<(&'static str, String)> {
    let draft = display(&repo().join("format.new"));
    vec![
        (
            "make the directory",
            format!("create_dir_all {} ", display(&repo())),
        ),
        ("sync its parent", "sync_dir / ".to_owned()),
        (
            "take the lock",
            format!("lock {} ", display(&repo().join("lock"))),
        ),
        (
            "read the mark",
            format!("open {} ", display(&repo().join("format"))),
        ),
        (
            "open the metadata store",
            format!("create_dir_all {} ", display(&repo().join("meta"))),
        ),
        (
            "open the store of objects",
            format!("create_dir_all {} ", display(&repo().join("objects"))),
        ),
        ("write the draft", format!("open {draft} ")),
        ("sync the draft", format!("sync {draft} ")),
        ("rename the draft", format!("rename {draft} ")),
        ("sync the directory", "init returned".to_owned()),
    ]
}

/// The steps in which the stores open: after the metadata store began, until the mark is
/// written.
const OPENING_STORES: std::ops::RangeInclusive<usize> = 5..=6;

/// The step of `init` in which the power cut of `trace` landed: the number of moments
/// reached before it, counting only the operations of the work in flight that it let be
/// issued. `None` if the cut came once `init` had returned.
fn step_of_the_cut(trace: &Trace) -> Option<usize> {
    let events = trace.events();
    let cut = events
        .iter()
        .position(|event| event.kind == EventKind::Fault && event.detail.starts_with("power loss"))
        .unwrap();
    let mut before = disk_events(trace, 0);
    before.truncate(
        events[..cut]
            .iter()
            .filter(|event| event.kind == EventKind::Disk)
            .count(),
    );
    // "blocking work 12: 3/7 operations issued": the last 4 operations before the cut
    // never were.
    if let Some(work) = events[cut].detail.split("blocking work ").nth(1) {
        let counts = work
            .split(':')
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap();
        let (issued, all) = counts.split_once('/').unwrap();
        let (issued, all): (usize, usize) = (issued.parse().unwrap(), all.parse().unwrap());
        assert_eq!(events[cut].detail.matches("blocking work").count(), 1);
        before.truncate(before.len() - (all - issued));
    }
    if before
        .iter()
        .any(|event| event.starts_with("create_dir_all /made "))
    {
        return None;
    }
    let mut reached = 0;
    for (_, start) in moments() {
        match find(&before, 0, &start) {
            Some(_) => reached += 1,
            None => break,
        }
    }
    Some(reached)
}

/// How a run cuts the power: on which disk, with which seed, after how many steps of the
/// simulation (of 1 ms each).
#[derive(Clone, Copy, Debug)]
struct Cut {
    mode: CrashMode,
    dir_sync: DirSync,
    seed: u64,
    steps: u64,
}

/// The disk of the runs that cut `init`: every operation takes 1 to 3 ms, and a sync 2 to
/// 6 ms, as the seed draws them. As each lasts a step of the simulation or more, a step
/// ends between any two operations of a blocking work: cutting the power after each step
/// cuts each work between each of its operations.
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

/// Cuts the power as `cut` says in a machine whose first boot makes a repository, and
/// returns what each boot did, and the step of `init` in which the cut landed.
fn cut_init(cut: Cut) -> (Vec<Result<Boot, String>>, Option<usize>) {
    let Cut {
        mode,
        dir_sync,
        seed,
        steps,
    } = cut;
    let mut sim = SimBuilder::new(seed).dir_sync(dir_sync).build();
    let boots: Rc<RefCell<Vec<Result<Boot, String>>>> = Rc::default();
    let record = boots.clone();
    let started = Rc::new(Cell::new(0));
    sim.host(HOST, move |env: SimEnv| {
        let record = record.clone();
        let first = started.get() == 0;
        started.set(started.get() + 1);
        async move {
            // The repository made, held open until the power goes.
            let mut _held = None;
            let did = if first {
                match init(&env).await {
                    Ok(local) => {
                        mark(&env, "/made");
                        _held = Some(local);
                        Ok(Boot::Made)
                    }
                    Err(error) => Err(format!("init: {error}")),
                }
            } else {
                reboot(&env).await
            };
            record.borrow_mut().push(did);
            std::future::pending().await
        }
    })
    .unwrap();
    sim.set_disk_faults(HOST, slow_disk(mode)).unwrap();
    for _ in 0..steps {
        sim.step().unwrap();
    }
    sim.crash(HOST).unwrap();
    let step = step_of_the_cut(&sim.trace());
    let booted = boots.borrow().len();
    // The boot after the cut checks what it left, on a disk of the usual speed.
    let usual = DiskFaults {
        crash_mode: mode,
        ..DiskFaults::default()
    };
    sim.set_disk_faults(HOST, usual).unwrap();
    sim.restart(HOST).unwrap();
    let deadline = sim.elapsed() + Duration::from_secs(10);
    while boots.borrow().len() == booted {
        assert!(sim.elapsed() < deadline, "the boot after the cut hangs");
        sim.step().unwrap();
    }
    let boots = boots.borrow().clone();
    (boots, step)
}

#[test]
fn a_power_cut_at_any_moment_of_init_leaves_no_repository_or_a_whole_one() {
    let names = moments();
    // Where the cuts landed, under each way: checked once both ran, so that what a cut
    // left fails the test before where the cuts landed does.
    let mut spreads = Vec::new();
    // Both ways a directory sync may work: with `Own`, a sync that `init` or a store
    // forgets loses what it should have kept, which one journal for all directories hides.
    for dir_sync in [DirSync::Journal, DirSync::Own] {
        let mut landed: BTreeMap<usize, usize> = BTreeMap::new();
        let mut returned = 0;
        for (seed, mode) in [(0, CrashMode::Prefix), (1, CrashMode::AnySubset)] {
            // Every step, from the start until a cut comes after `init` returned; every
            // eighth while the stores open, which takes most steps: past them, back to
            // every step.
            let (mut steps, mut stride) = (1, 1);
            loop {
                let cut = Cut {
                    mode,
                    dir_sync,
                    seed,
                    steps,
                };
                let (boots, step) = cut_init(cut);
                let opening = step.is_some_and(|step| OPENING_STORES.contains(&step));
                if stride > 1 && !opening {
                    steps -= stride - 1;
                    stride = 1;
                    continue;
                }
                if let Some(step) = step {
                    *landed.entry(step).or_default() += 1;
                    let after = boots.last().unwrap();
                    assert!(
                        matches!(after, Ok(Boot::Opened | Boot::Finished)),
                        "{cut:?}, in step {step}: {boots:?}"
                    );
                } else {
                    returned += 1;
                    assert_eq!(boots, [Ok(Boot::Made), Ok(Boot::Opened)], "{cut:?}");
                    break;
                }
                stride = if opening { 8 } else { 1 };
                steps += stride;
            }
        }
        println!(
            "{dir_sync:?}: cuts in each step of init: {landed:?}; after it returned: {returned}"
        );
        spreads.push((dir_sync, landed, returned));
    }
    for (dir_sync, landed, returned) in spreads {
        for (step, (name, _)) in names.iter().enumerate() {
            assert!(
                landed.contains_key(&step),
                "{dir_sync:?}: no cut in the step \"{name}\": {landed:?}"
            );
        }
        assert!(returned > 0, "{dir_sync:?}: no cut after init returned");
    }
}

#[test]
fn a_half_made_repository_whose_store_does_not_open_is_kept_and_named() {
    let mut machine = Machine::new(1);
    machine.run(|env| async move {
        let file = repo().join("meta").join("meta.redb");
        write(env.fs(), &file, &[0x5a; 5000]);
        let before = listing(env.fs(), &repo());
        let error = init(&env).await.unwrap_err();
        match &error {
            OpenError::Meta {
                file: at,
                half_made,
                error,
            } => {
                assert_eq!((at, *half_made), (&file, true));
                assert!(matches!(error, MetaError::Corrupt(_)), "{error:?}");
            }
            other => panic!("{other:?}"),
        }
        let message = error.to_string();
        assert!(
            message.contains("half made") && message.contains(&display(&file)),
            "{message}"
        );
        // The lock and its turnstile are all it added.
        let after: Vec<_> = listing(env.fs(), &repo())
            .into_iter()
            .filter(|(path, _, _)| {
                !["lock", "intent", "objects"]
                    .iter()
                    .any(|name| path == Path::new(name))
            })
            .collect();
        assert_eq!(after, before);

        // A store of objects that is a file is no directory: the same. (The metadata store
        // opens first, so the failed making above made no `objects`.)
        env.fs().remove_file(&file).unwrap();
        assert!(env.fs().metadata(&repo().join("objects")).is_err());
        write(env.fs(), &repo().join("objects"), b"not a directory");
        match init(&env).await.unwrap_err() {
            OpenError::Objects { dir, half_made, .. } => {
                assert_eq!((dir, half_made), (repo().join("objects"), true));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            listing(env.fs(), &repo())
                .iter()
                .find(|(path, _, _)| path == Path::new("objects")),
            Some(&(
                PathBuf::from("objects"),
                EntryKind::File,
                Some(b"not a directory".to_vec())
            ))
        );
    });
}

#[test]
fn a_repository_whose_init_returned_survives_a_power_cut() {
    for dir_sync in [DirSync::Journal, DirSync::Own] {
        for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
            for seed in 0..4 {
                let faults = DiskFaults {
                    crash_mode: mode,
                    ..DiskFaults::default()
                };
                let mut machine = Machine::with_disk(seed, faults, dir_sync);
                // Held when the power goes, never closed.
                let held = Rc::new(RefCell::new(None));
                let keep = held.clone();
                machine.run(move |env| async move {
                    *keep.borrow_mut() = Some(init(&env).await.unwrap());
                });
                machine.crash();
                drop(held);
                let opened = machine.run(|env| async move { open(&env).await.map(drop) });
                assert!(
                    opened.is_ok(),
                    "{dir_sync:?}, {mode:?}, seed {seed}: {opened:?}"
                );
            }
        }
    }
}
