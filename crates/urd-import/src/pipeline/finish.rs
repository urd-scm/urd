//! The finish of each batch: its changesets put, each verified by its tree's id, its map
//! written, then one barrier. A batch starts only once the one before it is durable.

use std::sync::Arc;

use tokio::sync::mpsc::Receiver;
use tokio::time::Instant;
use urd_engine::{MAX_BATCH, RepoApi, SourceName};

use super::make::{Batch, Batched};
use super::report::{NotVerifiable, NotVerified};
use super::shared::{Gauge, Shared};
use super::walk::source_id;
use super::{Barrier, ImportError, Staged, Stop, repository};
use crate::config::Config;

/// The finish stage: puts, verifies, maps and makes durable each batch, in order.
pub(super) async fn finish<A, B>(
    api: A,
    source: SourceName,
    config: Config,
    barrier: Arc<B>,
    mut input: Receiver<Batched>,
    shared: Arc<Shared>,
) -> Staged
where
    A: RepoApi,
    B: Barrier,
{
    loop {
        match input.recv().await.ok_or(Stop::Aborted)? {
            Batched::End => return Ok(()),
            Batched::Batch(batch) => {
                one(&api, &source, config, barrier.as_ref(), batch, &shared).await?;
            }
        }
    }
}

async fn one<A: RepoApi, B: Barrier>(
    api: &A,
    source: &SourceName,
    config: Config,
    barrier: &B,
    mut batch: Batch,
    shared: &Shared,
) -> Result<(), Stop> {
    // Put, parents first: the batch is in the order of the walk.
    let start = Instant::now();
    let bytes: Vec<Vec<u8>> = batch
        .entries
        .iter_mut()
        .map(|entry| std::mem::take(&mut entry.bytes))
        .collect();
    let total: u64 = bytes.iter().map(|bytes| bytes.len() as u64).sum();
    let mut bytes = bytes.into_iter();
    let mut put = Vec::with_capacity(batch.entries.len());
    loop {
        let call: Vec<Vec<u8>> = bytes.by_ref().take(MAX_BATCH).collect();
        if call.is_empty() {
            break;
        }
        put.extend(
            api.put_changesets(call)
                .await
                .map_err(repository("putting changesets"))?,
        );
    }
    let expected: Vec<_> = batch.entries.iter().map(|entry| entry.changeset).collect();
    if put != expected {
        return Err(Stop::Failed(ImportError::Stopped(
            "the repository gave other ids to the changesets put".to_owned(),
        )));
    }
    shared.release(Gauge::BatchBytes, total);
    shared.stages(|stages| stages.put.add(start.elapsed(), put.len() as u64, total));

    // Verify, each by its tree's id.
    let start = Instant::now();
    let mut verified = 0;
    let mut not_verifiable = Vec::new();
    let mut not_verified = Vec::new();
    for entry in &mut batch.entries {
        if !entry.broken.is_empty() {
            not_verifiable.push(NotVerifiable {
                commit: entry.commit,
                broken: std::mem::take(&mut entry.broken),
            });
            continue;
        }
        let found = api
            .git_tree(entry.changeset)
            .await
            .map_err(repository("computing git's tree id of a changeset"))?;
        if found.as_ref() == Ok(&entry.tree) {
            verified += 1;
            continue;
        }
        if !config.keep_going {
            return Err(Stop::Failed(ImportError::NotVerified {
                commit: entry.commit,
                tree: entry.tree,
                found,
            }));
        }
        not_verified.push(NotVerified {
            commit: entry.commit,
            tree: entry.tree,
            found,
        });
    }
    let count = batch.entries.len() as u64;
    shared.stages(|stages| stages.verify.add(start.elapsed(), count, 0));

    // Map.
    let start = Instant::now();
    let entries = batch
        .entries
        .iter()
        .map(|entry| Ok((source_id(entry.commit)?, entry.changeset)))
        .collect::<Result<Vec<_>, ImportError>>()?;
    api.map_ids(source, entries)
        .await
        .map_err(repository("writing the map"))?;
    shared.set_mapped(batch.index + 1);
    shared.report_with(|report| {
        report.stages.map.add(start.elapsed(), count, 0);
        report.commits.imported += count;
        report.commits.verified += verified;
        report.not_verifiable.extend(not_verifiable);
        report.not_verified.extend(not_verified);
    });

    // Durable.
    let start = Instant::now();
    barrier.barrier().await.map_err(ImportError::Barrier)?;
    shared.report_with(|report| {
        report.stages.barriers.add(start.elapsed(), 1, 0);
        report.batches += 1;
    });
    Ok(())
}
