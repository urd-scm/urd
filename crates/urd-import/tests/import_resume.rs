//! The import cut by power cuts, in the simulation: an import stopped anywhere, run again,
//! ends as an import never stopped, and does at most one batch again.
//!
//! A host imports a history held in memory into a repository of `urd-local` on its
//! simulated disk, which defers durability to the barriers the import makes. A seeded
//! nemesis cuts the power at random moments, in both of the disk's crash modes, and at two
//! points chosen on purpose: right after a batch's map is written and before its barrier,
//! and right after a ref or a tag is made. After each cut the host boots and runs the same
//! import again. Once one finishes, the power is cut one last time, and the host reads what
//! the repository holds: each commit's changeset, every ref and every tag. It must be what
//! an import never cut gives, in memory; and no run may put again more than one batch of
//! changesets that an earlier run put.
//!
//! `URD_IMPORT_SEEDS` sets the number of seeds (12 by default); `URD_IMPORT_DIR_SYNC` what a
//! sync of a directory makes durable, `journal` (the default) or `own`.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod imports;
mod support;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use urd_engine::{Engine, RepoApi as _};
use urd_env::RealEnv;
use urd_env::sim::{CrashMode, DirSync, DiskFaults, SimBuilder, SimEnv, Trace};
use urd_import::config::Config;
use urd_import::memory::MemoryRepository;
use urd_import::pipeline::{Import, Limits, import};
use urd_local::{Local, OpenError, Options};
use urd_types::id::ChangesetId;

use imports::probe::{Hold, Probe, Seen};
use imports::{End, end_state, in_memory, memory_api, memory_history, proposal, source};

/// The host that runs the repository.
const HOST: &str = "repo";

/// Small segments, so that the store of objects starts new ones often.
const SEGMENT_SIZE: u64 = 16 << 10;

/// What the test keeps outside the simulation.
#[derive(Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each is a fact the host and the test tell each other"
)]
struct Record {
    /// Whether the repository was made: then a host that finds none has lost it.
    made: bool,
    /// What each run put and saw, in order.
    runs: Vec<Arc<Mutex<Seen>>>,
    /// Whether an import answered, and its repository closed.
    finished: bool,
    /// Whether the repository is to be read, and what it held once read.
    checking: bool,
    end: Option<End>,
    /// Whether every changeset mapped reads back.
    readable: bool,
    /// What went wrong other than by the power.
    violations: Vec<String>,
}

type Shared = Arc<Mutex<Record>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a trial gave.
struct Outcome {
    trace: Trace,
    cuts: usize,
    /// The cuts between a map and its barrier, and right after a ref or a tag.
    holds: [usize; 2],
    /// The most changesets a run put again.
    redone: usize,
    batch: usize,
}

/// The disk when nothing is wrong: an operation takes 10 to 100 µs and a sync 1 to 4 ms.
fn healthy() -> DiskFaults {
    DiskFaults {
        min_latency: Duration::from_micros(10),
        max_latency: Duration::from_micros(100),
        min_sync_latency: Duration::from_millis(1),
        max_sync_latency: Duration::from_millis(4),
        ..DiskFaults::default()
    }
}

/// What a sync of a directory makes durable, as `URD_IMPORT_DIR_SYNC` says.
fn dir_sync() -> DirSync {
    match std::env::var("URD_IMPORT_DIR_SYNC").as_deref() {
        Ok("own") => DirSync::Own,
        Ok("journal") | Err(_) => DirSync::Journal,
        Ok(other) => panic!("URD_IMPORT_DIR_SYNC={other}: `journal` or `own`"),
    }
}

/// The import of a trial: its batches, readers and limits drawn from `seed`.
fn import_of(repo: &MemoryRepository, seed: u64) -> Import {
    let limits = if seed.is_multiple_of(3) {
        Limits {
            commits: 2,
            blobs: 2,
            trees: 1 << 10,
        }
    } else {
        Limits::default()
    };
    Import::new(source(), Config::default())
        .with_proposal(&proposal(repo))
        .with_batch(2 + usize::try_from(seed % 4).unwrap())
        .with_readers(1 + usize::try_from(seed % 3).unwrap())
        .with_limits(limits)
}

/// The commits an import of `repo` walks.
fn walked(repo: &MemoryRepository, import_: &Import) -> Vec<urd_git::oid::Oid> {
    use urd_import::source::Repository as _;
    let reach: Vec<_> = import_
        .refs
        .iter()
        .map(|choice| choice.reference.target)
        .chain(import_.tags.iter().map(|named| named.reference.target))
        .collect();
    repo.commits(&reach, &[])
        .unwrap()
        .map(|commit| commit.unwrap().id)
        .collect()
}

/// What an import never cut ends in, in memory.
fn reference(repo: &MemoryRepository, import_: &Import, commits: &[urd_git::oid::Oid]) -> End {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let api = memory_api().await;
        import(
            &RealEnv::new(),
            repo.clone(),
            &api,
            in_memory(),
            import_.clone(),
        )
        .await
        .unwrap();
        end_state(&api, &source(), commits).await
    })
}

/// Opens the repository, or makes it the first time: `None` if a cut left it unopenable
/// for now.
async fn open_or_make(env: &SimEnv, record: &Shared) -> Option<Local<SimEnv>> {
    let options = Options::default()
        .with_segment_size(SEGMENT_SIZE)
        .with_defer(true);
    let dir = std::path::Path::new("/repo");
    let opened = match Local::open(env.clone(), dir, options.clone()).await {
        Err(OpenError::NotARepository { .. }) if !lock(record).made => {
            Local::init(env.clone(), dir, options).await
        }
        opened => opened,
    };
    match opened {
        Ok(local) => {
            lock(record).made = true;
            Some(local)
        }
        Err(error) => {
            lock(record)
                .violations
                .push(format!("the repository did not open: {error}"));
            None
        }
    }
}

/// The software of the host, at each boot: the import, again, until one finishes; then,
/// once asked, a reading of what the repository holds.
async fn run_host(
    env: SimEnv,
    repo: MemoryRepository,
    import_: Import,
    commits: Vec<urd_git::oid::Oid>,
    record: Shared,
) -> std::io::Result<()> {
    let Some(local) = open_or_make(&env, &record).await else {
        return Ok(());
    };
    let (engine, _) = match Engine::init(env.clone(), local.clone(), local.meta().clone()).await {
        Ok(engine) => engine,
        Err(error) => {
            lock(&record)
                .violations
                .push(format!("the engine did not open: {error}"));
            return Ok(());
        }
    };
    let (finished, checking) = {
        let record = lock(&record);
        (record.finished, record.checking)
    };
    if checking {
        let end = end_state(&engine, &source(), &commits).await;
        let mapped: Vec<ChangesetId> = end.map.iter().filter_map(|(_, at)| *at).collect();
        let mut readable = true;
        for chunk in mapped.chunks(1000) {
            let read = engine.changesets(chunk).await.unwrap();
            readable &= read.iter().all(Option::is_some);
        }
        let mut record = lock(&record);
        record.end = Some(end);
        record.readable = readable;
        return Ok(());
    }
    if finished {
        std::future::pending::<()>().await;
    }
    let seen = Arc::new(Mutex::new(Seen::default()));
    lock(&record).runs.push(Arc::clone(&seen));
    let api = Probe::new(engine, seen);
    let barrier = {
        let local = local.clone();
        move || {
            let local = local.clone();
            async move { local.barrier().await }
        }
    };
    match import(&env, repo, &api, barrier, import_).await {
        Ok(_) => match local.close().await {
            Ok(()) => lock(&record).finished = true,
            Err(error) => lock(&record)
                .violations
                .push(format!("the close failed: {error}")),
        },
        Err(error) => lock(&record)
            .violations
            .push(format!("the import failed: {error}")),
    }
    std::future::pending::<()>().await;
    Ok(())
}

/// Runs the trial of `seed`.
#[allow(clippy::too_many_lines, reason = "one trial, step by step")]
fn trial(seed: u64) -> Outcome {
    let history = memory_history(seed, 15 + usize::try_from(seed % 25).unwrap());
    let import_ = import_of(&history.repo, seed);
    let commits = walked(&history.repo, &import_);
    let expected = reference(&history.repo, &import_, &commits);
    let batch = import_.batch;

    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_hours(1))
        .tick(Duration::from_millis(1))
        .dir_sync(dir_sync())
        .build();
    let record = Shared::default();
    {
        let (repo, import_, commits, record) = (
            history.repo.clone(),
            import_.clone(),
            commits.clone(),
            Arc::clone(&record),
        );
        sim.host(HOST, move |env| {
            run_host(
                env,
                repo.clone(),
                import_.clone(),
                commits.clone(),
                Arc::clone(&record),
            )
        })
        .unwrap();
    }
    let mut rng = sim.rng("nemesis");
    let mut faults = healthy();
    sim.set_disk_faults(HOST, faults.clone()).unwrap();
    let (mut cuts, mut holds) = (0, [0, 0]);
    // The runs started before the last cut, all of them cut.
    let mut cut_runs = 0;
    let most = 2 + rng.index(4);
    while cuts < most && !lock(&record).finished {
        // At a point chosen on purpose, or at any moment.
        if rng.below(2) == 0 {
            // The run the host started after the last cut, once it has started.
            let deadline = sim.elapsed() + Duration::from_secs(10);
            while lock(&record).runs.len() <= cut_runs && sim.elapsed() < deadline {
                sim.step().unwrap();
            }
            let Some(run) = lock(&record).runs.get(cut_runs).cloned() else {
                continue;
            };
            let point = {
                let probed = lock(&run);
                if rng.below(3) == 0 {
                    Hold::AfterRef(probed.refs + 1 + rng.index(3))
                } else {
                    Hold::AfterMap(probed.maps + 1 + rng.index(3))
                }
            };
            lock(&run).hold = Some(point);
            let deadline = sim.elapsed() + Duration::from_secs(10);
            while !lock(&run).held && !lock(&record).finished && sim.elapsed() < deadline {
                sim.step().unwrap();
            }
            if !lock(&run).held {
                lock(&run).hold = None;
                continue;
            }
            holds[usize::from(matches!(point, Hold::AfterRef(_)))] += 1;
        } else {
            let pause = Duration::from_micros(500 + rng.below(60_000));
            sim.run_for(pause).unwrap();
        }
        faults.crash_mode = if rng.below(2) == 0 {
            CrashMode::Prefix
        } else {
            CrashMode::AnySubset
        };
        sim.set_disk_faults(HOST, faults.clone()).unwrap();
        sim.crash(HOST).unwrap();
        cut_runs = lock(&record).runs.len();
        sim.restart(HOST).unwrap();
        cuts += 1;
    }
    // Then the import runs to its end.
    let deadline = sim.elapsed() + Duration::from_secs(600);
    while !lock(&record).finished {
        assert!(
            sim.elapsed() < deadline && lock(&record).violations.is_empty(),
            "seed {seed}: no import finished: {:?}",
            lock(&record).violations
        );
        sim.step().unwrap();
    }
    // A last cut, so that what is read is what is durable.
    lock(&record).checking = true;
    sim.crash(HOST).unwrap();
    sim.restart(HOST).unwrap();
    let deadline = sim.elapsed() + Duration::from_secs(60);
    while lock(&record).end.is_none() {
        assert!(sim.elapsed() < deadline, "seed {seed}: never read");
        sim.step().unwrap();
    }

    let record = lock(&record);
    assert_eq!(record.violations, Vec::<String>::new(), "seed {seed}");
    let end = record.end.clone().unwrap();
    assert_eq!(end.map, expected.map, "seed {seed}: the map");
    assert_eq!(end.refs, expected.refs, "seed {seed}: the refs");
    assert_eq!(end.tags, expected.tags, "seed {seed}: the tags");
    assert!(
        record.readable,
        "seed {seed}: a changeset mapped does not read"
    );
    // No run put again more than one batch of what earlier runs put.
    let mut put: BTreeSet<ChangesetId> = BTreeSet::new();
    let mut redone = 0;
    for (n, run) in record.runs.iter().enumerate() {
        let run = lock(run);
        let again = run.puts.iter().filter(|id| put.contains(*id)).count();
        assert!(
            again <= batch,
            "seed {seed}: run {n} put {again} changesets again, more than a batch of {batch}"
        );
        redone = redone.max(again);
        put.extend(&run.puts);
    }
    Outcome {
        trace: sim.trace(),
        cuts,
        holds,
        redone,
        batch,
    }
}

/// The number of seeds: `URD_IMPORT_SEEDS`, 12 by default.
fn seeds() -> u64 {
    std::env::var("URD_IMPORT_SEEDS")
        .ok()
        .and_then(|seeds| seeds.parse().ok())
        .unwrap_or(12)
}

#[test]
fn an_import_cut_anywhere_and_run_again_ends_as_one_never_cut() {
    let (mut cuts, mut holds, mut redone, mut most) = (0, [0, 0], 0, 0);
    for seed in 0..seeds() {
        let outcome = trial(seed);
        assert!(outcome.batch >= 2);
        cuts += outcome.cuts;
        holds[0] += outcome.holds[0];
        holds[1] += outcome.holds[1];
        redone += outcome.redone;
        most = most.max(outcome.redone);
    }
    println!(
        "{} seeds: {cuts} power cuts, {} between a map and its barrier, {} right after a ref \
         or a tag; at most {most} changesets put again by a run ({redone} over the seeds' \
         worst runs)",
        seeds(),
        holds[0],
        holds[1]
    );
    assert!(cuts > 0, "no cut");
    assert!(holds[0] > 0, "no cut between a map and its barrier");
    assert!(holds[1] > 0, "no cut right after a ref or a tag");
}

#[test]
fn the_same_seed_twice_gives_the_same_trace() {
    for seed in [3, 4] {
        let (a, b) = (trial(seed), trial(seed));
        assert!(a.trace == b.trace, "seed {seed}: the traces differ");
        assert_eq!((a.cuts, a.holds), (b.cuts, b.holds));
        assert!(a.trace.len() > 100, "a trace of {} events", a.trace.len());
    }
}
