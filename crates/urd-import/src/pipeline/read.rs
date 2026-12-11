//! The readers of the repository of git, and what they do: read commits and the changes of
//! their trees, and read blobs.
//!
//! A reader is blocking, and used by one thread at a time. The import opens a number of
//! them, unchecked (see [Checks](crate::source#checks)), in a [`Pool`]: a job waits for its
//! turn on a task of its own, takes a reader, runs on [`Env::blocking`], and gives it back.
//! The reading stage gives the readers runs of consecutive commits, a few at a time, as many
//! runs at once as twice the readers, and takes the commits back in the order of the walk.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::task::JoinSet;
use tokio::time::Instant;
use urd_engine::MAX_CALL_BYTES;
use urd_env::Env;
use urd_git::commit::Commit;
use urd_git::oid::{Kind, Oid, oid};
use urd_types::id::{ChangesetId, ContentId};

use super::ordered::Ordered;
use super::shared::{Gauge, Shared};
use super::watch::{Part, Turns, Waiting};
use super::{BlobProblem, ImportError, Staged, Stop};
use crate::changes::{self, Change, Trees};
use crate::config::Config;
use crate::convert::{ConvertError, ConvertErrorKind};
use crate::error::Error;
use crate::source::{Object, ObjectReader};

/// The commits of a run given to one reader at once.
const RUN: usize = 16;

/// The most bytes of blobs one job reads before it gives them back.
pub(super) const BLOB_BYTES: u64 = 16 << 20;

/// A step of the walk.
#[derive(Clone, Copy, Debug)]
pub(super) enum Step {
    /// A commit mapped already, and its changeset.
    Skip { id: Oid, changeset: ChangesetId },
    /// A commit to import.
    Todo(Oid),
    /// The end of the walk.
    End,
}

/// A commit of the walk, on its way to its conversion.
#[derive(Debug)]
pub(super) enum Item {
    /// A commit mapped already, and its changeset.
    Skip { id: Oid, changeset: ChangesetId },
    /// A commit read, with its changes.
    Read(Box<ReadCommit>),
    /// The end of the walk.
    End,
}

/// A commit read, with the changes of its tree against its first parent's.
#[derive(Debug)]
pub(super) struct ReadCommit {
    pub(super) id: Oid,
    /// Its bytes, checked against its id.
    pub(super) bytes: Vec<u8>,
    /// Its tree.
    pub(super) tree: Oid,
    pub(super) changes: Vec<Change>,
    /// The contents of the blobs its changes write, each with its size: filled by the stage
    /// of contents.
    pub(super) contents: BTreeMap<Oid, (ContentId, u64)>,
}

/// A reader that counts what it reads.
pub(super) struct Counted<R> {
    inner: R,
    objects: u64,
    bytes: u64,
}

impl<R> Counted<R> {
    pub(super) fn new(inner: R) -> Self {
        Self {
            inner,
            objects: 0,
            bytes: 0,
        }
    }

    /// The objects and bytes read since the last time this was asked.
    fn take(&mut self) -> (u64, u64) {
        (
            std::mem::take(&mut self.objects),
            std::mem::take(&mut self.bytes),
        )
    }
}

impl<R: ObjectReader> ObjectReader for Counted<R> {
    fn read_many<'a, I>(
        &'a mut self,
        ids: I,
        limit: u64,
    ) -> impl Iterator<Item = Result<(Oid, Option<Object>), Error>> + 'a
    where
        I: IntoIterator<Item = Oid>,
        I::IntoIter: 'a,
    {
        let (objects, bytes) = (&mut self.objects, &mut self.bytes);
        self.inner.read_many(ids, limit).inspect(move |answer| {
            if let Ok((_, Some(object))) = answer {
                *objects += 1;
                *bytes += object.bytes.as_ref().map_or(0, |bytes| bytes.len() as u64);
            }
        })
    }
}

/// The readers of an import, each used by one job at a time.
pub(super) struct Pool<R> {
    idle: Mutex<Vec<R>>,
    /// A turn for each reader, and what the watchdog is told of them.
    turns: Arc<Turns>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<R: ObjectReader + Send + 'static> Pool<R> {
    pub(super) fn new(readers: Vec<R>) -> Arc<Self> {
        let turns = Arc::new(Turns::new(readers.len()));
        Arc::new(Self {
            idle: Mutex::new(readers),
            turns,
        })
    }

    /// What the watchdog is told of the readers.
    pub(super) fn turns(&self) -> &Arc<Turns> {
        &self.turns
    }

    /// Runs `job` with a reader, on `env`'s blocking threads, once one is idle.
    ///
    /// The job waits for its turn, takes a reader and runs on a task of its own, spawned
    /// before this returns: a turn is used as soon as the pool hands it over, and given back
    /// with the reader as the job ends, on its thread, whatever the caller does meanwhile.
    /// The pool hands a turn freed to the job that waited longest. Were the wait a part of
    /// the caller's future, a stage that waits to pass its answers on, and so polls none of
    /// the jobs it gave, would keep a turn handed to one of them, unused: a stage that waits
    /// for a reader would then wait for it forever, and the first for the second. Here no
    /// stage holds a turn or a reader while it waits, so the stages that read can't wait
    /// for each other's readers.
    ///
    /// Dropping the future stops the job if it has not taken its reader yet; a job that has
    /// runs to its end, and gives its reader back.
    pub(super) fn run<E: Env, T: Send + 'static>(
        self: Arc<Self>,
        env: E,
        job: impl FnOnce(&mut R) -> T + Send + 'static,
    ) -> impl Future<Output = Result<T, ImportError>> + Send + 'static {
        let mut task = JoinSet::new();
        task.spawn(self.take_turn(env, job));
        async move {
            match task.join_next().await {
                Some(Ok(out)) => out,
                // A job that panicked panics in its caller, as one run in place would.
                Some(Err(error)) if error.is_panic() => {
                    std::panic::resume_unwind(error.into_panic())
                }
                Some(Err(error)) => Err(ImportError::Stopped(error.to_string())),
                None => Err(stopped()),
            }
        }
    }

    /// Waits for a turn, takes a reader, and runs `job` with it on `env`'s blocking threads.
    async fn take_turn<E: Env, T: Send + 'static>(
        self: Arc<Self>,
        env: E,
        job: impl FnOnce(&mut R) -> T + Send + 'static,
    ) -> Result<T, ImportError> {
        let waits = self.turns.wait();
        let permit = Arc::clone(&self.turns.permits)
            .acquire_owned()
            .await
            .map_err(|_| stopped())?;
        drop(waits);
        let mut reader = lock(&self.idle).pop().ok_or_else(stopped)?;
        self.turns.took_reader();
        Ok(env
            .blocking(move || {
                let out = job(&mut reader);
                lock(&self.idle).push(reader);
                self.turns.gave_reader();
                drop(permit);
                out
            })
            .await)
    }
}

/// The error of a job whose readers are gone.
fn stopped() -> ImportError {
    ImportError::Stopped("the readers were given up".to_owned())
}

/// What a job gives: its output, the error that stopped it if one did, and what it read.
pub(super) struct Job<T> {
    pub(super) out: T,
    pub(super) error: Option<ImportError>,
    pub(super) objects: u64,
    pub(super) bytes: u64,
    pub(super) time: Duration,
}

/// Reads the commit `id`, and checks that its bytes are its id's.
fn read_commit<R: ObjectReader>(reader: &mut R, id: Oid) -> Result<Vec<u8>, Error> {
    let object = reader.read(id, MAX_CALL_BYTES)?.ok_or(Error::Missing(id))?;
    let corrupt = |what: String| Error::Corrupt { id, what };
    if object.kind != Kind::Commit {
        return Err(corrupt(format!(
            "a {} where a commit is needed",
            object.kind
        )));
    }
    let bytes = object.bytes.ok_or_else(|| {
        corrupt(format!(
            "a commit of {} bytes, more than a changeset may hold",
            object.size
        ))
    })?;
    // Read unchecked, as trees and blobs are: a commit is checked here.
    match oid(Kind::Commit, &bytes) {
        Ok(found) if found == id => Ok(bytes),
        Ok(found) => Err(Error::HashMismatch { id, found }),
        Err(_) => Err(Error::CollisionAttack { id }),
    }
}

/// The tree a commit's bytes name.
fn tree_of(id: Oid, bytes: &[u8]) -> Result<(Commit<'_>, Oid), ImportError> {
    let commit = Commit::parse(bytes).map_err(|_| {
        ImportError::Read(Error::Corrupt {
            id,
            what: "a commit that does not read".to_owned(),
        })
    })?;
    let tree = commit.tree().ok_or(ImportError::Convert(ConvertError {
        commit: id,
        kind: ConvertErrorKind::NoTree,
    }))?;
    Ok((commit, tree))
}

/// Reads the commits `ids`, consecutive in the walk, each with the changes of its tree
/// against its first parent's, through `reader` and the trees kept.
pub(super) fn read_commits<R: ObjectReader>(
    reader: &mut Counted<R>,
    trees: &mut Trees,
    ids: &[Oid],
    config: Config,
) -> Job<Vec<ReadCommit>> {
    let start = Instant::now();
    let mut out = Vec::with_capacity(ids.len());
    // The trees of the commits of the run: the first parent of the next is most often one.
    let mut known: BTreeMap<Oid, Oid> = BTreeMap::new();
    let mut error = None;
    for &id in ids {
        match read_one(reader, trees, &mut known, id, config) {
            Ok(read) => out.push(read),
            Err(failed) => {
                error = Some(failed);
                break;
            }
        }
    }
    let (objects, bytes) = reader.take();
    Job {
        out,
        error,
        objects,
        bytes,
        time: start.elapsed(),
    }
}

fn read_one<R: ObjectReader>(
    reader: &mut Counted<R>,
    trees: &mut Trees,
    known: &mut BTreeMap<Oid, Oid>,
    id: Oid,
    config: Config,
) -> Result<ReadCommit, ImportError> {
    let bytes = read_commit(reader, id)?;
    let (commit, tree) = tree_of(id, &bytes)?;
    let old = match commit.parents().first() {
        None => None,
        Some(parent) => {
            if let Some(&tree) = known.get(parent) {
                Some(tree)
            } else {
                let parent_bytes = read_commit(reader, *parent)?;
                Some(tree_of(*parent, &parent_bytes)?.1)
            }
        }
    };
    let changes = changes::changes(reader, trees, old, tree, config)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| {
            ImportError::Convert(ConvertError {
                commit: id,
                kind: ConvertErrorKind::Changes(error),
            })
        })?;
    drop(commit);
    known.insert(id, tree);
    Ok(ReadCommit {
        id,
        bytes,
        tree,
        changes,
        contents: BTreeMap::new(),
    })
}

/// Blobs read by a job, and those it left for another.
pub(super) struct Blobs {
    pub(super) read: Vec<(Oid, Vec<u8>)>,
    pub(super) left: Vec<Oid>,
}

/// Reads the blobs `ids`, until [`BLOB_BYTES`] are read: those after are left. A blob that
/// can't be stored is the error, with its id.
pub(super) fn read_blobs<R: ObjectReader>(
    reader: &mut Counted<R>,
    ids: &[Oid],
) -> Job<Result<Blobs, (Oid, BlobProblem)>> {
    let start = Instant::now();
    let mut read = Vec::new();
    let mut bytes_read = 0;
    let mut taken = 0;
    let mut failed = None;
    let mut error = None;
    for answer in reader.read_many(ids.iter().copied(), MAX_CALL_BYTES) {
        taken += 1;
        let (id, object) = match answer {
            Ok(answer) => answer,
            Err(stopped) => {
                error = Some(ImportError::Read(stopped));
                break;
            }
        };
        let problem = match object {
            None => Some(BlobProblem::Missing),
            Some(Object { kind, .. }) if kind != Kind::Blob => Some(BlobProblem::Kind(kind)),
            Some(Object {
                size, bytes: None, ..
            }) => Some(BlobProblem::TooLarge { size }),
            Some(Object {
                bytes: Some(bytes), ..
            }) => {
                bytes_read += bytes.len() as u64;
                read.push((id, bytes));
                None
            }
        };
        if let Some(problem) = problem {
            failed = Some((id, problem));
            break;
        }
        if bytes_read >= BLOB_BYTES {
            break;
        }
    }
    let (objects, bytes) = reader.take();
    let out = match failed {
        Some(failed) => Err(failed),
        None => Ok(Blobs {
            read,
            left: ids.get(taken..).unwrap_or_default().to_vec(),
        }),
    };
    Job {
        out,
        error,
        objects,
        bytes,
        time: start.elapsed(),
    }
}

/// The reading stage: takes the walk's steps, has the readers read the commits to import
/// with their changes, and gives them on in the order of the walk.
pub(super) async fn reading<E: Env, R: ObjectReader + Send + 'static>(
    env: E,
    pool: Arc<Pool<Counted<R>>>,
    trees: Trees,
    config: Config,
    mut steps: Receiver<Step>,
    out: Sender<Item>,
    shared: Arc<Shared>,
) -> Staged {
    let window = 2 * shared.report().readers;
    let mut stage = Reading {
        env,
        pool,
        trees,
        config,
        shared: Arc::clone(&shared),
        run: Vec::new(),
        running: Ordered::new(),
        ended: false,
    };
    shared.counts.set(Part::Reading, Waiting::Working);
    loop {
        // What the walk gave already, up to the window.
        while !stage.ended && stage.running.len() < window {
            match steps.try_recv() {
                Ok(step) => stage.take(step),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Err(Stop::Aborted),
            }
        }
        // Nothing more yet: the run goes as it is.
        stage.dispatch();
        if stage.running.is_empty() {
            if stage.ended {
                let sent = out.send(Item::End);
                shared
                    .waiting(Part::Reading, Waiting::Output, sent)
                    .await
                    .map_err(|_| Stop::Aborted)?;
                shared.counts.set(Part::Reading, Waiting::Ended);
                return Ok(());
            }
            let step = shared
                .waiting(Part::Reading, Waiting::Input, steps.recv())
                .await
                .ok_or(Stop::Aborted)?;
            stage.take(step);
            continue;
        }
        let room = !stage.ended && stage.running.len() < window;
        shared.counts.set(Part::Reading, Waiting::Readers);
        tokio::select! {
            biased;
            items = stage.running.next() => {
                shared.counts.set(Part::Reading, Waiting::Working);
                let Some(items) = items else { continue };
                for item in items? {
                    shared
                        .waiting(Part::Reading, Waiting::Output, out.send(item))
                        .await
                        .map_err(|_| Stop::Aborted)?;
                    shared.counts.gave(Part::Reading, 1);
                }
            }
            step = steps.recv(), if room => {
                shared.counts.set(Part::Reading, Waiting::Working);
                stage.take(step.ok_or(Stop::Aborted)?);
            }
        }
    }
}

/// The state of the reading stage.
struct Reading<E, R> {
    env: E,
    pool: Arc<Pool<Counted<R>>>,
    trees: Trees,
    config: Config,
    shared: Arc<Shared>,
    /// The commits of the run being made.
    run: Vec<Oid>,
    /// The runs given to the readers, and the commits skipped between them, in order.
    running: Ordered<Result<Vec<Item>, Stop>>,
    ended: bool,
}

impl<E: Env, R: ObjectReader + Send + 'static> Reading<E, R> {
    /// Takes a step of the walk.
    fn take(&mut self, step: Step) {
        if !matches!(step, Step::End) {
            self.shared.counts.took(Part::Reading, 1);
        }
        match step {
            Step::Todo(id) => {
                self.run.push(id);
                if self.run.len() == RUN {
                    self.dispatch();
                }
            }
            Step::Skip { id, changeset } => {
                self.dispatch();
                self.running
                    .push_done(Ok(vec![Item::Skip { id, changeset }]));
            }
            Step::End => {
                self.dispatch();
                self.ended = true;
            }
        }
    }

    /// Gives the run being made to a reader.
    fn dispatch(&mut self) {
        if self.run.is_empty() {
            return;
        }
        let ids = std::mem::take(&mut self.run);
        let mut trees = self.trees.clone();
        let config = self.config;
        let shared = Arc::clone(&self.shared);
        let job = Arc::clone(&self.pool).run(self.env.clone(), move |reader| {
            read_commits(reader, &mut trees, &ids, config)
        });
        self.running.push(async move {
            let job = job.await?;
            shared.stages(|stages| stages.read.add(job.time, job.objects, job.bytes));
            let changes: u64 = job.out.iter().map(|read| read.changes.len() as u64).sum();
            shared.hold(Gauge::Changes, changes);
            if let Some(error) = job.error {
                return Err(Stop::Failed(error));
            }
            Ok(job
                .out
                .into_iter()
                .map(|read| Item::Read(Box::new(read)))
                .collect())
        });
    }
}
