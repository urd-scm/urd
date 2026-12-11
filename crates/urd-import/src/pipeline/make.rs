//! The conversion: each commit made a changeset, in the order of the walk, and the
//! changesets gathered in batches.
//!
//! A commit names its parents by their ids, and its changeset names theirs by the
//! changesets they became: the stage keeps the changesets it made, those of every batch
//! not mapped yet and, beyond them, a number of the others, the least used letting go
//! first. A parent not kept is found in the map, where its batch is written already.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::Arc;

use tokio::sync::mpsc::{Receiver, Sender};
use tokio::time::Instant;
use urd_engine::{MAX_CALL_BYTES, MAX_ITEMS, RepoApi, SourceName};
use urd_git::commit::Commit;
use urd_git::oid::Oid;
use urd_types::id::ChangesetId;
use urd_types::object::Object as _;
use urd_types::shard::NewObject;

use super::lru::Lru;
use super::read::{Item, ReadCommit};
use super::shared::{Gauge, Shared};
use super::walk::source_id;
use super::watch::{Part, Waiting};
use super::{ImportError, Staged, Stop, repository};
use crate::changes::Broken;
use crate::config::Config;
use crate::convert;
use crate::error::Error;

/// A commit converted, waiting to be put with its batch.
#[derive(Debug)]
pub(super) struct Entry {
    pub(super) commit: Oid,
    pub(super) tree: Oid,
    pub(super) changeset: ChangesetId,
    /// The encoded changeset.
    pub(super) bytes: Vec<u8>,
    /// What is broken in its tree, with the configuration that keeps going.
    pub(super) broken: Vec<Broken>,
}

/// The commits converted together, made durable together.
#[derive(Debug)]
pub(super) struct Batch {
    /// Its number, from 0.
    pub(super) index: u64,
    pub(super) entries: Vec<Entry>,
}

/// What the conversion gives the finish.
#[derive(Debug)]
pub(super) enum Batched {
    Batch(Batch),
    End,
}

/// The changesets the commits converted became, kept for their children.
struct Table {
    /// Those of the batches not mapped yet: all of them.
    pending: BTreeMap<Oid, ChangesetId>,
    /// The commits of each batch not mapped yet, by its number.
    batches: VecDeque<(u64, Vec<Oid>)>,
    /// Beyond them, the most used.
    kept: Lru<Oid, ChangesetId>,
}

impl Table {
    fn new(limit: usize) -> Self {
        Self {
            pending: BTreeMap::new(),
            batches: VecDeque::new(),
            kept: Lru::new(limit),
        }
    }

    fn get(&mut self, commit: &Oid) -> Option<ChangesetId> {
        self.pending
            .get(commit)
            .copied()
            .or_else(|| self.kept.get(commit))
    }

    /// Keeps the changeset of a commit of the batch `batch`.
    fn add(&mut self, commit: Oid, changeset: ChangesetId, batch: u64) {
        self.pending.insert(commit, changeset);
        match self.batches.back_mut() {
            Some((last, commits)) if *last == batch => commits.push(commit),
            _ => self.batches.push_back((batch, vec![commit])),
        }
    }

    /// Keeps the changeset of a commit mapped already.
    fn skip(&mut self, commit: Oid, changeset: ChangesetId) {
        self.kept.insert(commit, changeset);
    }

    /// Lets the commits of the batches below `mapped` go from those kept all.
    fn release(&mut self, mapped: u64) {
        while let Some((batch, _)) = self.batches.front()
            && *batch < mapped
        {
            let Some((_, commits)) = self.batches.pop_front() else {
                break;
            };
            for commit in commits {
                if let Some(changeset) = self.pending.remove(&commit) {
                    self.kept.insert(commit, changeset);
                }
            }
        }
    }

    fn len(&self) -> usize {
        self.pending.len() + self.kept.len()
    }
}

/// A blob whose content the stage of contents did not give: a fault of the import.
#[derive(Debug)]
struct NoContent(Oid);

impl fmt::Display for NoContent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the content of the blob {} was not stored", self.0)
    }
}

impl std::error::Error for NoContent {}

/// The conversion stage: converts each commit read, in order, keeps the changesets the
/// skipped ones became, and gives the changesets on in batches of `size`.
#[allow(
    clippy::too_many_arguments,
    reason = "each is a part of what the stage needs"
)]
pub(super) async fn conversion<A: RepoApi>(
    api: A,
    source: SourceName,
    config: Config,
    size: usize,
    limit: usize,
    mut input: Receiver<Item>,
    out: Sender<Batched>,
    shared: Arc<Shared>,
) -> Staged {
    let mut table = Table::new(limit);
    let mut batch = Batch {
        index: 0,
        entries: Vec::with_capacity(size),
    };
    shared.counts.set(Part::Conversion, Waiting::Working);
    loop {
        let item = shared
            .waiting(Part::Conversion, Waiting::Input, input.recv())
            .await
            .ok_or(Stop::Aborted)?;
        if !matches!(item, Item::End) {
            shared.counts.took(Part::Conversion, 1);
        }
        match item {
            Item::Skip { id, changeset } => {
                table.skip(id, changeset);
                shared.set(Gauge::Commits, table.len() as u64);
                shared.release(Gauge::Queued, 1);
            }
            Item::Read(read) => {
                table.release(shared.mapped());
                let start = Instant::now();
                let changes = read.changes.len() as u64;
                let entry = convert_one(&api, &source, config, &mut table, *read, &shared).await?;
                let bytes = entry.bytes.len() as u64;
                shared.stages(|stages| stages.convert.add(start.elapsed(), 1, bytes));
                table.add(entry.commit, entry.changeset, batch.index);
                shared.set(Gauge::Commits, table.len() as u64);
                shared.release(Gauge::Queued, 1);
                shared.release(Gauge::Changes, changes);
                shared.hold(Gauge::BatchBytes, bytes);
                batch.entries.push(entry);
                if batch.entries.len() == size {
                    let next = Batch {
                        index: batch.index + 1,
                        entries: Vec::with_capacity(size),
                    };
                    let full = std::mem::replace(&mut batch, next);
                    let sent = out.send(Batched::Batch(full));
                    shared
                        .waiting(Part::Conversion, Waiting::Output, sent)
                        .await
                        .map_err(|_| Stop::Aborted)?;
                    shared.counts.gave(Part::Conversion, 1);
                }
            }
            Item::End => {
                if !batch.entries.is_empty() {
                    let sent = out.send(Batched::Batch(batch));
                    shared
                        .waiting(Part::Conversion, Waiting::Output, sent)
                        .await
                        .map_err(|_| Stop::Aborted)?;
                    shared.counts.gave(Part::Conversion, 1);
                }
                shared
                    .waiting(Part::Conversion, Waiting::Output, out.send(Batched::End))
                    .await
                    .map_err(|_| Stop::Aborted)?;
                shared.counts.set(Part::Conversion, Waiting::Ended);
                return Ok(());
            }
        }
    }
}

/// Converts the commit `read`: its parents' changesets from `table`, or from the map.
async fn convert_one<A: RepoApi>(
    api: &A,
    source: &SourceName,
    config: Config,
    table: &mut Table,
    read: ReadCommit,
    shared: &Shared,
) -> Result<Entry, Stop> {
    let ReadCommit {
        id,
        bytes,
        tree,
        changes,
        contents,
    } = read;
    let commit = Commit::parse(&bytes).map_err(|_| {
        Stop::from(Error::Corrupt {
            id,
            what: "a commit that does not read".to_owned(),
        })
    })?;
    let mut parents: Vec<Option<ChangesetId>> = commit
        .parents()
        .iter()
        .map(|parent| table.get(parent))
        .collect();
    let misses: Vec<Oid> = commit
        .parents()
        .iter()
        .zip(&parents)
        .filter(|(_, changeset)| changeset.is_none())
        .map(|(parent, _)| *parent)
        .collect();
    if !misses.is_empty() {
        let ids = misses
            .iter()
            .map(|&parent| source_id(parent))
            .collect::<Result<Vec<_>, _>>()?;
        let looked_up = api.mapped_ids(source, &ids);
        let mapped = shared
            .waiting(Part::Conversion, Waiting::Repository, looked_up)
            .await
            .map_err(repository("looking parents up in the map"))?;
        let mapped: BTreeMap<Oid, ChangesetId> = misses
            .into_iter()
            .zip(mapped)
            .filter_map(|(parent, changeset)| Some((parent, changeset?)))
            .collect();
        for (parent, changeset) in commit.parents().iter().zip(&mut parents) {
            if changeset.is_none() {
                *changeset = mapped.get(parent).copied();
            }
        }
    }
    let parents = commit
        .parents()
        .iter()
        .zip(parents)
        .map(|(parent, changeset)| {
            changeset.ok_or_else(|| {
                ImportError::Stopped(format!(
                    "the parent {parent} of commit {id} is neither converted nor mapped"
                ))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut nodes: Vec<NewObject> = Vec::new();
    let converted = convert::changeset(
        &commit,
        id,
        &parents,
        changes.into_iter().map(Ok),
        |blob| contents.get(&blob).copied().ok_or(NoContent(blob)),
        |node| nodes.push(node),
        config,
    )
    .map_err(ImportError::Convert)?;
    shared
        .waiting(Part::Conversion, Waiting::Repository, put_nodes(api, nodes))
        .await?;
    let changeset = converted.changeset.to_bytes();
    Ok(Entry {
        commit: id,
        tree,
        changeset: ChangesetId::of(&changeset),
        bytes: changeset,
        broken: converted.broken,
    })
}

/// Puts the nodes of a sharded list of file changes, in calls within the bounds of one.
async fn put_nodes<A: RepoApi>(api: &A, nodes: Vec<NewObject>) -> Result<(), Stop> {
    let mut call: Vec<Vec<u8>> = Vec::new();
    let mut call_bytes = 0;
    let mut nodes = nodes.into_iter().peekable();
    while let Some(node) = nodes.next() {
        call_bytes += node.bytes.len() as u64;
        call.push(node.bytes);
        let full = nodes.peek().is_none_or(|next| {
            call.len() == MAX_ITEMS || call_bytes + next.bytes.len() as u64 > MAX_CALL_BYTES
        });
        if full {
            api.put_change_lists(std::mem::take(&mut call))
                .await
                .map_err(repository("putting lists of file changes"))?;
            call_bytes = 0;
        }
    }
    Ok(())
}
