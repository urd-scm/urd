//! The walk: the commits the chosen references reach, parents first, each looked up in the
//! map of the source.

use std::sync::Arc;

use tokio::sync::mpsc::Sender;
use tokio::time::Instant;
use urd_engine::{MAX_ITEMS, RepoApi, SourceId, SourceName};
use urd_env::Env;
use urd_git::oid::Oid;

use super::read::Step;
use super::shared::{Gauge, Shared};
use super::watch::{Part, Waiting};
use super::{ImportError, Staged, Stop, repository};
use crate::error::Error;
use crate::source::{CommitParents, Repository};

/// The commits taken from the walk at once, and looked up in the map in one call.
const CHUNK: usize = MAX_ITEMS;

/// The id of `commit` in the map of a source: its twenty bytes, which an id of a source
/// always holds.
pub(super) fn source_id(commit: Oid) -> Result<SourceId, ImportError> {
    SourceId::new(commit.as_bytes().to_vec())
        .map_err(|error| ImportError::Stopped(format!("the id of commit {commit}: {error}")))
}

/// The walk stage: walks from `reach`, looks each chunk of commits up in the map of
/// `source`, and gives each on as a commit to skip or to import.
pub(super) async fn walk<E, R, A>(
    env: E,
    repo: Arc<R>,
    api: A,
    source: SourceName,
    reach: Vec<Oid>,
    out: Sender<Step>,
    shared: Arc<Shared>,
) -> Staged
where
    E: Env,
    R: Repository + 'static,
    R::Commits: 'static,
    A: RepoApi,
{
    let start = Instant::now();
    let walk = {
        let repo = Arc::clone(&repo);
        let walk = env.blocking(move || repo.commits(&reach, &[]));
        shared.waiting(Part::Walk, Waiting::Source, walk).await?
    };
    shared.stages(|stages| stages.walk.add(start.elapsed(), 0, 0));
    let mut walk = Some(walk);
    loop {
        let Some(mut commits) = walk.take() else {
            break;
        };
        let start = Instant::now();
        let read = env.blocking(move || {
            let mut chunk: Vec<CommitParents> = Vec::with_capacity(CHUNK);
            let mut failed = None;
            for next in commits.by_ref() {
                match next {
                    Ok(commit) => chunk.push(commit),
                    Err(error) => {
                        failed = Some(error);
                        break;
                    }
                }
                if chunk.len() == CHUNK {
                    break;
                }
            }
            (commits, failed.map_or(Ok(chunk), Err))
        });
        let (commits, chunk) = shared.waiting(Part::Walk, Waiting::Source, read).await;
        let chunk: Vec<CommitParents> = chunk.map_err(|error: Error| Stop::from(error))?;
        shared.counts.took(Part::Walk, chunk.len() as u64);
        if chunk.len() == CHUNK {
            walk = Some(commits);
        }
        let ids = chunk
            .iter()
            .map(|commit| source_id(commit.id))
            .collect::<Result<Vec<_>, _>>()?;
        let mapped = if ids.is_empty() {
            Vec::new()
        } else {
            let looked_up = api.mapped_ids(&source, &ids);
            shared
                .waiting(Part::Walk, Waiting::Repository, looked_up)
                .await
                .map_err(repository("looking commits up in the map"))?
        };
        let skipped = mapped.iter().filter(|mapped| mapped.is_some()).count() as u64;
        shared.report_with(|report| {
            report.commits.walked += chunk.len() as u64;
            report.commits.skipped += skipped;
            report
                .stages
                .walk
                .add(start.elapsed(), chunk.len() as u64, 0);
        });
        for (commit, mapped) in chunk.into_iter().zip(mapped) {
            let step = match mapped {
                Some(changeset) => Step::Skip {
                    id: commit.id,
                    changeset,
                },
                None => Step::Todo(commit.id),
            };
            shared.hold(Gauge::Queued, 1);
            shared
                .waiting(Part::Walk, Waiting::Output, out.send(step))
                .await
                .map_err(|_| Stop::Aborted)?;
            shared.counts.gave(Part::Walk, 1);
        }
    }
    shared.walk_ended();
    shared
        .waiting(Part::Walk, Waiting::Output, out.send(Step::End))
        .await
        .map_err(|_| Stop::Aborted)?;
    shared.counts.set(Part::Walk, Waiting::Ended);
    Ok(())
}
