//! The finish of each batch: its changesets put, each verified by its tree's id, its map
//! written, then one barrier. A batch starts only once the one before it is durable.
//!
//! A batch is put in runs of [`RUN`] changesets, parents first, and a task of its own
//! verifies each run once it is known, while the next is put: putting and verifying are
//! the costliest steps of an import, and each runs on its own thread so. The map is written
//! once every changeset of the batch is verified.

use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::time::Instant;
use urd_engine::{MAX_BATCH, RepoApi, SourceName};
use urd_git::oid::Oid;
use urd_types::id::ChangesetId;

use super::make::{Batch, Batched};
use super::report::{NotVerifiable, NotVerified};
use super::shared::{Gauge, Shared};
use super::walk::source_id;
use super::watch::{Part, Waiting};
use super::{Barrier, ImportError, Staged, Stop, repository};
use crate::changes::Broken;
use crate::config::Config;

/// The changesets put at once, and verified together.
const RUN: usize = 64;

/// The finish stage: puts, verifies, maps and makes durable each batch, in order.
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
    loop {
        let batched = shared
            .waiting(Part::Finish, Waiting::Input, input.recv())
            .await
            .ok_or(Stop::Aborted)?;
        match batched {
            Batched::End => {
                shared.counts.set(Part::Finish, Waiting::Ended);
                return Ok(());
            }
            Batched::Batch(batch) => {
                shared.counts.took(Part::Finish, 1);
                shared.counts.finishing(Some(batch.index));
                one(&api, &source, config, barrier.as_ref(), batch, &shared).await?;
                shared.counts.finishing(None);
                shared.counts.gave(Part::Finish, 1);
            }
        }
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

async fn one<A, B>(
    api: &A,
    source: &SourceName,
    config: Config,
    barrier: &B,
    batch: Batch,
    shared: &Arc<Shared>,
) -> Result<(), Stop>
where
    A: RepoApi + Clone + 'static,
    B: Barrier,
{
    let (count, index) = (batch.entries.len() as u64, batch.index);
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
    let verified = shared
        .waiting(Part::Finish, Waiting::Verification, verifier)
        .await;
    let found = match verified {
        Ok(found) => found?,
        Err(error) => return Err(Stop::Failed(ImportError::Stopped(error.to_string()))),
    };

    // Map.
    let start = Instant::now();
    let mapped = api.map_ids(source, entries);
    shared
        .waiting(Part::Finish, Waiting::Repository, mapped)
        .await
        .map_err(repository("writing the map"))?;
    shared.set_mapped(index + 1);
    shared.stages(|stages| stages.map.add(start.elapsed(), count, 0));

    // Durable: only then are its commits counted, and told.
    let start = Instant::now();
    shared.counts.barrier_asked();
    shared
        .waiting(Part::Finish, Waiting::Barrier, barrier.barrier())
        .await
        .map_err(ImportError::Barrier)?;
    shared.counts.barrier_answered();
    shared.batch_durable(|report| {
        report.stages.barriers.add(start.elapsed(), 1, 0);
        report.commits.imported += count;
        report.commits.verified += found.verified;
        report.not_verifiable.extend(found.not_verifiable);
        report.not_verified.extend(found.not_verified);
    });
    Ok(())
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
