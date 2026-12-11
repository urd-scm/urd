//! An import checked again, by the ids of trees: what the map of a source says, against
//! the repository of git it came from.
//!
//! An import verifies each commit as it records it: git's id of the tree of its changeset
//! is the id of the commit's tree, or the commit is not mapped. [`verify`] asks the same
//! question again, later, of what the repository holds: for each commit that git's
//! references reach and that the map of the source names, the commit is read from git (its
//! bytes hashed to its id), and git's id of the tree of the changeset the map names
//! ([`RepoApi::git_tree`]) is compared with the commit's tree. A map entry that names the
//! wrong changeset, a changeset whose tree was damaged since, a derived value that lies:
//! each shows as a commit whose trees differ, which is given to the caller with both ids.
//!
//! It reads the values the repository keeps: git's id of each tree, derived and stored
//! when the import verified it. It does not derive them again.
//!
//! # Which commits
//!
//! The repository's interface answers whether given ids are mapped, and does not list a
//! map. So the commits checked are those git's references reach, all of them, looked up
//! in the map a thousand at a time: a commit mapped from a branch since removed from git is
//! not checked.
//!
//! **A sample** ([`Verify::with_sample`]) checks `size` of the mapped commits, drawn from a
//! seed, each mapped commit as likely as any other, wherever it is in the history: the walk
//! and the map are read whole, and only the commits drawn are read from git and checked.
//! The same seed draws the same commits from the same history and map.
//!
//! # Memory and speed
//!
//! It streams: the walk of git, the look-ups in the map and the reading of commits go a
//! chunk of commits at a time, each stage a task joined to the next by a queue of two
//! chunks, so that git walks while the map is read and the trees compared. It holds a few
//! chunks, and with a sample, the sample.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::Instant;
use urd_engine::{MAX_CALL_BYTES, MAX_ITEMS, NoGitTree, RepoApi, SourceId, SourceName};
use urd_env::Env;
use urd_git::commit::Commit;
use urd_git::oid::{Kind, Oid};
use urd_types::id::ChangesetId;

use crate::error::Error;
use crate::export::join::join_all;
use crate::pipeline::DEFAULT_READERS;
use crate::source::{ObjectReader, Repository};

/// The commits taken from the walk at once, and looked up in the map in one call.
const CHUNK: usize = MAX_ITEMS;

/// The trees of changesets asked for at once.
const WINDOW: usize = 256;

/// What to check: the map of which source, and all of it or a sample.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verify {
    /// The source whose map is checked.
    pub source: SourceName,
    /// A sample to check instead of every commit mapped.
    pub sample: Option<Sample>,
    /// The readers of the repository of git at once: each a process of git. At least 1.
    pub readers: usize,
}

impl Verify {
    /// A check of every commit `source` maps, among those git's references reach, with
    /// [`DEFAULT_READERS`] readers.
    pub fn new(source: SourceName) -> Self {
        Self {
            source,
            sample: None,
            readers: DEFAULT_READERS,
        }
    }

    /// The same check, with `readers` readers.
    #[must_use]
    pub fn with_readers(mut self, readers: usize) -> Self {
        self.readers = readers;
        self
    }

    /// The same check, of `sample` only.
    #[must_use]
    pub fn with_sample(mut self, sample: Sample) -> Self {
        self.sample = Some(sample);
        self
    }
}

/// A sample: how many mapped commits to check, and the seed that draws them. See [the
/// module documentation](self#which-commits).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Sample {
    /// How many: all of them, if the map has no more.
    pub size: u64,
    /// The seed of the draw.
    pub seed: u64,
}

/// A commit checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checked {
    /// The commit.
    pub commit: Oid,
    /// The changeset the map names for it.
    pub changeset: ChangesetId,
    /// The commit's tree, as git has it.
    pub tree: Oid,
    /// Git's id of the tree of the changeset, as the repository gives it, or why it has
    /// none.
    pub found: Result<Oid, NoGitTree>,
}

impl Checked {
    /// Whether the changeset gives the commit's tree.
    pub fn is_match(&self) -> bool {
        self.found.as_ref() == Ok(&self.tree)
    }
}

/// What a check found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Verified {
    /// The commits git's references reach.
    pub walked: u64,
    /// Of them, those the map names.
    pub mapped: u64,
    /// Of them, those checked: all, or the sample.
    pub checked: u64,
    /// Of them, those whose changeset does not give their tree.
    pub mismatches: u64,
    /// The sample drawn, if one was.
    pub sample: Option<Sample>,
    /// The time the check took.
    pub time: Duration,
}

/// Why a check could not be made.
#[derive(Debug)]
#[non_exhaustive]
pub enum VerifyError {
    /// The source was never declared: nothing was imported from it.
    Undeclared(SourceName),
    /// The repository of git could not be read, or is broken.
    Read(Error),
    /// A call of the repository of Urd failed.
    Repository {
        /// What was being done.
        doing: &'static str,
        /// The error.
        error: urd_engine::Error,
    },
    /// A task of the check stopped without its answer: it panicked, or its runtime is going
    /// away.
    Stopped(String),
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Undeclared(source) => {
                write!(f, "nothing was imported from the source {source}")
            }
            Self::Read(error) => write!(f, "reading the repository of git: {error}"),
            Self::Repository { doing, error } => write!(f, "{doing}: {error}"),
            Self::Stopped(why) => write!(f, "a task of the check stopped: {why}"),
        }
    }
}

impl std::error::Error for VerifyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            Self::Repository { error, .. } => Some(error),
            _ => None,
        }
    }
}

impl From<Error> for VerifyError {
    fn from(error: Error) -> Self {
        Self::Read(error)
    }
}

/// A failure of a call of the repository of Urd while `doing`.
fn repository(doing: &'static str) -> impl FnOnce(urd_engine::Error) -> VerifyError {
    move |error| VerifyError::Repository { doing, error }
}

/// What a stage gives the next: a chunk, or the failure that stopped it.
type Staged<T> = Result<T, VerifyError>;

/// The counts of the walk and of the map, kept by the stages.
#[derive(Default)]
struct Counts {
    walked: AtomicU64,
    mapped: AtomicU64,
}

/// Checks the map of `verify.source` in `api` against the repository of git `from`: see
/// the [module documentation](self). Each commit checked is given to `each`, in the order
/// of git's walk, parents first, and so is every mismatch.
///
/// It must run inside a tokio runtime: it spawns its stages as tasks.
///
/// # Errors
///
/// [`VerifyError::Undeclared`] if nothing was imported from the source;
/// [`VerifyError::Read`] if git can't be read, or gives a commit that does not hash to its
/// id or does not read; [`VerifyError::Repository`] if a call of `api` fails;
/// [`VerifyError::Stopped`] if a task panics. A mismatch is no error: it is counted, and
/// given to `each`.
pub async fn verify<E, R, A>(
    env: &E,
    from: R,
    api: &A,
    verify: &Verify,
    mut each: impl FnMut(&Checked),
) -> Result<Verified, VerifyError>
where
    E: Env,
    R: Repository + 'static,
    R::Reader: 'static,
    R::Commits: 'static,
    A: RepoApi + Clone + 'static,
{
    let start = Instant::now();
    let declared = api
        .declaration(&verify.source)
        .await
        .map_err(repository("reading the declaration of the source"))?;
    if declared.is_none() {
        return Err(VerifyError::Undeclared(verify.source.clone()));
    }
    let repo = Arc::new(from);
    let readers = verify.readers.max(1);
    let (reach, readers) = {
        let repo = Arc::clone(&repo);
        env.blocking(move || -> Result<_, Error> {
            let mut reach: Vec<Oid> = repo
                .references()?
                .iter()
                .map(|reference| reference.target)
                .collect();
            reach.sort_unstable();
            reach.dedup();
            let readers = (0..readers)
                .map(|_| repo.reader())
                .collect::<Result<Vec<_>, _>>()?;
            Ok((reach, Readers { idle: readers }))
        })
        .await?
    };
    let counts = Arc::new(Counts::default());
    let mut tasks: JoinSet<()> = JoinSet::new();
    let (walked, to_look_up) = mpsc::channel(2);
    tasks.spawn(walk(env.clone(), repo, reach, walked));
    let mut verified = Verified {
        sample: verify.sample,
        ..Verified::default()
    };
    let mut check = |checked: &Checked| {
        verified.checked += 1;
        if !checked.is_match() {
            verified.mismatches += 1;
        }
        each(checked);
    };
    match verify.sample {
        None => {
            let (looked_up, to_read) = mpsc::channel(2);
            let (read, mut to_check) = mpsc::channel(2);
            tasks.spawn(look_up_all(
                api.clone(),
                verify.source.clone(),
                to_look_up,
                looked_up,
                Arc::clone(&counts),
            ));
            tasks.spawn(reading(env.clone(), readers, to_read, read));
            while let Some(chunk) = to_check.recv().await {
                for checked in compare(api, chunk?).await? {
                    check(&checked);
                }
            }
        }
        Some(sample) => {
            let drawn = draw(api, &verify.source, sample, to_look_up, &counts).await?;
            let mut readers = readers;
            for chunk in drawn.chunks(CHUNK) {
                let read = readers.read(env, chunk.to_vec()).await;
                for checked in compare(api, read?).await? {
                    check(&checked);
                }
            }
        }
    }
    // Every stage gave its last chunk, or its failure, before its queue closed.
    while let Some(ended) = tasks.join_next().await {
        if let Err(error) = ended {
            return Err(VerifyError::Stopped(error.to_string()));
        }
    }
    verified.walked = counts.walked.load(Ordering::Acquire);
    verified.mapped = counts.mapped.load(Ordering::Acquire);
    verified.time = start.elapsed();
    Ok(verified)
}

/// The walk: the commits `reach` reaches, parents first, a chunk at a time to `out`.
async fn walk<E: Env, R>(env: E, repo: Arc<R>, reach: Vec<Oid>, out: mpsc::Sender<Staged<Vec<Oid>>>)
where
    R: Repository + 'static,
    R::Commits: 'static,
{
    let started = env.blocking(move || repo.commits(&reach, &[])).await;
    let mut commits = match started {
        Ok(commits) => commits,
        Err(error) => {
            let _ = out.send(Err(error.into())).await;
            return;
        }
    };
    loop {
        let (back, chunk) = env
            .blocking(move || {
                let chunk: Result<Vec<Oid>, Error> = commits
                    .by_ref()
                    .take(CHUNK)
                    .map(|commit| commit.map(|commit| commit.id))
                    .collect();
                (commits, chunk)
            })
            .await;
        commits = back;
        let last = !matches!(&chunk, Ok(chunk) if chunk.len() == CHUNK);
        let chunk = chunk.map_err(VerifyError::from);
        let empty = matches!(&chunk, Ok(chunk) if chunk.is_empty());
        if (!empty && out.send(chunk).await.is_err()) || last {
            return;
        }
    }
}

/// The commits of `chunk` the map of `source` names, each with its changeset, in order.
async fn look_up<A: RepoApi>(
    api: &A,
    source: &SourceName,
    chunk: &[Oid],
) -> Result<Vec<(Oid, ChangesetId)>, VerifyError> {
    let ids = chunk
        .iter()
        .map(|commit| {
            SourceId::new(commit.as_bytes().to_vec())
                .map_err(|error| VerifyError::Stopped(format!("the id of {commit}: {error}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mapped = api
        .mapped_ids(source, &ids)
        .await
        .map_err(repository("looking commits up in the map"))?;
    Ok(chunk
        .iter()
        .zip(mapped)
        .filter_map(|(&commit, changeset)| Some((commit, changeset?)))
        .collect())
}

/// The look-up of a whole check: each chunk walked looked up in the map, the commits mapped
/// given to `out` with their changesets.
async fn look_up_all<A: RepoApi>(
    api: A,
    source: SourceName,
    mut input: mpsc::Receiver<Staged<Vec<Oid>>>,
    out: mpsc::Sender<Staged<Vec<(Oid, ChangesetId)>>>,
    counts: Arc<Counts>,
) {
    while let Some(chunk) = input.recv().await {
        let mapped = async {
            let chunk = chunk?;
            counts
                .walked
                .fetch_add(chunk.len() as u64, Ordering::AcqRel);
            let mapped = look_up(&api, &source, &chunk).await?;
            counts
                .mapped
                .fetch_add(mapped.len() as u64, Ordering::AcqRel);
            Ok(mapped)
        }
        .await;
        let failed = mapped.is_err();
        if out.send(mapped).await.is_err() || failed {
            return;
        }
    }
}

/// The reading of a whole check: the commits of each chunk mapped read from git, to `out`
/// with their trees.
async fn reading<E: Env, Rd>(
    env: E,
    mut readers: Readers<Rd>,
    mut input: mpsc::Receiver<Staged<Vec<(Oid, ChangesetId)>>>,
    out: mpsc::Sender<Staged<Vec<(Oid, ChangesetId, Oid)>>>,
) where
    Rd: ObjectReader + Send + 'static,
{
    while let Some(mapped) = input.recv().await {
        let read = match mapped {
            Ok(mapped) => readers.read(&env, mapped).await,
            Err(error) => Err(error),
        };
        let failed = read.is_err();
        if out.send(read).await.is_err() || failed {
            return;
        }
    }
}

/// Looks every chunk walked up in the map of `source`, and draws `sample` of the commits
/// mapped: each kept with its place in the walk, then given in the walk's order.
async fn draw<A: RepoApi>(
    api: &A,
    source: &SourceName,
    sample: Sample,
    mut input: mpsc::Receiver<Staged<Vec<Oid>>>,
    counts: &Counts,
) -> Result<Vec<(Oid, ChangesetId)>, VerifyError> {
    let size = usize::try_from(sample.size).unwrap_or(usize::MAX);
    let mut draws = Draws::new(sample.seed);
    let mut kept: Vec<(u64, Oid, ChangesetId)> = Vec::new();
    let mut seen: u64 = 0;
    while let Some(chunk) = input.recv().await {
        let chunk = chunk?;
        counts
            .walked
            .fetch_add(chunk.len() as u64, Ordering::AcqRel);
        for (commit, changeset) in look_up(api, source, &chunk).await? {
            // Each of the first `size` is kept; each later one takes the place of one kept
            // with the chance that keeps every one equally likely to be in the end.
            if kept.len() < size {
                kept.push((seen, commit, changeset));
            } else if let Ok(at) = usize::try_from(draws.below(seen + 1))
                && at < size
            {
                kept[at] = (seen, commit, changeset);
            }
            seen += 1;
        }
    }
    counts.mapped.store(seen, Ordering::Release);
    kept.sort_unstable_by_key(|&(at, _, _)| at);
    Ok(kept
        .into_iter()
        .map(|(_, commit, changeset)| (commit, changeset))
        .collect())
}

/// The readers of a check, each a process of git: a chunk of commits is shared between
/// them, each part read on a blocking thread of its own.
struct Readers<Rd> {
    idle: Vec<Rd>,
}

impl<Rd: ObjectReader + Send + 'static> Readers<Rd> {
    /// The commits of `mapped`, read from git, each with the tree it names, in order.
    async fn read<E: Env>(
        &mut self,
        env: &E,
        mapped: Vec<(Oid, ChangesetId)>,
    ) -> Staged<Vec<(Oid, ChangesetId, Oid)>> {
        if mapped.is_empty() {
            return Ok(Vec::new());
        }
        if self.idle.is_empty() {
            return Err(Error::Stopped.into());
        }
        let each = mapped.len().div_ceil(self.idle.len());
        let mut parts: Vec<Vec<(Oid, ChangesetId)>> = Vec::new();
        let mut rest = mapped.into_iter().peekable();
        while rest.peek().is_some() {
            parts.push(rest.by_ref().take(each).collect());
        }
        let readers: Vec<Rd> = self.idle.drain(..parts.len()).collect();
        let jobs = parts.into_iter().zip(readers).map(|(part, mut reader)| {
            env.blocking(move || {
                let read = trees_of(&mut reader, part);
                (reader, read)
            })
        });
        let mut read = Vec::new();
        let mut failed = None;
        for (reader, part) in join_all(jobs).await {
            self.idle.push(reader);
            match part {
                Ok(part) => read.extend(part),
                Err(error) => {
                    failed.get_or_insert(error);
                }
            }
        }
        match failed {
            Some(error) => Err(error.into()),
            None => Ok(read),
        }
    }
}

/// The commits of `mapped`, read through `reader`, each with the tree it names.
fn trees_of<Rd: ObjectReader>(
    reader: &mut Rd,
    mapped: Vec<(Oid, ChangesetId)>,
) -> Result<Vec<(Oid, ChangesetId, Oid)>, Error> {
    let corrupt = |id: Oid, what: String| Error::Corrupt { id, what };
    let ids: Vec<Oid> = mapped.iter().map(|&(commit, _)| commit).collect();
    let mut read = Vec::with_capacity(mapped.len());
    for (answer, (commit, changeset)) in reader.read_many(ids, MAX_CALL_BYTES).zip(mapped) {
        let (id, object) = answer?;
        let object = object.ok_or(Error::Missing(id))?;
        if object.kind != Kind::Commit {
            return Err(corrupt(id, format!("a {} where a commit is", object.kind)));
        }
        let bytes = object
            .bytes
            .ok_or_else(|| corrupt(id, format!("a commit of {} bytes", object.size)))?;
        let tree = Commit::parse(&bytes)
            .ok()
            .and_then(|parsed| parsed.tree())
            .ok_or_else(|| corrupt(id, "a commit without a tree that reads".to_owned()))?;
        read.push((commit, changeset, tree));
    }
    Ok(read)
}

/// Each commit of `chunk` checked: git's id of the tree of its changeset, asked of `api`
/// a window at a time, against its tree.
async fn compare<A: RepoApi>(
    api: &A,
    chunk: Vec<(Oid, ChangesetId, Oid)>,
) -> Result<Vec<Checked>, VerifyError> {
    let mut checked = Vec::with_capacity(chunk.len());
    for window in chunk.chunks(WINDOW) {
        let found = join_all(
            window
                .iter()
                .map(|&(_, changeset, _)| api.git_tree(changeset)),
        )
        .await;
        for (&(commit, changeset, tree), found) in window.iter().zip(found) {
            checked.push(Checked {
                commit,
                changeset,
                tree,
                found: found.map_err(repository("computing git's tree id of a changeset"))?,
            });
        }
    }
    Ok(checked)
}

/// The draws of a sample: `SplitMix64`, from its seed, so that a seed gives the same draws on
/// every machine.
struct Draws(u64);

impl Draws {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number below `n`, which is at least 1.
    fn below(&mut self, n: u64) -> u64 {
        let wide = u128::from(self.next()) * u128::from(n);
        u64::try_from(wide >> 64).unwrap_or(0)
    }
}
