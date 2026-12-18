//! The import of a git repository into a repository of Urd: what a user runs.
//!
//! [`import`] joins the stages of the [crate](super) into one, and makes the rules of an
//! import true by its order, not by care:
//!
//! 1. **Parents before children.** The commits come parents first, and a changeset is put
//!    only after its parents are known.
//! 2. **Contents, then changesets, then the map, then references**, each naming only what
//!    is durable before it.
//! 3. **Resumable.** The map is read first: a commit mapped already is skipped, and an
//!    import stopped anywhere, run again, ends as if it had never stopped.
//! 4. **The same ids.** The same source and configuration give the same changesets, and
//!    the configuration's hash is declared with the source, so that resuming with another
//!    is refused before anything is written.
//! 5. **References last**, once every commit they reach is mapped and verified.
//!
//! # The stages
//!
//! - **Declare** the source with the hash of the [configuration](Config).
//! - **Walk** the commits the chosen references reach, parents first, and look them up in
//!   the map, a thousand at a time: a mapped commit is skipped, and its changeset is what its
//!   children name.
//! - **Read** each commit and the changes of its tree against its first parent's
//!   ([`changes`](crate::changes)), over several readers at once, ahead of the conversion.
//! - **Store the contents** its changes write: each git blob id looked up in the
//!   repository's aliases; the blobs not there read and put, and **the git blob id the
//!   repository computed as it stored them checked against the id the tree names**, a
//!   mismatch failing the import with the commit and the path.
//! - **Convert** each commit in order ([`convert`](crate::convert)).
//! - **Put** the changesets of a batch, parents first; **verify** each commit: git's id of
//!   the tree of its changeset is the commit's tree's; then one **barrier**, which makes them
//!   durable, and only then **map** the batch. The next batch is put while the barrier runs.
//! - **References**: each ref made, or moved forward; each tag made; then one barrier.
//!
//! # Batches and durability
//!
//! A repository that defers durability to a barrier answers its writes once applied; the
//! caller gives the import its [`Barrier`]. A batch is [`Import::batch`] commits, at most
//! [`MAX_ENTRIES`]: its changesets are put and verified, then one barrier makes them durable,
//! and only once it has returned is the batch's map written. The next barrier makes that map
//! durable, with the next batch's changesets; the last batch's map, the barrier after the
//! references. So after a crash the repository is as the last barrier left it: a map entry
//! never names a changeset that is not durable, and a batch done again writes nothing
//! twice, as every put is idempotent.
//!
//! A batch's barrier would leave the import idle for as long as it runs, so the next batch is
//! put and verified meanwhile. At most two batches are in flight: the one whose barrier runs,
//! and the one being put; a batch's barrier starts only once the barrier before it has
//! returned and that batch's map is written. At a crash, the changesets of those two
//! batches may be lost, and are written again; the batch before them, whose changesets are
//! durable and whose map may not be, is put again too, which writes nothing.
//!
//! # Progress
//!
//! An import of a long history runs for a long time. Its caller may be told how far it has
//! got ([`Import::with_progress`]): once when the walk ends, which gives the number of
//! commits to come, and after each batch once the barrier that makes its map durable has
//! returned, so that what it is told is imported stays imported, whatever happens next.
//!
//! # What runs where
//!
//! Tasks joined by bounded queues, and the readers on the threads of [`Env::blocking`]:
//!
//! - the **walk** reads the walk of git a thousand commits at a time and looks them up in
//!   the map;
//! - the **reading** gives the commits to the readers in runs of sixteen, as many runs at
//!   once as twice the readers, and takes their changes back in order; queued after it, at
//!   most 256 commits;
//! - the **contents** take the commits in groups of at most 64, look their new blobs up,
//!   and have jobs read those not stored and store them, as many jobs at once as twice the
//!   readers, each reading at most 256 blobs or 16 MiB; queued after it, at most 256
//!   commits;
//! - the **conversion** makes each changeset, in order, and gathers them in batches; at
//!   most one batch waits after it;
//! - the **finish** puts each batch in runs of 64 changesets, while a task of its own
//!   verifies each run put; then makes the batch durable, and maps it, while it puts the
//!   next.
//!
//! So reading runs ahead of the conversion, the contents of the next commits are read and
//! stored while the current ones are converted, a batch is put and verified while the next
//! is converted, a run is verified while the next is put, and a batch is made durable while
//! the next is put. Each queue is bounded, so what is held does not grow with the history:
//! see [`Held`] for what is counted.
//!
//! # Memory
//!
//! Nothing is held for the whole history. For a commit, its changes are held from its
//! reading until its conversion, and its changeset until its batch is mapped. The changesets
//! of the commits converted are kept so that their children find them, those of the batches
//! not yet mapped all, and beyond them up to [`Limits::commits`], the least used letting go
//! first: a merge that names a parent seen long before finds it in the map, one read. The
//! contents of git blobs are kept up to [`Limits::blobs`], to look up fewer, and trees up to
//! [`Limits::trees`] bytes, to read fewer.

mod blobs;
mod finish;
pub(crate) mod lru;
mod make;
mod ordered;
mod read;
pub(crate) mod refs;
mod report;
mod shared;
#[cfg(test)]
mod tests;
mod walk;
mod watch;

use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::Instant;
use urd_engine::{MAX_ENTRIES, Moves, NoGitTree, RefName, Refusal, RepoApi, SourceName};
use urd_env::Env;
use urd_git::oid::{Kind, Oid};
use urd_types::Hash;
use urd_types::path::RepoPath;

use crate::changes::Trees;
use crate::config::Config;
use crate::convert::{ConvertError, TagError};
use crate::error::Error;
use crate::names::{Named, Proposal};
use crate::source::{Reference, Repository};

pub use report::{
    Commits, Held, NotVerifiable, NotVerified, RefDone, RefOutcome, RefRefused, Report, Stage,
    Stages, TagDone, TagOutcome, TagRefused,
};
use watch::Part;
pub use watch::{Readers, StageState, Stall, Waiting, Watch};

/// The readers an import opens by default.
pub const DEFAULT_READERS: usize = 4;

/// The commits of a batch by default: the most one write of the map holds.
pub const DEFAULT_BATCH: usize = MAX_ENTRIES;

/// What an import does: from which source, with which configuration, which references, and
/// how.
#[derive(Clone, Debug)]
pub struct Import {
    /// The name of the source, under which its map is kept.
    pub source: SourceName,
    /// The configuration, whose hash is declared with the source.
    pub config: Config,
    /// The refs to make or move.
    pub refs: Vec<RefChoice>,
    /// The tags to make.
    pub tags: Vec<Named>,
    /// The readers of the repository at once: each a process of git over git. At least 1.
    pub readers: usize,
    /// The commits of a batch, made durable together: 1 to [`MAX_ENTRIES`].
    pub batch: usize,
    /// What is held, beyond what the batches in flight need.
    pub limits: Limits,
    /// What is told how far the import has got, if anything is: see [`Progress`].
    pub progress: Option<OnProgress>,
    /// What to do if the import stops making progress: nothing by default. See
    /// [`Watch`].
    pub watch: Option<Watch>,
}

/// How far an import has got: told once when the walk ends, and after each batch once it
/// is durable (see [`Import::with_progress`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    /// The commits so far: walked, skipped, and imported and verified in the batches made
    /// durable. Once the import ends, the counts of its [`Report`].
    pub commits: Commits,
    /// Whether the walk has ended: `commits.walked` is then every commit the references
    /// reach.
    pub walked_all: bool,
    /// The batches made durable.
    pub batches: u64,
    /// The time since the import started.
    pub elapsed: Duration,
}

/// What is told how far an import has got: a function, called on a task of the import. It
/// should return at once: the import waits for it.
#[derive(Clone)]
pub struct OnProgress(Arc<dyn Fn(&Progress) + Send + Sync>);

impl OnProgress {
    /// The function `tell`.
    pub fn new(tell: impl Fn(&Progress) + Send + Sync + 'static) -> Self {
        Self(Arc::new(tell))
    }

    /// Tells `progress`.
    pub(crate) fn tell(&self, progress: &Progress) {
        (self.0)(progress);
    }
}

impl fmt::Debug for OnProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OnProgress(…)")
    }
}

/// A ref an import makes, or moves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefChoice {
    /// Its name.
    pub name: RefName,
    /// The reference of git it follows.
    pub reference: Reference,
    /// How the ref may move once made: forward only by default. A ref that is there
    /// already moves as its own rules say.
    pub moves: Moves,
}

/// What an import holds besides the batches in flight: see [Memory](self#memory).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The changesets of converted commits kept for their children.
    pub commits: usize,
    /// The contents of git blobs kept, by blob id.
    pub blobs: usize,
    /// The bytes of trees kept from one commit to the next.
    pub trees: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            commits: 1 << 16,
            blobs: 1 << 18,
            trees: 64 << 20,
        }
    }
}

impl Import {
    /// An import from `source` under `config` of no reference, with
    /// [`DEFAULT_READERS`] readers, batches of [`DEFAULT_BATCH`] and the default limits.
    pub fn new(source: SourceName, config: Config) -> Self {
        Self {
            source,
            config,
            refs: Vec::new(),
            tags: Vec::new(),
            readers: DEFAULT_READERS,
            batch: DEFAULT_BATCH,
            limits: Limits::default(),
            progress: None,
            watch: None,
        }
    }

    /// The same import, of the refs and the tags `proposal` names, the refs moving forward
    /// only.
    #[must_use]
    pub fn with_proposal(mut self, proposal: &Proposal) -> Self {
        self.refs = proposal
            .refs
            .iter()
            .map(|named| RefChoice {
                name: named.name.clone(),
                reference: named.reference.clone(),
                moves: Moves::Forward,
            })
            .collect();
        self.tags.clone_from(&proposal.tags);
        self
    }

    /// The same import, with `readers` readers.
    #[must_use]
    pub fn with_readers(mut self, readers: usize) -> Self {
        self.readers = readers;
        self
    }

    /// The same import, with batches of `batch` commits.
    #[must_use]
    pub fn with_batch(mut self, batch: usize) -> Self {
        self.batch = batch;
        self
    }

    /// The same import, with `limits`.
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// The same import, telling `tell` how far it has got: once when the walk ends, with
    /// every commit walked, and after each batch, once the barrier that makes its map
    /// durable has returned (the next batch's, or for the last batch the one after the
    /// references), so that what it says is imported is durable, and a run after a crash
    /// skips it. Each time, the counts include every count told
    /// before; the last time, they are those of the [`Report`]. An import that finds nothing
    /// new tells the walk's end alone.
    #[must_use]
    pub fn with_progress(mut self, tell: impl Fn(&Progress) + Send + Sync + 'static) -> Self {
        self.progress = Some(OnProgress::new(tell));
        self
    }

    /// The same import, watched by `watch`.
    #[must_use]
    pub fn with_watch(mut self, watch: Watch) -> Self {
        self.watch = Some(watch);
        self
    }
}

/// The error a [`Barrier`] gives.
pub type BarrierError = Box<dyn StdError + Send + Sync>;

/// What makes everything a repository answered durable: `urd-local`'s barrier for a
/// repository on a disk, nothing for one in memory. Any function that gives such a future
/// is one.
pub trait Barrier: Send + Sync + 'static {
    /// Returns once everything answered before it is durable.
    ///
    /// # Errors
    ///
    /// If that can't be done: the import then fails.
    fn barrier(&self) -> impl Future<Output = Result<(), BarrierError>> + Send;
}

impl<F, Fut, E> Barrier for F
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), E>> + Send,
    E: Into<BarrierError>,
{
    fn barrier(&self) -> impl Future<Output = Result<(), BarrierError>> + Send {
        let made = self();
        async move { made.await.map_err(Into::into) }
    }
}

/// Why an import failed. What it wrote before stays, and the same import run again goes on
/// from there.
#[derive(Debug)]
#[non_exhaustive]
pub enum ImportError {
    /// The source is declared with another configuration: nothing was written.
    Configuration {
        /// The source.
        source: SourceName,
        /// The hash it was declared with.
        recorded: Hash,
    },
    /// The repository of git could not be read.
    Read(Error),
    /// A commit could not be converted.
    Convert(ConvertError),
    /// A tag could not be read as one.
    Tag(TagError),
    /// A blob a commit's tree names can't be stored as it should.
    Blob {
        /// The commit that first named it.
        commit: Oid,
        /// The path it named it at.
        path: RepoPath,
        /// The blob.
        blob: Oid,
        /// What is wrong.
        problem: BlobProblem,
    },
    /// Git's id of the tree of a commit's changeset is not the id of the commit's tree.
    NotVerified {
        /// The commit.
        commit: Oid,
        /// Its tree.
        tree: Oid,
        /// What the changeset gives instead.
        found: Result<Oid, NoGitTree>,
    },
    /// A call of the repository of Urd failed.
    Repository {
        /// What was being done.
        doing: &'static str,
        /// The error.
        error: urd_engine::Error,
    },
    /// What was written could not be made durable.
    Barrier(BarrierError),
    /// A task of the import stopped without its answer: it panicked, or its runtime is
    /// going away.
    Stopped(String),
}

/// What is wrong with a blob.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BlobProblem {
    /// The repository of git does not have it.
    Missing,
    /// It is another kind of object.
    Kind(Kind),
    /// It is larger than a content of Urd may be.
    TooLarge {
        /// Its size, in bytes.
        size: u64,
    },
    /// Its bytes, as the repository of Urd hashed them when it stored them, have another
    /// git blob id; `None` if SHA-1's detection of collision attacks refuses them.
    Mismatch {
        /// The git blob id of the bytes.
        found: Option<Oid>,
    },
}

impl fmt::Display for BlobProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("it is not in the repository"),
            Self::Kind(kind) => write!(f, "it is a {kind}, not a blob"),
            Self::TooLarge { size } => write!(
                f,
                "it has {size} bytes, more than a content may have, {}",
                urd_engine::MAX_CALL_BYTES
            ),
            Self::Mismatch { found: Some(found) } => {
                write!(f, "its bytes have the git blob id {found}")
            }
            Self::Mismatch { found: None } => {
                f.write_str("its bytes are refused by SHA-1's detection of collision attacks")
            }
        }
    }
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration { source, recorded } => write!(
                f,
                "the source {source} was imported with another configuration (its hash is \
                 {recorded}): nothing was written"
            ),
            Self::Read(error) => write!(f, "reading the repository of git: {error}"),
            Self::Convert(error) => write!(f, "{error}"),
            Self::Tag(error) => write!(f, "{error}"),
            Self::Blob {
                commit,
                path,
                blob,
                problem,
            } => write!(f, "commit {commit}: the blob {blob} at `{path}`: {problem}"),
            Self::NotVerified {
                commit,
                tree,
                found: Ok(found),
            } => write!(
                f,
                "commit {commit} does not verify: its tree is {tree}, its changeset's is \
                 {found}"
            ),
            Self::NotVerified {
                commit,
                tree,
                found: Err(why),
            } => write!(
                f,
                "commit {commit} does not verify: its tree is {tree}, its changeset's has no \
                 git id: {why}"
            ),
            Self::Repository { doing, error } => write!(f, "{doing}: {error}"),
            Self::Barrier(error) => write!(f, "making what was written durable: {error}"),
            Self::Stopped(why) => write!(f, "a task of the import stopped: {why}"),
        }
    }
}

impl StdError for ImportError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            Self::Convert(error) => Some(error),
            Self::Tag(error) => Some(error),
            Self::Repository { error, .. } => Some(error),
            Self::Barrier(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<Error> for ImportError {
    fn from(error: Error) -> Self {
        Self::Read(error)
    }
}

/// Why a stage of the import ended without its work done.
#[derive(Debug)]
enum Stop {
    /// It failed.
    Failed(ImportError),
    /// A stage next to it stopped: the failure that stopped that one is the cause.
    Aborted,
}

impl From<ImportError> for Stop {
    fn from(error: ImportError) -> Self {
        Self::Failed(error)
    }
}

impl From<Error> for Stop {
    fn from(error: Error) -> Self {
        Self::Failed(ImportError::Read(error))
    }
}

/// The result of a stage.
type Staged = Result<(), Stop>;

/// A failure of a call of `api` while `doing`.
fn repository(doing: &'static str) -> impl FnOnce(urd_engine::Error) -> ImportError {
    move |error| ImportError::Repository { doing, error }
}

/// What the stages of an import share.
struct Setup<E, R: Repository, A, B> {
    env: E,
    repo: Arc<R>,
    api: A,
    barrier: Arc<B>,
    pool: Arc<read::Pool<read::Counted<R::Reader>>>,
    trees: Trees,
    shared: Arc<shared::Shared>,
    source: SourceName,
    config: Config,
    batch: usize,
    limits: Limits,
}

impl<E, R, A, B> Setup<E, R, A, B>
where
    E: Env,
    R: Repository + 'static,
    R::Reader: 'static,
    R::Commits: 'static,
    A: RepoApi + Clone + 'static,
    B: Barrier,
{
    /// Runs the stages, from the walk from `reach` to the finish of the last batch, each a
    /// task, joined by bounded queues; gives the first failure, once every stage ended.
    async fn run(&self, reach: Vec<Oid>) -> Result<(), ImportError> {
        let (walked, to_read) = mpsc::channel(WALKED);
        let (read, to_store) = mpsc::channel(QUEUED);
        let (stored, to_convert) = mpsc::channel(QUEUED);
        let (converted, to_finish) = mpsc::channel(1);
        let mut stages: JoinSet<Staged> = JoinSet::new();
        stages.spawn(walk::walk(
            self.env.clone(),
            Arc::clone(&self.repo),
            self.api.clone(),
            self.source.clone(),
            reach,
            walked,
            Arc::clone(&self.shared),
        ));
        stages.spawn(read::reading(
            self.env.clone(),
            Arc::clone(&self.pool),
            self.trees.clone(),
            self.config,
            to_read,
            read,
            Arc::clone(&self.shared),
        ));
        stages.spawn(blobs::contents(
            self.env.clone(),
            Arc::clone(&self.pool),
            self.api.clone(),
            self.limits.blobs,
            to_store,
            stored,
            Arc::clone(&self.shared),
        ));
        stages.spawn(make::conversion(
            self.api.clone(),
            self.source.clone(),
            self.config,
            self.batch,
            self.limits.commits,
            to_convert,
            converted,
            Arc::clone(&self.shared),
        ));
        stages.spawn(finish::finish(
            self.api.clone(),
            self.source.clone(),
            self.config,
            Arc::clone(&self.barrier),
            to_finish,
            Arc::clone(&self.shared),
        ));
        let mut failed: Option<ImportError> = None;
        let mut aborted = false;
        while let Some(ended) = stages.join_next().await {
            let error = match ended {
                Ok(Ok(())) => continue,
                Ok(Err(Stop::Aborted)) => {
                    aborted = true;
                    continue;
                }
                Ok(Err(Stop::Failed(error))) => error,
                Err(error) if error.is_cancelled() => continue,
                Err(error) => ImportError::Stopped(error.to_string()),
            };
            if failed.is_none() {
                failed = Some(error);
                stages.abort_all();
            }
        }
        match failed {
            Some(error) => Err(error),
            None if aborted => Err(ImportError::Stopped(
                "a stage stopped with no failure to say why".to_owned(),
            )),
            None => Ok(()),
        }
    }
}

/// The capacity of the queue from the walk to the reading, in commits.
const WALKED: usize = 1024;

/// The capacity of the queues between the reading, the contents and the conversion, in
/// commits.
const QUEUED: usize = 256;

/// Imports from the repository of git `from` into `api`, as `import` says, `barrier` making
/// what is written durable at the end of each batch and after the references; reads through
/// `env`'s blocking threads. See the [module documentation](self).
///
/// It must run inside a tokio runtime: it spawns its stages as tasks.
///
/// # Errors
///
/// - [`ImportError::Configuration`] if the source is declared with another configuration,
///   before anything is written;
/// - [`ImportError::Read`] if the repository of git can't be read, or is broken;
/// - [`ImportError::Convert`] if a commit can't be converted, [`ImportError::Tag`] if a tag
///   can't be read;
/// - [`ImportError::Blob`] for a blob that can't be stored as its tree names it;
/// - [`ImportError::NotVerified`] for a commit whose changeset does not give its tree's id,
///   by default (with the configuration that keeps going, it is reported instead);
/// - [`ImportError::Repository`] if a call of `api` fails, [`ImportError::Barrier`] if
///   `barrier` does, [`ImportError::Stopped`] if a task of the import panics.
///
/// What a refused reference is, and a commit that can't be verified, is in the [`Report`],
/// not an error.
pub async fn import<E, R, A, B>(
    env: &E,
    from: R,
    api: &A,
    barrier: B,
    import: Import,
) -> Result<Report, ImportError>
where
    E: Env,
    R: Repository + 'static,
    R::Reader: 'static,
    R::Commits: 'static,
    A: RepoApi + Clone + 'static,
    B: Barrier,
{
    let start = Instant::now();
    let readers = import.readers.max(1);
    let batch = import.batch.clamp(1, MAX_ENTRIES);
    let Import {
        source,
        config,
        refs,
        tags,
        limits,
        progress,
        watch,
        ..
    } = import;
    match api.declare_source(&source, config.hash()).await {
        Ok(()) => {}
        Err(urd_engine::Error::Refused(Refusal::SourceDeclared { recorded, .. })) => {
            return Err(ImportError::Configuration { source, recorded });
        }
        Err(error) => return Err(repository("declaring the source")(error)),
    }
    let repo = Arc::new(from);
    let opened = {
        let repo = Arc::clone(&repo);
        env.blocking(move || {
            (0..readers)
                .map(|_| repo.unchecked_reader().map(read::Counted::new))
                .collect::<Result<Vec<_>, _>>()
        })
        .await?
    };
    let mut reach: Vec<Oid> = refs
        .iter()
        .map(|choice| choice.reference.target)
        .chain(tags.iter().map(|named| named.reference.target))
        .collect();
    reach.sort_unstable();
    reach.dedup();
    let setup = Setup {
        env: env.clone(),
        repo: Arc::clone(&repo),
        api: api.clone(),
        barrier: Arc::new(barrier),
        pool: read::Pool::new(opened),
        trees: Trees::new(limits.trees),
        shared: Arc::new(shared::Shared::new(readers, batch, start, progress)),
        source: source.clone(),
        config,
        batch,
        limits,
    };
    if let Some(watch) = watch {
        watch::start(watch, &setup.shared.counts, setup.pool.turns());
    }
    setup.run(reach).await?;
    let Setup {
        barrier,
        trees,
        shared,
        pool,
        ..
    } = setup;
    shared.held_trees(trees.held());

    let refs_start = Instant::now();
    shared.counts.set(Part::References, Waiting::Working);
    let (refs, tags) =
        refs::references(env, &repo, api, &source, refs, tags, config, &shared).await?;
    let barrier_start = Instant::now();
    shared.counts.barrier_asked();
    shared
        .waiting(Part::References, Waiting::Barrier, barrier.barrier())
        .await
        .map_err(ImportError::Barrier)?;
    shared.counts.barrier_answered();
    // It made the last batch's map durable.
    shared.end_durable();
    shared.counts.set(Part::References, Waiting::Ended);
    // The readers are kept until here, so that the watchdog follows the import to its end.
    drop(pool);
    let mut report = shared.report();
    report.stages.barriers.add(barrier_start.elapsed(), 1, 0);
    report.stages.refs.add(
        barrier_start.duration_since(refs_start),
        (refs.len() + tags.len()) as u64,
        0,
    );
    report.refs = refs;
    report.tags = tags;
    report.stages.total = start.elapsed();
    Ok(report)
}
