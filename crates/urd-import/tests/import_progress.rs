//! How far an import has got, as its caller is told: once when the walk ends, and after
//! each batch, once it is durable; with the counts the import answers at its end.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod imports;
mod support;

use std::convert::Infallible;
use std::future::ready;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use urd_env::RealEnv;
use urd_import::config::Config;
use urd_import::pipeline::{Import, Progress, import};

use imports::{memory_api, memory_history, proposal, source};

/// What the callback saw: each progress, with the barriers made by then.
type Told = Arc<Mutex<Vec<(Progress, u64)>>>;

/// Imports `repo` into `api` in batches of `batch`, telling the progress; gives the report,
/// and each progress with the barriers made when it was told.
async fn imported<A>(
    repo: urd_import::memory::MemoryRepository,
    api: &A,
    batch: usize,
) -> (urd_import::pipeline::Report, Vec<(Progress, u64)>)
where
    A: urd_engine::RepoApi + Clone + 'static,
{
    let barriers = Arc::new(AtomicU64::new(0));
    let barrier = {
        let barriers = Arc::clone(&barriers);
        move || {
            barriers.fetch_add(1, Ordering::SeqCst);
            ready(Ok::<(), Infallible>(()))
        }
    };
    let told: Told = Arc::default();
    let on_progress = {
        let (told, barriers) = (Arc::clone(&told), Arc::clone(&barriers));
        move |progress: &Progress| {
            told.lock()
                .unwrap()
                .push((*progress, barriers.load(Ordering::SeqCst)));
        }
    };
    let proposal = proposal(&repo);
    let report = import(
        &RealEnv::new(),
        repo,
        api,
        barrier,
        Import::new(source(), Config::default())
            .with_proposal(&proposal)
            .with_readers(2)
            .with_batch(batch)
            .with_progress(on_progress),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    let told = told.lock().unwrap().clone();
    (report, told)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_walk_end_and_each_durable_batch_are_told() {
    for (seed, batch) in [(1, 4), (2, 7), (3, 1000)] {
        let history = memory_history(seed, 40);
        let api = memory_api().await;
        let (report, told) = imported(history.repo.clone(), &api, batch).await;
        assert!(report.batches > 0);

        // Once when the walk ends, once after each batch.
        assert_eq!(told.len() as u64, report.batches + 1, "{told:?}");

        // Each batch is told once it is durable, with its commits: after its barrier, which
        // makes its changesets durable, and after the next, which makes its map durable. The
        // one told besides is the walk's end, with every commit walked.
        let (mut batches_told, mut walk_ends) = (0, 0);
        let mut last = Progress::default();
        for (progress, barriers) in &told {
            assert!(progress.commits.walked >= last.commits.walked, "{told:?}");
            assert!(
                progress.commits.imported >= last.commits.imported,
                "{told:?}"
            );
            assert!(
                progress.commits.verified >= last.commits.verified,
                "{told:?}"
            );
            assert!(progress.elapsed >= last.elapsed, "{told:?}");
            assert!(progress.walked_all || !last.walked_all, "{told:?}");
            if progress.batches == last.batches {
                walk_ends += 1;
                assert!(progress.walked_all, "{told:?}");
                assert_eq!(progress.commits.walked, report.commits.walked, "{told:?}");
            } else {
                batches_told += 1;
                assert_eq!(progress.batches, last.batches + 1, "{told:?}");
                assert!(
                    *barriers > progress.batches,
                    "batch {} told before the barrier that makes its map durable: {told:?}",
                    progress.batches
                );
                assert!(
                    progress.commits.imported > (progress.batches - 1) * batch as u64
                        && progress.commits.imported <= progress.batches * batch as u64,
                    "{told:?}"
                );
            }
            last = *progress;
        }
        assert_eq!(batches_told, report.batches);
        assert_eq!(walk_ends, 1, "{told:?}");

        // The last told is what the import answers.
        assert_eq!(last.commits, report.commits, "{told:?}");
        assert!(last.walked_all);
        assert_eq!(last.batches, report.batches);

        // Run again: nothing new, the walk's end alone is told, every commit skipped.
        let (again, told) = imported(history.repo, &api, batch).await;
        assert_eq!(again.commits.imported, 0);
        assert_eq!(told.len(), 1, "{told:?}");
        let (progress, _) = told[0];
        assert!(progress.walked_all);
        assert_eq!(progress.commits.walked, report.commits.walked);
        assert_eq!(progress.commits.skipped, report.commits.walked);
        assert_eq!(progress.batches, 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_import_without_a_callback_is_the_same() {
    let history = memory_history(4, 30);
    let (with, without) = (memory_api().await, memory_api().await);
    let (told_report, _) = imported(history.repo.clone(), &with, 5).await;
    let proposal = proposal(&history.repo);
    let report = import(
        &RealEnv::new(),
        history.repo.clone(),
        &without,
        imports::in_memory(),
        Import::new(source(), Config::default())
            .with_proposal(&proposal)
            .with_batch(5),
    )
    .await
    .unwrap();
    assert_eq!(report.commits, told_report.commits);
    assert_eq!(report.refs, told_report.refs);
    assert_eq!(report.tags, told_report.tags);
    let commits = history.commits.clone();
    assert_eq!(
        imports::end_state(&with, &source(), &commits).await,
        imports::end_state(&without, &source(), &commits).await
    );
}
