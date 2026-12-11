//! The watchdog of an import: what each stage has taken and given, what it waits on, and,
//! when nothing moved for a while, one account of all of it.
//!
//! An import whose stages wait on each other in a circle stops without an error: every
//! task is parked, and nothing says which one waits on which. So each stage counts what it
//! takes from the queue before it and what it gives to the queue after it, and says what it
//! waits on before each wait; the readers count the jobs that wait for a reader and those
//! that read. These are atomics, written as the stages go and read only by the watchdog: a
//! few uncontended writes per commit.
//!
//! The watchdog, when the caller asks for one ([`Watch`]), is a task of its own that looks
//! at the counts a few times per period: when none moved for [`Watch::after`], it gives a
//! [`Stall`] to [`Watch::tell`], once, until something moves again. It ends with the
//! import: it holds the import's state only weakly, and stops once that is gone.

use std::fmt;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use tokio::sync::Semaphore;
use tokio::time::Instant;

/// What an import does when it stops making progress.
///
/// Each stage of an import counts what it takes and gives, and says what it waits on; the
/// readers count the jobs that wait for a turn and those that read. With a watch, a task of
/// the import looks at the counts a few times per [`Watch::after`]: when none moved for that
/// long, it gives a [`Stall`] to [`Watch::tell`], once, until something moves again. The
/// counts cost the stages a few uncontended atomic writes per commit, watched or not.
#[derive(Clone)]
pub struct Watch {
    /// How long every count may stay still before the import is said to be stuck.
    pub after: Duration,
    /// Given what each stage waits on, once per stop, on a task of the import's runtime.
    pub tell: Arc<dyn Fn(&Stall) + Send + Sync>,
}

impl Watch {
    /// A watch that gives `tell` a [`Stall`] once nothing moved for `after`.
    pub fn new(after: Duration, tell: impl Fn(&Stall) + Send + Sync + 'static) -> Self {
        Self {
            after,
            tell: Arc::new(tell),
        }
    }
}

impl fmt::Debug for Watch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Watch")
            .field("after", &self.after)
            .finish_non_exhaustive()
    }
}

/// What a stage waits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Waiting {
    /// It has not started.
    NotStarted,
    /// It works, and waits on nothing of the import.
    Working,
    /// Its input: the queue from the stage before it is empty.
    Input,
    /// Room in the queue to the stage after it.
    Output,
    /// The repository of git: its walk, or a read on a blocking thread.
    Source,
    /// The jobs it gave the readers: to get a reader, to read, or to store what they read.
    Readers,
    /// A call of the repository of Urd.
    Repository,
    /// The verification of the changesets it put.
    Verification,
    /// A barrier.
    Barrier,
    /// It ended.
    Ended,
}

impl Waiting {
    const ALL: [Self; 10] = [
        Self::NotStarted,
        Self::Working,
        Self::Input,
        Self::Output,
        Self::Source,
        Self::Readers,
        Self::Repository,
        Self::Verification,
        Self::Barrier,
        Self::Ended,
    ];

    fn code(self) -> u8 {
        // The variants are fewer than 256.
        Self::ALL
            .iter()
            .position(|&waiting| waiting == self)
            .and_then(|at| u8::try_from(at).ok())
            .unwrap_or(0)
    }

    fn from_code(code: u8) -> Self {
        Self::ALL
            .get(usize::from(code))
            .copied()
            .unwrap_or(Self::NotStarted)
    }
}

impl fmt::Display for Waiting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotStarted => "has not started",
            Self::Working => "works",
            Self::Input => "waits for its input",
            Self::Output => "waits for room in its output",
            Self::Source => "waits for the repository of git",
            Self::Readers => "waits for its jobs of the readers",
            Self::Repository => "waits for a call of the repository",
            Self::Verification => "waits for the verification",
            Self::Barrier => "waits for a barrier",
            Self::Ended => "ended",
        })
    }
}

/// A part of the import that the watchdog follows, in the order of the pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Part {
    /// The walk: takes commits from git's walk, gives steps.
    Walk,
    /// The reading: takes steps, gives commits read or skipped.
    Reading,
    /// The contents: takes commits, gives them with their contents stored.
    Contents,
    /// The conversion: takes commits, gives batches.
    Conversion,
    /// The finish: takes batches, gives batches made durable.
    Finish,
    /// The references, once every batch is durable: gives refs and tags done.
    References,
}

/// The number of parts.
const PARTS: usize = 6;

impl Part {
    const ALL: [Self; PARTS] = [
        Self::Walk,
        Self::Reading,
        Self::Contents,
        Self::Conversion,
        Self::Finish,
        Self::References,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Walk => "walk",
            Self::Reading => "reading",
            Self::Contents => "contents",
            Self::Conversion => "conversion",
            Self::Finish => "finish",
            Self::References => "references",
        }
    }

    /// Whether the part before it gives what it takes, one for one.
    fn fed(self) -> bool {
        !matches!(self, Self::Walk | Self::References)
    }
}

/// What the stages tell the watchdog.
#[derive(Debug)]
pub(super) struct Counts {
    waiting: [AtomicU8; PARTS],
    taken: [AtomicU64; PARTS],
    given: [AtomicU64; PARTS],
    /// The number of the batch being finished, plus one; 0 if none is.
    batch: AtomicU64,
    put: AtomicU64,
    verified: AtomicU64,
    barriers_asked: AtomicU64,
    barriers_answered: AtomicU64,
}

impl Default for Counts {
    fn default() -> Self {
        Self {
            waiting: std::array::from_fn(|_| AtomicU8::new(Waiting::NotStarted.code())),
            taken: std::array::from_fn(|_| AtomicU64::new(0)),
            given: std::array::from_fn(|_| AtomicU64::new(0)),
            batch: AtomicU64::new(0),
            put: AtomicU64::new(0),
            verified: AtomicU64::new(0),
            barriers_asked: AtomicU64::new(0),
            barriers_answered: AtomicU64::new(0),
        }
    }
}

/// Where `part` is in an array of parts.
fn at(part: Part) -> usize {
    part as usize
}

impl Counts {
    /// Says that `part` waits on `on`.
    pub(super) fn set(&self, part: Part, on: Waiting) {
        if let Some(waiting) = self.waiting.get(at(part)) {
            waiting.store(on.code(), Ordering::Relaxed);
        }
    }

    /// What `part` waits on.
    #[cfg(test)]
    pub(super) fn waits(&self, part: Part) -> Waiting {
        self.waiting
            .get(at(part))
            .map_or(Waiting::NotStarted, |code| {
                Waiting::from_code(code.load(Ordering::Relaxed))
            })
    }

    /// Counts `n` things taken by `part` from its input.
    pub(super) fn took(&self, part: Part, n: u64) {
        if let Some(taken) = self.taken.get(at(part)) {
            taken.fetch_add(n, Ordering::Relaxed);
        }
    }

    /// Counts `n` things given by `part` to its output.
    pub(super) fn gave(&self, part: Part, n: u64) {
        if let Some(given) = self.given.get(at(part)) {
            given.fetch_add(n, Ordering::Relaxed);
        }
    }

    /// Says that the batch `index` is being finished, or none if `None`.
    pub(super) fn finishing(&self, index: Option<u64>) {
        let value = index.map_or(0, |index| index.saturating_add(1));
        self.batch.store(value, Ordering::Relaxed);
    }

    /// Counts `n` changesets put.
    pub(super) fn put(&self, n: u64) {
        self.put.fetch_add(n, Ordering::Relaxed);
    }

    /// Counts `n` changesets verified, or found not verifiable.
    pub(super) fn verified(&self, n: u64) {
        self.verified.fetch_add(n, Ordering::Relaxed);
    }

    /// Counts a barrier asked.
    pub(super) fn barrier_asked(&self) {
        self.barriers_asked.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a barrier answered.
    pub(super) fn barrier_answered(&self) {
        self.barriers_answered.fetch_add(1, Ordering::Relaxed);
    }

    /// The sum of every count: it moves when anything moves.
    fn sum(&self) -> u64 {
        let load = |count: &AtomicU64| count.load(Ordering::Relaxed);
        self.taken
            .iter()
            .chain(&self.given)
            .chain([
                &self.put,
                &self.verified,
                &self.barriers_asked,
                &self.barriers_answered,
            ])
            .map(load)
            .fold(0, u64::wrapping_add)
    }
}

/// What the readers tell the watchdog: their turns, and the jobs that wait for one or hold
/// one.
#[derive(Debug)]
pub(super) struct Turns {
    /// One for each reader a job may take.
    pub(super) permits: Arc<Semaphore>,
    readers: usize,
    idle: AtomicUsize,
    waiting: AtomicU64,
    reading: AtomicU64,
    ended: AtomicU64,
}

impl Turns {
    pub(super) fn new(readers: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(readers)),
            readers,
            idle: AtomicUsize::new(readers),
            waiting: AtomicU64::new(0),
            reading: AtomicU64::new(0),
            ended: AtomicU64::new(0),
        }
    }

    /// A job starts waiting for a turn: the guard counts it until it is dropped.
    pub(super) fn wait(self: &Arc<Self>) -> Waits {
        self.waiting.fetch_add(1, Ordering::Relaxed);
        Waits(Arc::clone(self))
    }

    /// A job took a reader.
    pub(super) fn took_reader(&self) {
        self.idle.fetch_sub(1, Ordering::Relaxed);
        self.reading.fetch_add(1, Ordering::Relaxed);
    }

    /// A job gave its reader back.
    pub(super) fn gave_reader(&self) {
        self.reading.fetch_sub(1, Ordering::Relaxed);
        self.idle.fetch_add(1, Ordering::Relaxed);
        self.ended.fetch_add(1, Ordering::Relaxed);
    }

    /// The jobs that wait for a turn.
    #[cfg(test)]
    pub(super) fn waiting(&self) -> u64 {
        self.waiting.load(Ordering::Relaxed)
    }

    fn state(&self) -> Readers {
        Readers {
            readers: self.readers,
            idle: self.idle.load(Ordering::Relaxed),
            turns: self.permits.available_permits(),
            waiting: self.waiting.load(Ordering::Relaxed),
            reading: self.reading.load(Ordering::Relaxed),
        }
    }
}

/// A job counted as waiting for a turn, until it is dropped.
pub(super) struct Waits(Arc<Turns>);

impl Drop for Waits {
    fn drop(&mut self) {
        // A count the watchdog reads, nothing more.
        self.0.waiting.fetch_sub(1, Ordering::Relaxed);
    }
}

/// What an import was doing when nothing of it had moved for a while: what each stage had
/// taken and given and what it waited on, the readers, and the batch being finished.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stall {
    /// How long nothing had moved.
    pub still: Duration,
    /// Each stage, in the order of the pipeline, the references last.
    pub stages: Vec<StageState>,
    /// The readers.
    pub readers: Readers,
    /// The number of the batch being finished, from 0, if one is.
    pub batch: Option<u64>,
    /// The changesets put so far.
    pub put: u64,
    /// The changesets verified so far, or found not verifiable.
    pub verified: u64,
    /// Whether a barrier was asked and not answered.
    pub barrier: bool,
}

impl Stall {
    /// The stage named `name`, if there is one.
    pub fn stage(&self, name: &str) -> Option<&StageState> {
        self.stages.iter().find(|stage| stage.name == name)
    }
}

/// What a stage had done, and what it waited on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct StageState {
    /// Its name: `walk`, `reading`, `contents`, `conversion`, `finish` or `references`.
    pub name: &'static str,
    /// What it waited on.
    pub waiting: Waiting,
    /// What it had taken from its input: commits of git's walk for the walk, steps of the
    /// walk for the reading, commits for the contents and the conversion, batches for the
    /// finish.
    pub taken: u64,
    /// What it had given to its output: steps, commits, batches, batches made durable,
    /// references done.
    pub given: u64,
    /// What waited in its input queue: what the stage before gave and this one had not
    /// taken; `None` for the walk and the references, whose input is no queue.
    pub queued: Option<u64>,
}

/// The readers of the repository of git, and the jobs given to them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Readers {
    /// The readers.
    pub readers: usize,
    /// Those that no job holds.
    pub idle: usize,
    /// The turns free: a job takes one, then a reader. Fewer than the readers idle means
    /// that turns are held by jobs that have not taken their reader yet.
    pub turns: usize,
    /// The jobs that wait for a turn.
    pub waiting: u64,
    /// The jobs that hold a reader.
    pub reading: u64,
}

impl fmt::Display for Stall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "the import made no progress for {:.1} s:",
            self.still.as_secs_f64()
        )?;
        for stage in &self.stages {
            write!(
                f,
                "  {:<10} {}; took {}, gave {}",
                stage.name, stage.waiting, stage.taken, stage.given
            )?;
            if let Some(queued) = stage.queued {
                write!(f, ", {queued} waiting in its input")?;
            }
            writeln!(f)?;
        }
        let readers = &self.readers;
        writeln!(
            f,
            "  readers: {} in all, {} idle, {} turns free; {} jobs wait for a turn, {} read",
            readers.readers, readers.idle, readers.turns, readers.waiting, readers.reading
        )?;
        match self.batch {
            Some(batch) => write!(f, "  batch {batch} being finished")?,
            None => write!(f, "  no batch being finished")?,
        }
        write!(
            f,
            "; {} changesets put, {} verified; ",
            self.put, self.verified
        )?;
        if self.barrier {
            write!(f, "a barrier asked, not answered")
        } else {
            write!(f, "no barrier pending")
        }
    }
}

/// What an import was doing, nothing having moved for `still`.
fn stall(counts: &Counts, turns: &Turns, still: Duration) -> Stall {
    let load = |count: &AtomicU64| count.load(Ordering::Relaxed);
    let mut stages: Vec<StageState> = Vec::with_capacity(PARTS);
    let mut before: Option<u64> = None;
    for part in Part::ALL {
        let index = at(part);
        let waiting = counts
            .waiting
            .get(index)
            .map_or(Waiting::NotStarted, |code| {
                Waiting::from_code(code.load(Ordering::Relaxed))
            });
        let taken = counts.taken.get(index).map_or(0, load);
        let given = counts.given.get(index).map_or(0, load);
        let queued = if part.fed() {
            before.map(|before| before.saturating_sub(taken))
        } else {
            None
        };
        stages.push(StageState {
            name: part.name(),
            waiting,
            taken,
            given,
            queued,
        });
        before = Some(given);
    }
    let batch = load(&counts.batch);
    Stall {
        still,
        stages,
        readers: turns.state(),
        batch: batch.checked_sub(1),
        put: load(&counts.put),
        verified: load(&counts.verified),
        barrier: load(&counts.barriers_asked) > load(&counts.barriers_answered),
    }
}

/// How often the watchdog looks, as a part of [`Watch::after`].
const LOOKS: u32 = 8;

/// The least time between two looks.
const LEAST_LOOK: Duration = Duration::from_millis(10);

/// Starts the watchdog of an import whose stages tell `counts` and whose readers tell
/// `turns`. It ends once the import has let both go.
pub(super) fn start(watch: Watch, counts: &Arc<Counts>, turns: &Arc<Turns>) {
    let (counts, turns) = (Arc::downgrade(counts), Arc::downgrade(turns));
    tokio::spawn(run(watch, counts, turns));
}

async fn run(watch: Watch, counts: Weak<Counts>, turns: Weak<Turns>) {
    let look = (watch.after / LOOKS).max(LEAST_LOOK);
    let mut last: Option<u64> = None;
    let mut since = Instant::now();
    let mut told = false;
    loop {
        tokio::time::sleep(look).await;
        let (Some(counts), Some(turns)) = (counts.upgrade(), turns.upgrade()) else {
            return;
        };
        let now = counts
            .sum()
            .wrapping_add(turns.ended.load(Ordering::Relaxed));
        if last != Some(now) {
            last = Some(now);
            since = Instant::now();
            told = false;
            continue;
        }
        let still = since.elapsed();
        if !told && still >= watch.after {
            told = true;
            (watch.tell)(&stall(&counts, &turns, still));
        }
    }
}
