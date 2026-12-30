//! The copy of the history of a region's folder, and the removal of a region whose history
//! was copied, cut by a power loss at moments spread over the whole of each: on a
//! repository of `urd-local` in the simulation, the host loses its power, boots, opens the
//! repository, finishes the removals that stopped and runs the copies that wait. Whatever
//! the moment, the repository ends as an uncut run leaves it: the region active, every past
//! version of its files read through it, the public copies no public path uses withdrawn
//! and the others not; or, for a removal, the region gone and every past version public.
//! A removal cut before the region's record changed leaves it there, its contents read
//! through it and, as for any removal cut there, maybe public already: run again, it ends.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{changes, changeset, default_ws, encoded, path, write};
use urd_engine::state::{REGION_COPY_PREFIX, WITHDRAWN_PREFIX};
use urd_engine::{Engine, Region, RegionState, RepoApi};
use urd_env::sim::{CrashMode, DiskFaults, Sim, SimBuilder};
use urd_local::{Local, Options};
use urd_meta::{KeyRange, MetaBackend};
use urd_store::{Namespace, ObjectBackend, RegionId};
use urd_types::changeset::FileChange;
use urd_types::id::{ChangesetId, ContentId};

const HOST: &str = "repo";

/// The changesets of the history, one on the other.
const CHANGESETS: usize = 4;

/// The files each writes in `people`, removing those of the one before: enough for the copy
/// to put its contents in more than one call, and to say how far it is between two
/// changesets, whose trees then hold contents that no later tree holds.
const FILES: usize = 100;

fn hr() -> RegionId {
    RegionId::new("hr").unwrap()
}

/// The bytes of file `file` of changeset `changeset`.
fn bytes(changeset: usize, file: usize) -> Vec<u8> {
    format!("{changeset}/{file}\n").into_bytes()
}

/// Every file each changeset of the history writes, a path and its bytes: in `people` the
/// files of the changeset, `people/ada.txt` changed by each, one file of bytes `README`
/// holds too; `README` outside it.
fn history() -> Vec<Vec<(String, Vec<u8>)>> {
    (0..CHANGESETS)
        .map(|changeset| {
            let mut files: Vec<(String, Vec<u8>)> = (0..FILES)
                .map(|file| (file_path(changeset, file), bytes(changeset, file)))
                .collect();
            files.push(("people/ada.txt".to_owned(), bytes(99, changeset)));
            if changeset == 0 {
                files.push(("README".to_owned(), b"read me\n".to_vec()));
                files.push(("people/readme.txt".to_owned(), b"read me\n".to_vec()));
            }
            files
        })
        .collect()
}

/// The path of file `file` of changeset `changeset`.
fn file_path(changeset: usize, file: usize) -> String {
    format!("people/c{changeset}/f{file}.txt")
}

/// The contents of the region's past, and whether a public path holds each.
fn contents() -> Vec<(ContentId, Vec<u8>, bool)> {
    let mut seen = BTreeSet::new();
    let mut contents = Vec::new();
    for files in history() {
        for (file, bytes) in files {
            let id = ContentId::of(&bytes);
            if file.starts_with("people/") && seen.insert(id) {
                let public = bytes == b"read me\n";
                contents.push((id, bytes, public));
            }
        }
    }
    contents
}

/// What the host and the test share.
#[derive(Default)]
struct Shared {
    /// 1 once the repository is made and the region set, 2 once the step cut is done.
    phase: AtomicUsize,
    /// 1 once the test lets the step start.
    go: AtomicUsize,
    /// The boots of the host so far.
    boots: AtomicUsize,
    /// What the check after the power loss found: whether the region is still there, or
    /// how the repository is not as it should be. `None` until it ran.
    verdict: Mutex<Option<Result<bool, String>>>,
}

/// The step that the power loss cuts.
#[derive(Clone, Copy, Debug)]
enum Step {
    /// The copy of the history of the region's folder.
    Copy,
    /// The removal of the region, its history copied.
    Remove,
}

/// A simulation of the host: at its first boot, it makes the repository with the history of
/// [`history`] and sets the region `hr` over `people` (copied first for a removal), then
/// runs `step` once the test says so; at each later boot, it opens the repository, finishes
/// what was cut, and checks it.
fn simulation(shared: &Arc<Shared>, step: Step) -> Sim<'static> {
    let mut sim = SimBuilder::new(7).duration(Duration::from_hours(2)).build();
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
                let mut parents: Vec<ChangesetId> = Vec::new();
                let mut version = 1;
                for (number, files) in history().into_iter().enumerate() {
                    let all: Vec<Vec<u8>> = files.iter().map(|(_, bytes)| bytes.clone()).collect();
                    engine.put_contents(all).await.unwrap();
                    let removed: Vec<String> = (0..FILES)
                        .filter(|_| number > 0)
                        .map(|file| file_path(number - 1, file))
                        .collect();
                    let made = changeset(
                        &parents,
                        changes(
                            files
                                .iter()
                                .map(|(file, bytes)| (file.as_str(), write(bytes)))
                                .chain(
                                    removed
                                        .iter()
                                        .map(|file| (file.as_str(), FileChange::Delete)),
                                ),
                        ),
                        1_767_225_600_000 + i64::try_from(number).unwrap(),
                    );
                    let (bytes, id) = encoded(&made);
                    version = engine
                        .create_changesets(&default_ws(), vec![bytes], version)
                        .await
                        .unwrap()
                        .version;
                    parents = vec![id];
                }
                let set = engine
                    .set_region(&Region::new(hr(), path("people")).reading(["ada"]))
                    .await
                    .unwrap();
                assert!(set.state.is_copying());
                if matches!(step, Step::Remove) {
                    engine.copy_regions().await.unwrap();
                }
                shared.phase.store(1, Ordering::SeqCst);
                while shared.go.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                match step {
                    Step::Copy => assert_eq!(engine.copy_regions().await.unwrap(), [hr()]),
                    Step::Remove => engine.remove_region(&hr()).await.unwrap(),
                }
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
                engine.copy_regions().await.unwrap();
                let verdict = check(&engine, &local, step).await;
                *shared.verdict.lock().unwrap() = Some(verdict);
                local.close().await.unwrap();
            }
            std::future::pending::<std::io::Result<()>>().await
        }
    })
    .unwrap();
    sim
}

/// Whether the repository is as an uncut run of `step` leaves it, as the module says: if
/// so, whether the region is still there.
async fn check<E: urd_env::Env, M: MetaBackend>(
    engine: &Engine<E, Local<E>, M>,
    local: &Local<E>,
    step: Step,
) -> Result<bool, String> {
    let fail = |error: urd_engine::Error| error.to_string();
    let map = engine.regions().await.map_err(fail)?;
    let held = local.regions_held().await.map_err(|e| e.to_string())?;
    let jobs = local
        .meta()
        .scan(KeyRange::prefix(REGION_COPY_PREFIX), 10)
        .await
        .map_err(|e| e.to_string())?
        .value;
    if !jobs.is_empty() {
        return Err(format!("{} copies left", jobs.len()));
    }
    let withdrawn = local
        .meta()
        .scan(KeyRange::prefix(WITHDRAWN_PREFIX), 10_000)
        .await
        .map_err(|e| e.to_string())?
        .value
        .len();
    let ada = engine.clone().checked_for("ada");
    let hr_ns = Namespace::Region(hr());
    let there = map.contains(&hr());
    if there {
        let region = map.get(&hr()).unwrap();
        if region.state != RegionState::Active {
            return Err(format!("the region is {:?}", region.state));
        }
        if !held.contains(&hr()) {
            return Err("the region is there, and its namespace is not".to_owned());
        }
    } else if held.contains(&hr()) {
        return Err(format!(
            "the region is gone, and its namespace held: {held:?}"
        ));
    }
    let mut hidden = 0;
    for (id, bytes, public_path) in contents() {
        let public = engine.read_content(id).await.map_err(fail)?;
        if there {
            let read = ada.read_content_in(&hr_ns, id).await.map_err(fail)?;
            if read.as_deref() != Some(&bytes[..]) {
                return Err(format!("{id} does not read through the region"));
            }
            if matches!(step, Step::Remove) {
                continue;
            }
            if public.is_some() != public_path {
                return Err(format!(
                    "{id}, at a public path: {public_path}, read in public: {}",
                    public.is_some()
                ));
            }
            hidden += usize::from(!public_path);
        } else if public.as_deref() != Some(&bytes[..]) {
            return Err(format!("{id} is not public with the region gone"));
        }
    }
    if withdrawn != hidden && !(there && matches!(step, Step::Remove)) {
        return Err(format!("{withdrawn} copies withdrawn, {hidden} to be"));
    }
    if there && matches!(step, Step::Remove) {
        // Run again, the removal ends.
        engine.remove_region(&hr()).await.map_err(fail)?;
        for (id, bytes, _) in contents() {
            let public = engine.read_content(id).await.map_err(fail)?;
            if public.as_deref() != Some(&bytes[..]) {
                return Err(format!("{id} is not public with the region removed again"));
            }
        }
    }
    if engine
        .read_content(ContentId::of(b"read me\n"))
        .await
        .map_err(fail)?
        .is_none()
    {
        return Err("README does not read".to_owned());
    }
    Ok(there)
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

/// Cuts `step` at `points` moments spread over it, each in both crash modes, and checks the
/// repository after each: how many cuts left the region there, and how many left it gone.
fn cut_everywhere(step: Step, points: usize) -> (usize, usize) {
    // The step whole, to know how many events it takes.
    let shared = Arc::new(Shared::default());
    let mut sim = simulation(&shared, step);
    until(&mut sim, &shared, 1);
    let start = sim.trace().len();
    shared.go.store(1, Ordering::SeqCst);
    until(&mut sim, &shared, 2);
    let length = sim.trace().len() - start;
    assert!(length > 10, "{length} events");
    drop(sim);

    let (mut there, mut gone) = (0, 0);
    for point in 0..=points {
        for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
            let shared = Arc::new(Shared::default());
            let mut sim = simulation(&shared, step);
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
                Err(why) => panic!("{step:?} cut at {point}/{points} ({mode:?}): {why}"),
            }
        }
    }
    (there, gone)
}

#[test]
fn a_copy_cut_by_a_power_loss_at_any_moment_goes_on_at_the_next_opening_to_the_same_end() {
    let (there, gone) = cut_everywhere(Step::Copy, 30);
    assert_eq!(gone, 0, "{there} there, {gone} gone");
}

#[test]
fn a_removal_of_a_copied_region_cut_by_a_power_loss_leaves_it_whole_or_gone() {
    let (there, gone) = cut_everywhere(Step::Remove, 20);
    // The cuts land before the record changed, and after.
    assert!(there > 0 && gone > 0, "{there} there, {gone} gone");
}
