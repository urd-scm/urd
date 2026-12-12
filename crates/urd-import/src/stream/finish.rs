//! The finish of each batch: the commits whose original ids are mapped already found, the
//! others put, then the map of the new ones written, then one barrier. A batch starts only
//! once the one before it is durable.

use std::sync::Arc;

use tokio::sync::mpsc::Receiver;
use tokio::time::Instant;
use urd_engine::{MAX_BATCH, MAX_ITEMS, RepoApi, SourceId, SourceName};
use urd_types::id::ChangesetId;

use super::make::{Batch, Batched, Entry};
use super::shared::{Gauge, Shared};
use super::{Problem, Refusal, Stop, StreamError, repository};
use crate::pipeline::Barrier;

/// The finish stage: puts, maps and makes durable each batch, in order.
pub(super) async fn finish<A, B>(
    api: A,
    source: SourceName,
    barrier: Arc<B>,
    mut input: Receiver<Batched>,
    shared: Arc<Shared>,
) -> Result<(), Stop>
where
    A: RepoApi + Clone + 'static,
    B: Barrier,
{
    loop {
        match input.recv().await.ok_or(Stop::Aborted)? {
            Batched::End => return Ok(()),
            Batched::Batch(batch) => one(&api, &source, barrier.as_ref(), batch, &shared).await?,
        }
    }
}

/// Finishes `batch`.
async fn one<A: RepoApi, B: Barrier>(
    api: &A,
    source: &SourceName,
    barrier: &B,
    batch: Batch,
    shared: &Shared,
) -> Result<(), Stop> {
    let index = batch.index;
    let total: u64 = batch
        .entries
        .iter()
        .map(|entry| entry.bytes.len() as u64)
        .sum();

    // The commits mapped already, by an earlier import of the same stream, are durable: they
    // are not put again.
    let start = Instant::now();
    let originals: Vec<SourceId> = batch
        .entries
        .iter()
        .filter_map(|entry| entry.original.clone())
        .collect();
    let mut mapped: Vec<Option<ChangesetId>> = Vec::with_capacity(originals.len());
    for chunk in originals.chunks(MAX_ITEMS) {
        mapped.extend(
            api.mapped_ids(source, chunk)
                .await
                .map_err(repository("looking commits up in the map"))?,
        );
    }
    let mut mapped = mapped.into_iter();
    let mut to_put: Vec<Entry> = Vec::with_capacity(batch.entries.len());
    let mut to_map: Vec<(SourceId, ChangesetId)> = Vec::new();
    let mut skipped = 0;
    for entry in batch.entries {
        let Some(original) = &entry.original else {
            to_put.push(entry);
            continue;
        };
        match mapped.next().flatten() {
            Some(there) if there == entry.changeset => skipped += 1,
            Some(there) => {
                return Err(Stop::from(Refusal {
                    line: entry.line,
                    command: Some("commit"),
                    problem: Problem::MapConflict {
                        id: original.clone(),
                        mapped: there,
                        made: entry.changeset,
                    },
                }));
            }
            None => {
                to_map.push((original.clone(), entry.changeset));
                to_put.push(entry);
            }
        }
    }
    shared.stages(|stages| stages.map.add(start.elapsed(), 0, 0));

    // Put, parents first, as the stream gave them.
    let start = Instant::now();
    let imported = to_put.len() as u64;
    let mut entries = to_put.into_iter().peekable();
    while entries.peek().is_some() {
        let run: Vec<Entry> = entries.by_ref().take(MAX_BATCH).collect();
        let ids: Vec<ChangesetId> = run.iter().map(|entry| entry.changeset).collect();
        let bytes: Vec<Vec<u8>> = run.into_iter().map(|entry| entry.bytes).collect();
        let put = api
            .put_changesets(bytes)
            .await
            .map_err(repository("putting changesets"))?;
        if put != ids {
            return Err(Stop::Failed(StreamError::Stopped(
                "the repository gave other ids to the changesets put".to_owned(),
            )));
        }
    }
    shared.set_put(index + 1);
    shared.release(Gauge::BatchBytes, total);
    shared.stages(|stages| stages.put.add(start.elapsed(), imported, total));

    // Map, then make durable: only then are its commits counted, and told.
    let start = Instant::now();
    let new = to_map.len() as u64;
    if !to_map.is_empty() {
        api.map_ids(source, to_map)
            .await
            .map_err(repository("writing the map"))?;
    }
    shared.set_mapped(index + 1);
    shared.stages(|stages| stages.map.add(start.elapsed(), new, 0));
    let start = Instant::now();
    barrier
        .barrier()
        .await
        .map_err(|error| Stop::Failed(StreamError::Barrier(error)))?;
    shared.batch_durable(|report| {
        report.stages.barriers.add(start.elapsed(), 1, 0);
        report.commits.imported += imported;
        report.commits.skipped += skipped;
        report.commits.mapped += new + skipped;
    });
    Ok(())
}
