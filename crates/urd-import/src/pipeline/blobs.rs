//! The contents: each blob a commit's changes write, found among the contents stored, or read
//! and stored, its git blob id checked against the id the tree names.
//!
//! Commits come in groups, as many as the reading has ready, up to [`GROUP`]. The new blobs
//! of a group are looked up together; those not stored are read and stored by jobs, each
//! taking a reader for its reading, as many jobs at once as twice the readers. The group
//! goes on once every blob it names is stored, so that the next group finds them.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::task::JoinSet;
use tokio::time::Instant;
use urd_engine::{MAX_CALL_BYTES, MAX_ITEMS, RepoApi};
use urd_env::Env;
use urd_git::oid::Oid;
use urd_types::id::ContentId;
use urd_types::path::RepoPath;

use super::lru::Lru;
use super::read::{Counted, Item, Pool, read_blobs};
use super::shared::{Gauge, Shared};
use super::watch::{Part, Waiting};
use super::{BlobProblem, ImportError, Staged, Stop, repository};
use crate::changes::Change;
use crate::source::ObjectReader;

/// The most commits of a group.
const GROUP: usize = 64;

/// The most blobs a job reads.
const BLOBS_PER_JOB: usize = 256;

/// A blob, its content and its size.
type Content = (ContentId, u64);

/// The stage of contents: takes the commits read, stores the contents their changes write,
/// and gives them on in order, each with the contents of its blobs.
pub(super) async fn contents<E, R, A>(
    env: E,
    pool: Arc<Pool<Counted<R>>>,
    api: A,
    limit: usize,
    mut input: Receiver<Item>,
    out: Sender<Item>,
    shared: Arc<Shared>,
) -> Staged
where
    E: Env,
    R: ObjectReader + Send + 'static,
    A: RepoApi + Clone + 'static,
{
    let at_once = 2 * shared.report().readers;
    let mut cache: Lru<Oid, Content> = Lru::new(limit);
    shared.counts.set(Part::Contents, Waiting::Working);
    loop {
        let first = shared
            .waiting(Part::Contents, Waiting::Input, input.recv())
            .await
            .ok_or(Stop::Aborted)?;
        let mut group = vec![first];
        while group.len() < GROUP && !matches!(group.last(), Some(Item::End)) {
            match input.try_recv() {
                Ok(item) => group.push(item),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Err(Stop::Aborted),
            }
        }
        let items = group
            .iter()
            .filter(|item| !matches!(item, Item::End))
            .count();
        shared.counts.took(Part::Contents, items as u64);
        let stage = Store {
            env: &env,
            pool: &pool,
            api: &api,
            shared: &shared,
            at_once,
        };
        stage.store(&mut cache, &mut group).await?;
        shared.set(Gauge::Blobs, cache.len() as u64);
        let ended = matches!(group.last(), Some(Item::End));
        for item in group {
            let counted = !matches!(item, Item::End);
            shared
                .waiting(Part::Contents, Waiting::Output, out.send(item))
                .await
                .map_err(|_| Stop::Aborted)?;
            if counted {
                shared.counts.gave(Part::Contents, 1);
            }
        }
        if ended {
            shared.counts.set(Part::Contents, Waiting::Ended);
            return Ok(());
        }
    }
}

/// What storing a group needs.
struct Store<'a, E, R, A> {
    env: &'a E,
    pool: &'a Arc<Pool<Counted<R>>>,
    api: &'a A,
    shared: &'a Arc<Shared>,
    at_once: usize,
}

/// What a job of reading and storing gives: each blob stored with its content and size, and
/// the blobs it left for another job.
struct Stored {
    contents: Vec<(Oid, Content)>,
    left: Vec<Oid>,
}

/// Why a job of reading and storing failed.
enum Failure {
    /// A blob can't be stored as its tree names it.
    Blob(Oid, BlobProblem),
    /// Anything else.
    Stop(Stop),
}

impl From<ImportError> for Failure {
    fn from(error: ImportError) -> Self {
        Self::Stop(Stop::Failed(error))
    }
}

impl<E, R, A> Store<'_, E, R, A>
where
    E: Env,
    R: ObjectReader + Send + 'static,
    A: RepoApi + Clone + 'static,
{
    /// Finds or stores the contents of the new blobs of `group`, and gives each commit those
    /// of its own.
    async fn store(&self, cache: &mut Lru<Oid, Content>, group: &mut [Item]) -> Result<(), Stop> {
        // The blobs not in the cache, each with where it was first named.
        let mut named: BTreeMap<Oid, (Oid, RepoPath)> = BTreeMap::new();
        let mut found: BTreeMap<Oid, Content> = BTreeMap::new();
        for item in group.iter() {
            let Item::Read(read) = item else { continue };
            for change in &read.changes {
                let Change::File {
                    path,
                    new: Some(blob),
                    ..
                } = change
                else {
                    continue;
                };
                if found.contains_key(&blob.id) || named.contains_key(&blob.id) {
                    continue;
                }
                match cache.get(&blob.id) {
                    Some(content) => {
                        found.insert(blob.id, content);
                    }
                    None => {
                        named.insert(blob.id, (read.id, path.clone()));
                    }
                }
            }
        }
        let missing = self.look_up(&named, &mut found).await?;
        self.read_and_store(&named, missing, &mut found).await?;
        for (&blob, &content) in &found {
            cache.insert(blob, content);
        }
        for item in group.iter_mut() {
            let Item::Read(read) = item else { continue };
            for change in &read.changes {
                if let Change::File {
                    new: Some(blob), ..
                } = change
                    && let Some(&content) = found.get(&blob.id)
                {
                    read.contents.insert(blob.id, content);
                }
            }
        }
        Ok(())
    }

    /// Looks the blobs of `named` up among the contents stored: those found go to `found`;
    /// gives the others.
    async fn look_up(
        &self,
        named: &BTreeMap<Oid, (Oid, RepoPath)>,
        found: &mut BTreeMap<Oid, Content>,
    ) -> Result<Vec<Oid>, Stop> {
        let start = Instant::now();
        let ids: Vec<Oid> = named.keys().copied().collect();
        let mut missing = Vec::new();
        for chunk in ids.chunks(MAX_ITEMS) {
            let looked_up = self.api.contents_of_git_blobs(chunk);
            let contents = self
                .shared
                .waiting(Part::Contents, Waiting::Repository, looked_up)
                .await
                .map_err(repository("looking blobs up among the contents"))?;
            let mut stored: Vec<(Oid, ContentId)> = Vec::new();
            for (&blob, content) in chunk.iter().zip(contents) {
                match content {
                    Some(content) => stored.push((blob, content)),
                    None => missing.push(blob),
                }
            }
            if stored.is_empty() {
                continue;
            }
            let ids: Vec<ContentId> = stored.iter().map(|(_, content)| *content).collect();
            let infos = self
                .shared
                .waiting(
                    Part::Contents,
                    Waiting::Repository,
                    self.api.content_infos(&ids),
                )
                .await
                .map_err(repository("reading the infos of contents"))?;
            for ((blob, content), info) in stored.into_iter().zip(infos) {
                match info {
                    Some(info) => {
                        found.insert(blob, (content, info.size));
                    }
                    // Its alias names a content that is not stored: it is stored again.
                    None => missing.push(blob),
                }
            }
        }
        self.shared
            .stages(|stages| stages.lookup.add(start.elapsed(), ids.len() as u64, 0));
        Ok(missing)
    }

    /// Reads and stores the blobs `missing`, as many jobs at once as allowed: each stored
    /// goes to `found`.
    async fn read_and_store(
        &self,
        named: &BTreeMap<Oid, (Oid, RepoPath)>,
        missing: Vec<Oid>,
        found: &mut BTreeMap<Oid, Content>,
    ) -> Result<(), Stop> {
        let mut queue: VecDeque<Vec<Oid>> =
            missing.chunks(BLOBS_PER_JOB).map(<[Oid]>::to_vec).collect();
        let mut jobs: JoinSet<Result<Stored, Failure>> = JoinSet::new();
        while !queue.is_empty() || !jobs.is_empty() {
            while jobs.len() < self.at_once
                && let Some(ids) = queue.pop_front()
            {
                jobs.spawn(job(
                    self.env.clone(),
                    Arc::clone(self.pool),
                    self.api.clone(),
                    ids,
                    Arc::clone(self.shared),
                ));
            }
            let joined = jobs.join_next();
            let Some(done) = self
                .shared
                .waiting(Part::Contents, Waiting::Readers, joined)
                .await
            else {
                break;
            };
            let stored = match done {
                Ok(Ok(stored)) => stored,
                Ok(Err(Failure::Stop(stop))) => return Err(stop),
                Ok(Err(Failure::Blob(blob, problem))) => {
                    let (commit, path) = named
                        .get(&blob)
                        .cloned()
                        .ok_or_else(|| stopped(format!("the blob {blob} was named by none")))?;
                    return Err(Stop::Failed(ImportError::Blob {
                        commit,
                        path,
                        blob,
                        problem,
                    }));
                }
                Err(error) => return Err(stopped(error.to_string())),
            };
            found.extend(stored.contents);
            if !stored.left.is_empty() {
                queue.push_front(stored.left);
            }
        }
        Ok(())
    }
}

fn stopped(why: String) -> Stop {
    Stop::Failed(ImportError::Stopped(why))
}

/// A job: reads the blobs `ids` with a reader of `pool`, up to a number of bytes, then
/// stores them in `api` and checks the git blob id it computed for each.
async fn job<E, R, A>(
    env: E,
    pool: Arc<Pool<Counted<R>>>,
    api: A,
    ids: Vec<Oid>,
    shared: Arc<Shared>,
) -> Result<Stored, Failure>
where
    E: Env,
    R: ObjectReader + Send + 'static,
    A: RepoApi,
{
    let job = pool
        .run(env, move |reader| read_blobs(reader, &ids))
        .await?;
    shared.stages(|stages| stages.read.add(job.time, job.objects, job.bytes));
    if let Some(error) = job.error {
        return Err(error.into());
    }
    let blobs = job
        .out
        .map_err(|(blob, problem)| Failure::Blob(blob, problem))?;
    let held: u64 = blobs.read.iter().map(|(_, bytes)| bytes.len() as u64).sum();
    shared.hold(Gauge::BlobBytes, held);
    let start = Instant::now();
    let count = blobs.read.len() as u64;
    let mut contents = Vec::with_capacity(blobs.read.len());
    let mut call: Vec<Vec<u8>> = Vec::new();
    let mut call_blobs: Vec<Oid> = Vec::new();
    let mut call_bytes = 0;
    let mut blobs_read = blobs.read.into_iter().peekable();
    while let Some((blob, bytes)) = blobs_read.next() {
        call_bytes += bytes.len() as u64;
        call.push(bytes);
        call_blobs.push(blob);
        let full = blobs_read.peek().is_none_or(|(_, next)| {
            call.len() == MAX_ITEMS || call_bytes + next.len() as u64 > MAX_CALL_BYTES
        });
        if full {
            let stored = put(&api, std::mem::take(&mut call), &call_blobs).await?;
            contents.extend(stored);
            call_blobs.clear();
            call_bytes = 0;
        }
    }
    shared.release(Gauge::BlobBytes, held);
    shared.stages(|stages| stages.upload.add(start.elapsed(), count, held));
    Ok(Stored {
        contents,
        left: blobs.left,
    })
}

/// Stores `call`, the bytes of the blobs `blobs`, and checks the git blob id the repository
/// computed for each: gives each blob with its content and size.
async fn put<A: RepoApi>(
    api: &A,
    call: Vec<Vec<u8>>,
    blobs: &[Oid],
) -> Result<Vec<(Oid, Content)>, Failure> {
    let ids = api
        .put_contents(call)
        .await
        .map_err(repository("storing contents"))?;
    let infos = api
        .content_infos(&ids)
        .await
        .map_err(repository("reading the infos of contents stored"))?;
    let mut stored = Vec::with_capacity(ids.len());
    for ((&blob, id), info) in blobs.iter().zip(ids).zip(infos) {
        let Some(info) = info else {
            return Err(stopped(format!("the content {id} has no info once stored")).into_failure());
        };
        if info.git != Some(blob) {
            return Err(Failure::Blob(
                blob,
                BlobProblem::Mismatch { found: info.git },
            ));
        }
        stored.push((blob, (id, info.size)));
    }
    Ok(stored)
}

impl Stop {
    fn into_failure(self) -> Failure {
        Failure::Stop(self)
    }
}
