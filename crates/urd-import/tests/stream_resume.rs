//! The import of a stream cut by power cuts, in the simulation: an import stopped anywhere,
//! given the same stream again, ends as an import never stopped (the same map, refs and
//! tags); at no moment does the map name a changeset that is not durable; and a run writes
//! again at most the two batches an import has in flight.
//!
//! The streams are those `git fast-export` writes of histories made by git, drawn from
//! seeds, made before the simulation starts. A host imports one into a repository of
//! `urd-local` on its simulated disk, which defers durability to the barriers the import
//! makes. A seeded nemesis cuts the power at random moments, in both of the disk's crash
//! modes, and at three points chosen on purpose: right after a batch's map is written,
//! while a barrier runs (held before it starts, as the next batch is put), and right after
//! a ref or a tag is made. After each cut the host boots, checks that every changeset the
//! map names reads, and imports the stream again. Once one finishes, the power is cut one
//! last time, and the host reads what the repository holds.
//!
//! A batch's map is written once its barrier has made its changesets durable, and is made
//! durable by the next barrier. So a run puts again at most three batches of what earlier
//! runs put: the two in flight at the cut, lost, and the one before them, durable but not
//! yet mapped, whose put writes nothing.
//!
//! A stream cut short is the other way an import stops: it is refused, and the whole stream
//! given after it ends as one stream.
//!
//! `URD_STREAM_SEEDS` sets the number of seeds (8 by default).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the streams are made with git, on a real disk"
)]

mod imports;
mod streams;
mod support;

use std::io::Cursor;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use urd_engine::{Engine, RepoApi as _};
use urd_env::sim::{CrashMode, DiskFaults, Sim, SimBuilder, SimEnv};
use urd_git::oid::Oid;
use urd_import::stream::{StreamImport, import_stream};
use urd_local::{Local, OpenError, Options};

use imports::probe::{Hold, Probe, Seen, redone};
use imports::{End, end_state, mapped_unreadable, memory_api};
use streams::{import_bytes, import_of, source};
use support::Scratch;
use support::maker::{Seen as Made, make, references};

/// The host that runs the repository.
const HOST: &str = "repo";

/// Small segments, so that the store of objects starts new ones often.
const SEGMENT_SIZE: u64 = 16 << 10;

/// What the test keeps outside the simulation.
#[derive(Default)]
struct Record {
    made: bool,
    runs: Vec<Arc<Mutex<Seen>>>,
    finished: bool,
    checking: bool,
    end: Option<End>,
    violations: Vec<String>,
}

type Shared = Arc<Mutex<Record>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A stream of git's and the commits it holds, of `seed`; `None` without git.
fn stream_of(seed: u64) -> Option<(Vec<u8>, Vec<Oid>)> {
    let scratch = Scratch::new()?;
    let mut made = Made::default();
    let (repo, all) = make(&scratch, seed, &mut made);
    references(&scratch, &repo, &all, seed, &mut made);
    // The commits a stream of every reference holds: those they reach.
    let commits = support::ids(&scratch.ok_in(&repo, &["rev-list", "--all"], b""));
    let stream = scratch.ok_in(
        &repo,
        &[
            "fast-export",
            "--all",
            "--show-original-ids",
            "--reencode=no",
            "--mark-tags",
            "--signed-tags=verbatim",
            "--signed-commits=verbatim",
            "--tag-of-filtered-object=drop",
        ],
        b"",
    );
    Some((stream, commits))
}

/// The import of a trial: its batches drawn from `seed`.
fn import_of_seed(seed: u64) -> StreamImport {
    import_of().with_batch(2 + usize::try_from(seed % 4).unwrap())
}

/// What an import never cut ends in, in memory.
fn reference(stream: &[u8], import: StreamImport, commits: &[Oid]) -> End {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let api = memory_api().await;
        import_bytes(&api, stream, import).await.unwrap();
        end_state(&api, &source(), commits).await
    })
}

/// Opens the repository, or makes it the first time.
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
/// reads, then the import of the stream, again, until one finishes; then, once asked, a
/// reading of what the repository holds.
async fn run_host(
    env: SimEnv,
    stream: Arc<Vec<u8>>,
    import: StreamImport,
    commits: Vec<Oid>,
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
        lock(&record).end = Some(end);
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
    let input = Cursor::new(stream.as_ref().clone());
    match import_stream(&env, input, &api, barrier, import).await {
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

/// What a trial gave.
struct Outcome {
    trace: urd_env::sim::Trace,
    cuts: usize,
    /// The cuts right after a map is written, while a barrier runs, and right after a ref
    /// or a tag.
    holds: [usize; 3],
    redone: usize,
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

/// A simulation of `seed` whose host imports `stream` as `import` says, the commits it
/// holds being `commits`, its disk healthy; and what the test keeps of it.
fn simulation(
    seed: u64,
    stream: &Arc<Vec<u8>>,
    import: &StreamImport,
    commits: &[Oid],
) -> (Sim<'static>, Shared) {
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_hours(1))
        .tick(Duration::from_millis(1))
        .build();
    let record = Shared::default();
    {
        let (stream, import, commits, record) = (
            Arc::clone(stream),
            import.clone(),
            commits.to_vec(),
            Arc::clone(&record),
        );
        sim.host(HOST, move |env| {
            run_host(
                env,
                Arc::clone(&stream),
                import.clone(),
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
    assert!(
        expected.map.iter().all(|(_, at)| at.is_some()),
        "seed {seed}"
    );
    assert_eq!(end.map, expected.map, "seed {seed}: the map");
    assert_eq!(end.refs, expected.refs, "seed {seed}: the refs");
    assert_eq!(end.tags, expected.tags, "seed {seed}: the tags");
}

/// Runs the trial of `seed`; `None` without git.
#[allow(clippy::too_many_lines, reason = "one trial, step by step")]
fn trial(seed: u64) -> Option<Outcome> {
    let (stream, commits) = stream_of(seed)?;
    let import = import_of_seed(seed);
    let batch = import.batch;
    let expected = reference(&stream, import.clone(), &commits);
    let stream = Arc::new(stream);

    let (mut sim, record) = simulation(seed, &stream, &import, &commits);
    let mut rng = sim.rng("nemesis");
    let mut faults = healthy();
    let (mut cuts, mut holds) = (0, [0, 0, 0]);
    let mut cut_runs = 0;
    let most = 2 + rng.index(4);
    while cuts < most && !lock(&record).finished {
        if rng.below(2) == 0 {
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
    Some(Outcome {
        trace: sim.trace(),
        cuts,
        holds,
        redone: most,
    })
}

/// The number of seeds: `URD_STREAM_SEEDS`, 8 by default.
fn seeds() -> u64 {
    std::env::var("URD_STREAM_SEEDS")
        .ok()
        .and_then(|seeds| seeds.parse().ok())
        .unwrap_or(8)
}

#[test]
fn an_import_cut_anywhere_and_given_the_stream_again_ends_as_one_never_cut() {
    let (mut cuts, mut holds, mut most) = (0, [0, 0, 0], 0);
    for seed in 0..seeds() {
        let Some(outcome) = trial(seed) else {
            return;
        };
        cuts += outcome.cuts;
        for (all, held) in holds.iter_mut().zip(outcome.holds) {
            *all += held;
        }
        most = most.max(outcome.redone);
    }
    println!(
        "{} seeds: {cuts} power cuts, {} right after a map, {} while a barrier runs, {} right \
         after a ref or a tag; at most {most} changesets put again by a run",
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
/// durable batches are written, and the stream given again writes again at most those two
/// batches.
#[test]
fn a_cut_while_a_barrier_runs_and_the_next_batch_is_put_writes_at_most_two_batches_again() {
    for (seed, mode) in [(5, CrashMode::Prefix), (6, CrashMode::AnySubset)] {
        let Some((stream, commits)) = stream_of(seed) else {
            return;
        };
        let batch = 2;
        let import = import_of().with_batch(batch);
        assert!(commits.len() > 5 * batch, "{} commits", commits.len());
        let expected = reference(&stream, import.clone(), &commits);
        let (mut sim, record) = simulation(seed, &Arc::new(stream), &import, &commits);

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
            assert!(
                written > batch,
                "seed {seed}: {written} changesets written again"
            );
        }
    }
}

#[test]
fn the_same_seed_twice_gives_the_same_trace() {
    for seed in [3, 4] {
        let (Some(a), Some(b)) = (trial(seed), trial(seed)) else {
            return;
        };
        assert!(a.trace == b.trace, "seed {seed}: the traces differ");
        assert_eq!((a.cuts, a.holds), (b.cuts, b.holds));
        assert!(a.trace.len() > 100, "a trace of {} events", a.trace.len());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_cut_short_then_given_whole_ends_as_one_stream() {
    let Some((stream, commits)) = stream_of(77) else {
        return;
    };
    let expected = {
        let api = memory_api().await;
        import_bytes(&api, &stream, import_of().with_batch(3))
            .await
            .unwrap();
        end_state(&api, &source(), &commits).await
    };
    let mut done = 0;
    let mut rng = support::Rng::new(77);
    for _ in 0..12 {
        let at = rng.below(stream.len());
        let api = memory_api().await;
        // Cut short: refused, or, cut between two commands of a stream without
        // `feature done`, taken as a shorter stream.
        let cut = import_bytes(&api, &stream[..at], import_of().with_batch(3)).await;
        done += usize::from(cut.is_err());
        import_bytes(&api, &stream, import_of().with_batch(3))
            .await
            .unwrap();
        assert_eq!(
            end_state(&api, &source(), &commits).await,
            expected,
            "cut at {at}"
        );
    }
    assert!(done > 0);
    // With `feature done`, every cut is refused, and no ref or tag is made.
    let mut stream_done = b"feature done\n".to_vec();
    stream_done.extend_from_slice(&stream);
    stream_done.extend_from_slice(b"done\n");
    for _ in 0..12 {
        let at = rng.below(stream_done.len() - 1);
        let api = memory_api().await;
        assert!(
            import_bytes(&api, &stream_done[..at], import_of())
                .await
                .is_err(),
            "cut at {at}"
        );
        assert_eq!(api.refs(None, 10).await.unwrap().refs.len(), 0);
        assert_eq!(api.tags(None, 10).await.unwrap().tags.len(), 0);
    }
}
