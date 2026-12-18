//! The finish of each batch: its changesets put, each verified by its tree's id, then one
//! barrier, and once it has returned, its map. The next batch is put and verified while a
//! batch's barrier runs: at most two batches are in flight, the one whose barrier runs and
//! the one being put.
//!
//! A batch is put in runs of [`RUN`] changesets, parents first, and a task of its own
//! verifies each run once it is known, while the next is put: putting and verifying are
//! the costliest steps of an import, and each runs on its own thread so.
//!
//! A batch's barrier runs beside the put of the next batch, in the finish's own task, so
//! that a failure of either stops both, as a failure of another stage stops the finish. A
//! batch's barrier starts only once the barrier before it has returned and that batch's map
//! is written: so each barrier makes durable the changesets of its batch and the map of the
//! batch before. A batch is counted, and told, once its map is durable: after the barrier
//! that follows its own, or for the last batch, after the barrier after the references.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::time::Instant;
use urd_engine::{MAX_BATCH, RepoApi, SourceId, SourceName};
use urd_git::oid::Oid;
use urd_types::id::ChangesetId;

use super::make::{Batch, Batched};
use super::report::{NotVerifiable, NotVerified};
use super::shared::{Gauge, Settled, Shared};
use super::walk::source_id;
use super::watch::{Part, Waiting};
use super::{Barrier, ImportError, Staged, Stop, repository};
use crate::changes::Broken;
use crate::config::Config;

/// The changesets put at once, and verified together.
const RUN: usize = 64;

/// A batch being made durable, then mapped: what to count once its map is durable.
type Making = Pin<Box<dyn Future<Output = Result<Settled, Stop>> + Send>>;

/// The finish stage: puts and verifies each batch, in order, then makes it durable and maps
/// it while the next batch is put.
pub(super) async fn finish<A, B>(
    api: A,
    source: SourceName,
    config: Config,
    barrier: Arc<B>,
    mut input: mpsc::Receiver<Batched>,
    shared: Arc<Shared>,
) -> Staged
where
    A: RepoApi + Clone + 'static,
    B: Barrier,
{
    shared.counts.set(Part::Finish, Waiting::Working);
    // The barrier of the batch put last, then its map: under way while the next is put.
    let mut durable: Option<(u64, Making)> = None;
    // The batch whose map was written last: counted once a barrier makes the map durable.
    let mut mapped: Option<Settled> = None;
    loop {
        let previous = durable.take();
        let waits_for = previous.as_ref().map(|(index, _)| *index);
        let next = next_batch(&api, config, &mut input, &shared, waits_for);
        let previous = async move {
            match previous {
                Some((_, made)) => made.await.map(Some),
                None => Ok(None),
            }
        };
        let (next, made) = tokio::try_join!(next, previous)?;
        shared.counts.set(Part::Finish, Waiting::Working);
        if let Some(made) = made {
            // Its barrier made the map of the batch before it durable.
            if let Some(before) = mapped.replace(made) {
                shared.batch_durable(before);
            }
        }
        let Some(put) = next else {
            // The barrier after the references makes the last map durable.
            if let Some(last) = mapped {
                shared.durable_at_the_end(last);
            }
            shared.counts.finishing(None);
            shared.counts.set(Part::Finish, Waiting::Ended);
            return Ok(());
        };
        let index = put.index;
        let made = made_durable(
            api.clone(),
            source.clone(),
            Arc::clone(&barrier),
            put,
            Arc::clone(&shared),
        );
        durable = Some((index, Box::pin(made)));
    }
}

/// What a commit's verification needs.
struct Check {
    commit: Oid,
    tree: Oid,
    changeset: ChangesetId,
    broken: Vec<Broken>,
}

/// What the verification of a batch found.
#[derive(Default)]
struct Found {
    verified: u64,
    not_verifiable: Vec<NotVerifiable>,
    not_verified: Vec<NotVerified>,
}

/// A batch put and verified, to make durable, then to map.
struct Put {
    index: u64,
    entries: Vec<(SourceId, ChangesetId)>,
    found: Found,
}

/// Takes the next batch, then puts and verifies it; `None` at the end. With the barrier of
/// the batch `waits_for` under way, it then says it waits for that barrier.
async fn next_batch<A>(
    api: &A,
    config: Config,
    input: &mut mpsc::Receiver<Batched>,
    shared: &Arc<Shared>,
    waits_for: Option<u64>,
) -> Result<Option<Put>, Stop>
where
    A: RepoApi + Clone + 'static,
{
    let batched = shared
        .waiting(Part::Finish, Waiting::Input, input.recv())
        .await
        .ok_or(Stop::Aborted)?;
    let put = match batched {
        Batched::End => None,
        Batched::Batch(batch) => {
            shared.counts.took(Part::Finish, 1);
            shared.counts.finishing(Some(batch.index));
            Some(put_and_verify(api, config, batch, shared).await?)
        }
    };
    if let Some(index) = waits_for {
        shared.counts.finishing(Some(index));
        shared.counts.set(Part::Finish, Waiting::Barrier);
    }
    Ok(put)
}

/// Puts the changesets of `batch` and verifies them.
async fn put_and_verify<A>(
    api: &A,
    config: Config,
    batch: Batch,
    shared: &Arc<Shared>,
) -> Result<Put, Stop>
where
    A: RepoApi + Clone + 'static,
{
    let index = batch.index;
    let entries = batch
        .entries
        .iter()
        .map(|entry| Ok((source_id(entry.commit)?, entry.changeset)))
        .collect::<Result<Vec<_>, ImportError>>()?;
    let (runs, to_verify) = mpsc::unbounded_channel();
    let verifier = tokio::spawn(verify(api.clone(), config, to_verify, Arc::clone(shared)));
    let put = put(api, batch, &runs, shared).await;
    drop(runs);
    if let Err(stop) = put {
        verifier.abort();
        return Err(stop);
    }
    let joined = shared
        .waiting(Part::Finish, Waiting::Verification, verifier)
        .await;
    let found = match joined {
        Ok(found) => found?,
        Err(error) => return Err(Stop::Failed(ImportError::Stopped(error.to_string()))),
    };
    Ok(Put {
        index,
        entries,
        found,
    })
}

/// Makes the batch `put` durable by a barrier, then writes its map: only then, so that the
/// map never names a changeset that is not durable. What to count once its map is durable.
async fn made_durable<A, B>(
    api: A,
    source: SourceName,
    barrier: Arc<B>,
    put: Put,
    shared: Arc<Shared>,
) -> Result<Settled, Stop>
where
    A: RepoApi,
    B: Barrier,
{
    let Put {
        index,
        entries,
        found,
    } = put;
    let count = entries.len() as u64;
    let start = Instant::now();
    shared.counts.barrier_asked();
    barrier.barrier().await.map_err(ImportError::Barrier)?;
    shared.counts.barrier_answered();
    shared.counts.gave(Part::Finish, 1);
    shared.stages(|stages| stages.barriers.add(start.elapsed(), 1, 0));

    let start = Instant::now();
    api.map_ids(&source, entries)
        .await
        .map_err(repository("writing the map"))?;
    shared.set_mapped(index + 1);
    shared.stages(|stages| stages.map.add(start.elapsed(), count, 0));
    Ok(Settled {
        imported: count,
        verified: found.verified,
        not_verifiable: found.not_verifiable,
        not_verified: found.not_verified,
    })
}

/// Puts the changesets of `batch` in runs, parents first, and gives each run to the
/// verification once it is known.
async fn put<A: RepoApi>(
    api: &A,
    batch: Batch,
    runs: &mpsc::UnboundedSender<Vec<Check>>,
    shared: &Shared,
) -> Result<(), Stop> {
    let mut entries = batch.entries.into_iter().peekable();
    while entries.peek().is_some() {
        let run: Vec<_> = entries.by_ref().take(RUN.min(MAX_BATCH)).collect();
        let start = Instant::now();
        let total: u64 = run.iter().map(|entry| entry.bytes.len() as u64).sum();
        let mut checks = Vec::with_capacity(run.len());
        let mut bytes = Vec::with_capacity(run.len());
        for entry in run {
            bytes.push(entry.bytes);
            checks.push(Check {
                commit: entry.commit,
                tree: entry.tree,
                changeset: entry.changeset,
                broken: entry.broken,
            });
        }
        let put = shared
            .waiting(Part::Finish, Waiting::Repository, api.put_changesets(bytes))
            .await
            .map_err(repository("putting changesets"))?;
        shared.counts.put(put.len() as u64);
        if !put.iter().eq(checks.iter().map(|check| &check.changeset)) {
            return Err(Stop::Failed(ImportError::Stopped(
                "the repository gave other ids to the changesets put".to_owned(),
            )));
        }
        shared.release(Gauge::BatchBytes, total);
        shared.stages(|stages| stages.put.add(start.elapsed(), put.len() as u64, total));
        // The verification ended only if it failed: its failure is the one to give.
        if runs.send(checks).is_err() {
            return Ok(());
        }
    }
    Ok(())
}

/// Verifies each commit of the runs given, by its tree's id, in order: a commit that does
/// not verify fails, or with the configuration that keeps going, is reported.
async fn verify<A: RepoApi>(
    api: A,
    config: Config,
    mut runs: mpsc::UnboundedReceiver<Vec<Check>>,
    shared: Arc<Shared>,
) -> Result<Found, Stop> {
    let mut found = Found::default();
    while let Some(run) = runs.recv().await {
        let start = Instant::now();
        let count = run.len() as u64;
        for check in run {
            shared.counts.verified(1);
            if !check.broken.is_empty() {
                found.not_verifiable.push(NotVerifiable {
                    commit: check.commit,
                    broken: check.broken,
                });
                continue;
            }
            let tree = api
                .git_tree(check.changeset)
                .await
                .map_err(repository("computing git's tree id of a changeset"))?;
            if tree.as_ref() == Ok(&check.tree) {
                found.verified += 1;
                continue;
            }
            if !config.keep_going {
                return Err(Stop::Failed(ImportError::NotVerified {
                    commit: check.commit,
                    tree: check.tree,
                    found: tree,
                }));
            }
            found.not_verified.push(NotVerified {
                commit: check.commit,
                tree: check.tree,
                found: tree,
            });
        }
        shared.stages(|stages| stages.verify.add(start.elapsed(), count, 0));
    }
    Ok(found)
}
