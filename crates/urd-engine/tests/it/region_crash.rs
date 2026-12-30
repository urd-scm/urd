//! A removal of a region cut by a power loss, at moments spread over the whole removal: on
//! a repository of `urd-local` in the simulation, the host loses its power, boots, opens the
//! repository and finishes the removals that stopped. Whatever the moment, the record and
//! the stores agree after: the region is there with its contents in its namespace, or it is
//! gone, its namespace dropped and its contents public; and every file of the head reads
//! from the namespace its path has.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{changes, changeset, default_ws, encoded, path, write};
use urd_engine::{Engine, Region, RepoApi};
use urd_env::sim::{CrashMode, DiskFaults, Sim, SimBuilder};
use urd_local::{Local, Options};
use urd_store::{Namespace, ObjectBackend, RegionId};
use urd_types::id::ContentId;

const HOST: &str = "repo";

/// The files of the head: two in the region, one public.
const FILES: [(&str, &[u8]); 3] = [
    ("README", b"read me\n"),
    ("people/ada.txt", b"ada\n"),
    ("people/team/bob.txt", b"bob\n"),
];

fn hr() -> RegionId {
    RegionId::new("hr").unwrap()
}

/// What the host and the test share.
#[derive(Default)]
struct Shared {
    /// 1 once the repository is made, 2 once the region is removed.
    phase: AtomicUsize,
    /// 1 once the test lets the removal start.
    go: AtomicUsize,
    /// The boots of the host so far.
    boots: AtomicUsize,
    /// What the check after the power loss found, whether the region is still there or
    /// how the record and the stores disagree: `None` until it ran.
    verdict: Mutex<Option<Result<bool, String>>>,
}

/// A simulation of the host: at its first boot, it makes the repository with the region
/// `hr` over `people` and a changeset of [`FILES`], then removes the region once the test
/// says so; at each later boot, it opens the repository and checks it.
fn simulation(shared: &Arc<Shared>) -> Sim<'static> {
    let mut sim = SimBuilder::new(5).duration(Duration::from_hours(1)).build();
    let host = Arc::clone(shared);
    sim.host(HOST, move |env| {
        let shared = Arc::clone(&host);
        async move {
            let dir = Path::new("/repo");
            if shared.boots.fetch_add(1, Ordering::SeqCst) == 0 {
                let local = Local::init(env.clone(), dir, Options::default())
                    .await
                    .unwrap();
                let meta = local.meta().clone();
                let (engine, _) = Engine::init(env.clone(), local.clone(), meta)
                    .await
                    .unwrap();
                engine
                    .set_region(&Region::new(hr(), path("people")))
                    .await
                    .unwrap();
                let map = engine.regions().await.unwrap();
                for (file, bytes) in FILES {
                    engine
                        .put_contents_in(&map.namespace_of(&path(file)), vec![bytes.to_vec()])
                        .await
                        .unwrap();
                }
                let made = changeset(
                    &[],
                    changes(FILES.iter().map(|(file, bytes)| (*file, write(bytes)))),
                    1_767_225_600_000,
                );
                let (bytes, _) = encoded(&made);
                engine
                    .create_changesets(&default_ws(), vec![bytes], 1)
                    .await
                    .unwrap();
                shared.phase.store(1, Ordering::SeqCst);
                while shared.go.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                engine.remove_region(&hr()).await.unwrap();
                shared.phase.store(2, Ordering::SeqCst);
            } else {
                let local = Local::open(env.clone(), dir, Options::default())
                    .await
                    .unwrap();
                let meta = local.meta().clone();
                let engine = Engine::open(env.clone(), local.clone(), meta)
                    .await
                    .unwrap();
                engine.finish_region_removals().await.unwrap();
                let verdict = check(&engine, &local).await;
                *shared.verdict.lock().unwrap() = Some(verdict);
                local.close().await.unwrap();
            }
            std::future::pending::<std::io::Result<()>>().await
        }
    })
    .unwrap();
    sim
}

/// Whether the record and the stores of the repository agree, as the module says: if so,
/// whether the region is still there.
async fn check<E: urd_env::Env, M: urd_meta::MetaBackend>(
    engine: &Engine<E, Local<E>, M>,
    local: &Local<E>,
) -> Result<bool, String> {
    let map = engine.regions().await.map_err(|e| e.to_string())?;
    let held = local.regions_held().await.map_err(|e| e.to_string())?;
    if map.contains(&hr()) {
        if !held.contains(&hr()) {
            return Err("the region is there, and its namespace is not".to_owned());
        }
    } else {
        if held.contains(&hr()) {
            return Err(format!(
                "the region is gone, and its namespace held: {held:?}"
            ));
        }
        let log = engine
            .region_log(Some(&hr()), None, 10)
            .await
            .map_err(|e| e.to_string())?;
        if log
            .changes
            .last()
            .is_none_or(|change| change.after.is_some())
        {
            return Err("the region is gone, and the log does not say so".to_owned());
        }
    }
    for (file, bytes) in FILES {
        let ns: Namespace = map.namespace_of(&path(file));
        let read = engine
            .read_content_in(&ns, ContentId::of(bytes))
            .await
            .map_err(|e| e.to_string())?;
        if read.as_deref() != Some(bytes) {
            return Err(format!("`{file}` does not read in {ns:?}: {read:?}"));
        }
    }
    Ok(map.contains(&hr()))
}

/// Steps `sim` until the host is at `phase`.
fn until(sim: &mut Sim<'_>, shared: &Shared, phase: usize) {
    while shared.phase.load(Ordering::SeqCst) < phase {
        assert!(
            sim.step().unwrap(),
            "the simulation ended before phase {phase}"
        );
    }
}

#[test]
fn a_removal_cut_by_a_power_loss_at_any_moment_leaves_the_record_and_the_stores_agreeing() {
    // The removal whole, to know how many events it takes.
    let shared = Arc::new(Shared::default());
    let mut sim = simulation(&shared);
    until(&mut sim, &shared, 1);
    let start = sim.trace().len();
    shared.go.store(1, Ordering::SeqCst);
    until(&mut sim, &shared, 2);
    let length = sim.trace().len() - start;
    assert!(length > 10, "{length} events");
    drop(sim);

    let points = 40;
    // How many cuts left the region there, and how many left it gone.
    let (mut there, mut gone) = (0, 0);
    for point in 0..=points {
        for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
            let shared = Arc::new(Shared::default());
            let mut sim = simulation(&shared);
            until(&mut sim, &shared, 1);
            shared.go.store(1, Ordering::SeqCst);
            let at = start + length * point / points;
            while sim.trace().len() < at && shared.phase.load(Ordering::SeqCst) < 2 {
                assert!(sim.step().unwrap());
            }
            let faults = DiskFaults {
                crash_mode: mode,
                ..DiskFaults::default()
            };
            sim.set_disk_faults(HOST, faults).unwrap();
            sim.crash(HOST).unwrap();
            sim.restart(HOST).unwrap();
            let verdict = loop {
                if let Some(verdict) = shared.verdict.lock().unwrap().take() {
                    break verdict;
                }
                assert!(sim.step().unwrap(), "the check never ran");
            };
            match verdict {
                Ok(true) => there += 1,
                Ok(false) => gone += 1,
                Err(why) => panic!("cut at {point}/{points} of the removal ({mode:?}): {why}"),
            }
        }
    }
    // The cuts land before the record changed, and after.
    assert!(there > 0 && gone > 0, "{there} there, {gone} gone");
}
