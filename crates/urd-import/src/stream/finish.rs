//! The finish of each batch: the commits whose original ids are mapped already found, the
//! others put, then one barrier, and once it has returned, the map of the new ones. The next
//! batch is put while a batch's barrier runs: at most two batches are in flight, the one
//! whose barrier runs and the one being put.
//!
//! A batch's barrier runs beside the put of the next batch, in the finish's own task, so
//! that a failure of either stops both. A batch's barrier starts only once the barrier
//! before it has returned and that batch's map is written: so each barrier makes durable
//! the changesets of its batch and the map of the batch before. A batch is counted, and
//! told, once its map is durable: after the barrier that follows its own, or for the last
//! batch, after the barrier after the references.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::mpsc::Receiver;
use tokio::time::Instant;
use urd_engine::{MAX_BATCH, MAX_ITEMS, RepoApi, SourceId, SourceName};
use urd_types::id::ChangesetId;

use super::make::{Batch, Batched, Entry};
use super::shared::{Gauge, Settled, Shared};
use super::{Problem, Refusal, Stop, StreamError, repository};
use crate::pipeline::Barrier;

/// A batch being made durable, then mapped: what to count once its map is durable.
type Making = Pin<Box<dyn Future<Output = Result<Settled, Stop>> + Send>>;

/// The finish stage: puts each batch, in order, then makes it durable and maps it while the
/// next batch is put.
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
    // The barrier of the batch put last, then its map: under way while the next is put,
    // with the entries that map will write.
    let mut durable: Option<Making> = None;
    let mut in_flight: BTreeMap<SourceId, ChangesetId> = BTreeMap::new();
    // The batch whose map was written last: counted once a barrier makes the map durable.
    let mut mapped: Option<Settled> = None;
    loop {
        let previous = durable.take();
        let next = next_batch(&api, &source, &mut input, &in_flight, &shared);
        let previous = async move {
            match previous {
                Some(made) => made.await.map(Some),
                None => Ok(None),
            }
        };
        let (next, made) = tokio::try_join!(next, previous)?;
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
            return Ok(());
        };
        in_flight = put.to_map.iter().cloned().collect();
        let made = made_durable(
            api.clone(),
            source.clone(),
            Arc::clone(&barrier),
            put,
            Arc::clone(&shared),
        );
        durable = Some(Box::pin(made));
    }
}

/// A batch put, to make durable, then to map.
struct Put {
    index: u64,
    imported: u64,
    skipped: u64,
    to_map: Vec<(SourceId, ChangesetId)>,
}

/// Takes the next batch and puts it; `None` at the end. The original ids the batch in
/// flight will map are `in_flight`.
async fn next_batch<A: RepoApi>(
    api: &A,
    source: &SourceName,
    input: &mut Receiver<Batched>,
    in_flight: &BTreeMap<SourceId, ChangesetId>,
    shared: &Shared,
) -> Result<Option<Put>, Stop> {
    match input.recv().await.ok_or(Stop::Aborted)? {
        Batched::End => Ok(None),
        Batched::Batch(batch) => put(api, source, batch, in_flight, shared).await.map(Some),
    }
}

/// Puts `batch`: the commits whose original ids are mapped already, by an earlier import or
/// by the batch in flight (`in_flight`), are not put again.
async fn put<A: RepoApi>(
    api: &A,
    source: &SourceName,
    batch: Batch,
    in_flight: &BTreeMap<SourceId, ChangesetId>,
    shared: &Shared,
) -> Result<Put, Stop> {
    let index = batch.index;
    let total: u64 = batch
        .entries
        .iter()
        .map(|entry| entry.bytes.len() as u64)
        .sum();

    // The commits mapped already, by an earlier import of the same stream, are durable: they
    // are not put again. Nor are those the batch in flight maps: its barrier makes them
    // durable.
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
    let mut mapped = originals
        .iter()
        .zip(mapped)
        .map(|(original, there)| there.or_else(|| in_flight.get(original).copied()));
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
    Ok(Put {
        index,
        imported,
        skipped,
        to_map,
    })
}

/// Makes the batch `put` durable by a barrier, then writes the map of its new commits: only
/// then, so that the map never names a changeset that is not durable. What to count once
/// its map is durable.
async fn made_durable<A: RepoApi, B: Barrier>(
    api: A,
    source: SourceName,
    barrier: Arc<B>,
    put: Put,
    shared: Arc<Shared>,
) -> Result<Settled, Stop> {
    let Put {
        index,
        imported,
        skipped,
        to_map,
    } = put;
    let start = Instant::now();
    barrier
        .barrier()
        .await
        .map_err(|error| Stop::Failed(StreamError::Barrier(error)))?;
    shared.stages(|stages| stages.barriers.add(start.elapsed(), 1, 0));

    let start = Instant::now();
    let new = to_map.len() as u64;
    if !to_map.is_empty() {
        api.map_ids(&source, to_map)
            .await
            .map_err(repository("writing the map"))?;
    }
    shared.set_mapped(index + 1);
    shared.stages(|stages| stages.map.add(start.elapsed(), new, 0));
    Ok(Settled {
        imported,
        skipped,
        mapped: new + skipped,
    })
}
