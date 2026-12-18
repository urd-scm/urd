//! The import cut by power cuts, in the simulation: an import stopped anywhere, run again,
//! ends as an import never stopped; at no moment does the map name a changeset that is not
//! durable; and a run writes again at most the two batches an import has in flight.
//!
//! A host imports a history held in memory into a repository of `urd-local` on its
//! simulated disk, which defers durability to the barriers the import makes. A seeded
//! nemesis cuts the power at random moments, in both of the disk's crash modes, and at
//! three points chosen on purpose: right after a batch's map is written, while a barrier
//! runs (held before it starts, as the next batch is put), and right after a ref or a tag
//! is made. After each cut the host boots, checks that every changeset the map names reads,
//! and runs the same import again. Once one finishes, the power is cut one last time, and
//! the host reads what the repository holds: each commit's changeset, every ref and every
//! tag. It must be what an import never cut gives, in memory.
//!
//! A batch's map is written once its barrier has made its changesets durable, and is made
//! durable by the next barrier. So a run puts again at most three batches of what earlier
//! runs put: the two in flight at the cut, lost, and the one before them, durable but not
//! yet mapped, whose put writes nothing.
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

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use urd_engine::Engine;
use urd_env::RealEnv;
use urd_env::sim::{CrashMode, DirSync, DiskFaults, Sim, SimBuilder, SimEnv, Trace};
use urd_import::config::Config;
use urd_import::memory::MemoryRepository;
use urd_import::pipeline::{Import, Limits, import};
use urd_local::{Local, OpenError, Options};

use imports::probe::{Hold, Probe, Seen, redone};
use imports::{
    End, MemoryHistory, end_state, in_memory, mapped_unreadable, memory_api, memory_history,
    proposal, source,
};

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
    /// The cuts right after a map is written, while a barrier runs, and right after a ref
    /// or a tag.
    holds: [usize; 3],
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

/// The software of the host, at each boot: a check that every changeset the map names
/// reads, then the import, again, until one finishes; then, once asked, a reading of what
/// the repository holds.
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
    let (end, unreadable) = mapped_unreadable(&engine, &source(), &commits).await;
    if checking {
        let mut record = lock(&record);
        record.end = Some(end);
        record.readable = unreadable.is_empty();
        return Ok(());
    }
    if !unreadable.is_empty() {
        lock(&record).violations.push(format!(
            "after a cut, the map names changesets that are not there, of {unreadable:?}"
        ));
        return Ok(());
    }
    if finished {
        std::future::pending::<()>().await;
    }
    let seen = Arc::new(Mutex::new(Seen::default()));
    lock(&record).runs.push(Arc::clone(&seen));
    let api = Probe::new(engine, seen).looking_before_put();
    let barrier = {
        let (local, api) = (local.clone(), api.clone());
        move || {
            let (local, api) = (local.clone(), api.clone());
            async move { api.barrier(local.barrier()).await }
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

/// A simulation of `seed` whose host imports `history` as `import_` says, the commits it
/// walks being `commits`, its disk healthy; and what the test keeps of it.
fn simulation(
    seed: u64,
    history: &MemoryHistory,
    import_: &Import,
    commits: &[urd_git::oid::Oid],
) -> (Sim<'static>, Shared) {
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
            commits.to_vec(),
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
    sim.set_disk_faults(HOST, healthy()).unwrap();
    (sim, record)
}

/// Runs the host of `sim` until an import finishes, then cuts the power once more and has
/// the host read what the repository holds: checks that it is `expected`.
fn finish_and_check(seed: u64, sim: &mut Sim<'static>, record: &Shared, expected: &End) {
    let deadline = sim.elapsed() + Duration::from_secs(600);
    while !lock(record).finished {
        assert!(
            sim.elapsed() < deadline && lock(record).violations.is_empty(),
            "seed {seed}: no import finished: {:?}",
            lock(record).violations
        );
        sim.step().unwrap();
    }
    // A last cut, so that what is read is what is durable.
    lock(record).checking = true;
    sim.crash(HOST).unwrap();
    sim.restart(HOST).unwrap();
    let deadline = sim.elapsed() + Duration::from_secs(60);
    while lock(record).end.is_none() {
        assert!(sim.elapsed() < deadline, "seed {seed}: never read");
        sim.step().unwrap();
    }
    let record = lock(record);
    assert_eq!(record.violations, Vec::<String>::new(), "seed {seed}");
    let end = record.end.clone().unwrap();
    assert_eq!(end.map, expected.map, "seed {seed}: the map");
    assert_eq!(end.refs, expected.refs, "seed {seed}: the refs");
    assert_eq!(end.tags, expected.tags, "seed {seed}: the tags");
    assert!(
        record.readable,
        "seed {seed}: a changeset mapped does not read"
    );
}

/// Runs the trial of `seed`.
#[allow(clippy::too_many_lines, reason = "one trial, step by step")]
fn trial(seed: u64) -> Outcome {
    let history = memory_history(seed, 15 + usize::try_from(seed % 25).unwrap());
    let import_ = import_of(&history.repo, seed);
    let commits = walked(&history.repo, &import_);
    let expected = reference(&history.repo, &import_, &commits);
    let batch = import_.batch;

    let (mut sim, record) = simulation(seed, &history, &import_, &commits);
    let mut rng = sim.rng("nemesis");
    let mut faults = healthy();
    let (mut cuts, mut holds) = (0, [0, 0, 0]);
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
                match rng.below(4) {
                    0 => Hold::AfterRef(probed.refs + 1 + rng.index(3)),
                    1 => Hold::InBarrier(probed.barriers + 1 + rng.index(3)),
                    _ => Hold::AfterMap(probed.maps + 1 + rng.index(3)),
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
            holds[match point {
                Hold::AfterMap(_) => 0,
                Hold::InBarrier(_) => 1,
                Hold::AfterRef(_) => 2,
            }] += 1;
            // While a barrier is held, the next batch is put: the cut comes during it.
            if matches!(point, Hold::InBarrier(_)) {
                sim.run_for(Duration::from_micros(rng.below(20_000)))
                    .unwrap();
            }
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
    finish_and_check(seed, &mut sim, &record, &expected);
    // No run wrote again more than the two batches in flight at a cut, nor put again more
    // than three batches of what earlier runs put.
    let mut most = 0;
    for (n, (again, written)) in redone(&lock(&record).runs).into_iter().enumerate() {
        assert!(
            written <= 2 * batch,
            "seed {seed}: run {n} wrote {written} changesets again, more than two batches of \
             {batch}"
        );
        assert!(
            again <= 3 * batch,
            "seed {seed}: run {n} put {again} changesets again, more than three batches of \
             {batch}"
        );
        most = most.max(again);
    }
    Outcome {
        trace: sim.trace(),
        cuts,
        holds,
        redone: most,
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
    let (mut cuts, mut holds, mut redone, mut most) = (0, [0, 0, 0], 0, 0);
    for seed in 0..seeds() {
        let outcome = trial(seed);
        assert!(outcome.batch >= 2);
        cuts += outcome.cuts;
        for (all, held) in holds.iter_mut().zip(outcome.holds) {
            *all += held;
        }
        redone += outcome.redone;
        most = most.max(outcome.redone);
    }
    println!(
        "{} seeds: {cuts} power cuts, {} right after a map, {} while a barrier runs, {} right \
         after a ref or a tag; at most {most} changesets put again by a run ({redone} over \
         the seeds' worst runs)",
        seeds(),
        holds[0],
        holds[1],
        holds[2]
    );
    assert!(cuts > 0, "no cut");
    assert!(holds[0] > 0, "no cut right after a map");
    assert!(holds[1] > 0, "no cut while a barrier runs");
    assert!(holds[2] > 0, "no cut right after a ref or a tag");
}

/// A power cut while a batch's barrier runs, held before it starts, and the next batch is
/// put meanwhile: no batch after that one is put while the barrier waits, only the maps of
/// durable batches are written, and the next run writes again at most those two batches;
/// it puts again the batch before them too, durable but not yet mapped, writing nothing.
#[test]
fn a_cut_while_a_barrier_runs_and_the_next_batch_is_put_writes_at_most_two_batches_again() {
    for (seed, mode) in [(1, CrashMode::Prefix), (2, CrashMode::AnySubset)] {
        let history = memory_history(seed, 40);
        let batch = 4;
        let import_ = Import::new(source(), Config::default())
            .with_proposal(&proposal(&history.repo))
            .with_batch(batch)
            .with_readers(1);
        let commits = walked(&history.repo, &import_);
        assert!(commits.len() > 6 * batch, "{} commits", commits.len());
        let expected = reference(&history.repo, &import_, &commits);
        let (mut sim, record) = simulation(seed, &history, &import_, &commits);

        // The first run: the barriers of the first two batches answer, that of the third is
        // held.
        let deadline = sim.elapsed() + Duration::from_secs(10);
        while lock(&record).runs.is_empty() {
            assert!(sim.elapsed() < deadline, "seed {seed}: no run started");
            sim.step().unwrap();
        }
        let run = Arc::clone(&lock(&record).runs[0]);
        lock(&run).hold = Some(Hold::InBarrier(3));
        let deadline = sim.elapsed() + Duration::from_secs(10);
        while !lock(&run).held {
            assert!(
                sim.elapsed() < deadline,
                "seed {seed}: the barrier was never asked"
            );
            sim.step().unwrap();
        }
        // The fourth batch is put while it waits, and no batch after it.
        let deadline = sim.elapsed() + Duration::from_secs(10);
        while lock(&run).puts.len() <= 3 * batch {
            assert!(
                sim.elapsed() < deadline,
                "seed {seed}: the next batch was not put while the barrier ran: {} put",
                lock(&run).puts.len()
            );
            sim.step().unwrap();
        }
        sim.run_for(Duration::from_secs(2)).unwrap();
        let put = lock(&run).puts.len();
        assert!(
            put <= 4 * batch,
            "seed {seed}: {put} changesets put while the third batch's barrier waits: more \
             than two batches in flight"
        );
        assert_eq!(
            lock(&run).maps,
            2,
            "seed {seed}: the maps of the durable batches only"
        );

        // The cut, then a run to the end.
        let mut faults = healthy();
        faults.crash_mode = mode;
        sim.set_disk_faults(HOST, faults).unwrap();
        sim.crash(HOST).unwrap();
        sim.restart(HOST).unwrap();
        finish_and_check(seed, &mut sim, &record, &expected);
        let redone = redone(&lock(&record).runs);
        assert_eq!(redone.len(), 2, "seed {seed}: one run after the cut");
        let (again, written) = redone[1];
        assert!(
            written <= 2 * batch,
            "seed {seed}: {written} changesets written again"
        );
        assert!(
            again <= 3 * batch,
            "seed {seed}: {again} changesets put again"
        );
        if mode == CrashMode::Prefix {
            // The third batch and what was put of the fourth were lost; the second's
            // changesets were durable, its map not.
            assert!(
                written > batch,
                "seed {seed}: {written} changesets written again"
            );
            assert!(
                again >= written + batch,
                "seed {seed}: {again} changesets put again, {written} written"
            );
        }
    }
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
