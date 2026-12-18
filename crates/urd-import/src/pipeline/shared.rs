//! What the stages of an import share: the report they fill, what each part holds, how far
//! the map is written, what is told of the progress, and what each stage tells the watchdog.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

use super::report::{NotVerifiable, NotVerified, Report, Stages};
use super::watch::{Counts, Part, Waiting};
use super::{OnProgress, Progress};

/// What a batch adds to the report once its changesets and its map are durable.
#[derive(Debug, Default)]
pub(super) struct Settled {
    /// Its commits imported.
    pub(super) imported: u64,
    /// Those of them verified.
    pub(super) verified: u64,
    /// Those that could not be verified.
    pub(super) not_verifiable: Vec<NotVerifiable>,
    /// Those that did not verify, with the configuration that keeps going.
    pub(super) not_verified: Vec<NotVerified>,
}

/// A part of the import whose holding is counted: see [`Held`](super::Held).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Gauge {
    Commits,
    Blobs,
    Queued,
    Changes,
    BlobBytes,
    BatchBytes,
}

/// What the stages share.
#[derive(Debug)]
pub(super) struct Shared {
    report: Mutex<Report>,
    /// What each gauge holds now, in the order of [`Gauge`].
    now: Mutex<[u64; 6]>,
    /// The batches whose map is written: every commit of a batch below this is mapped.
    mapped: AtomicU64,
    /// The last batch, whose map the barrier after the references makes durable.
    last: Mutex<Option<Settled>>,
    /// What is told of the progress, and whether the walk has ended. Held while a progress
    /// is told, and while what it tells changes, so that each progress told holds every
    /// count told before it.
    telling: Mutex<bool>,
    progress: Option<OnProgress>,
    /// When the import started.
    start: Instant,
    /// What the stages tell the watchdog.
    pub(super) counts: Arc<Counts>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    pub(super) fn new(
        readers: usize,
        batch: usize,
        start: Instant,
        progress: Option<OnProgress>,
    ) -> Self {
        Self {
            report: Mutex::new(Report {
                readers,
                batch,
                ..Report::default()
            }),
            now: Mutex::new([0; 6]),
            mapped: AtomicU64::new(0),
            last: Mutex::new(None),
            telling: Mutex::new(false),
            progress,
            start,
            counts: Arc::new(Counts::default()),
        }
    }

    /// Says the walk has ended, and tells it.
    pub(super) fn walk_ended(&self) {
        let mut walked_all = lock(&self.telling);
        *walked_all = true;
        self.tell(*walked_all);
    }

    /// Counts a batch whose changesets and map are durable, what it imported and what its
    /// verification found, and tells it.
    pub(super) fn batch_durable(&self, settled: Settled) {
        let walked_all = lock(&self.telling);
        {
            let mut report = lock(&self.report);
            report.commits.imported += settled.imported;
            report.commits.verified += settled.verified;
            report.not_verifiable.extend(settled.not_verifiable);
            report.not_verified.extend(settled.not_verified);
            report.batches += 1;
        }
        self.tell(*walked_all);
    }

    /// Keeps the last batch, whose map the barrier after the references makes durable, to
    /// count once it has returned ([`Shared::end_durable`]).
    pub(super) fn durable_at_the_end(&self, settled: Settled) {
        *lock(&self.last) = Some(settled);
    }

    /// Counts the last batch, if one is kept, and tells it: the barrier after the
    /// references has made its map durable.
    pub(super) fn end_durable(&self) {
        let last = lock(&self.last).take();
        if let Some(settled) = last {
            self.batch_durable(settled);
        }
    }

    /// Tells the progress as the report holds it, if anything is told; under `telling`.
    fn tell(&self, walked_all: bool) {
        let Some(progress) = &self.progress else {
            return;
        };
        let (commits, batches) = {
            let report = lock(&self.report);
            (report.commits, report.batches)
        };
        progress.tell(&Progress {
            commits,
            walked_all,
            batches,
            elapsed: self.elapsed(),
        });
    }

    /// The time since the import started.
    fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    /// Awaits `future` as the part `part` of the import, which meanwhile waits on `on`, as
    /// the watchdog tells; then it works again.
    pub(super) async fn waiting<T>(
        &self,
        part: Part,
        on: Waiting,
        future: impl Future<Output = T>,
    ) -> T {
        self.counts.set(part, on);
        let out = future.await;
        self.counts.set(part, Waiting::Working);
        out
    }

    /// Changes the report.
    pub(super) fn report_with(&self, change: impl FnOnce(&mut Report)) {
        change(&mut lock(&self.report));
    }

    /// Changes the stages of the report.
    pub(super) fn stages(&self, change: impl FnOnce(&mut Stages)) {
        change(&mut lock(&self.report).stages);
    }

    /// The report as it is.
    pub(super) fn report(&self) -> Report {
        lock(&self.report).clone()
    }

    /// Adds `n` to what `gauge` holds.
    pub(super) fn hold(&self, gauge: Gauge, n: u64) {
        let now = {
            let mut now = lock(&self.now);
            let at = &mut now[gauge as usize];
            *at = at.saturating_add(n);
            *at
        };
        self.peak(gauge, now);
    }

    /// Takes `n` from what `gauge` holds.
    pub(super) fn release(&self, gauge: Gauge, n: u64) {
        let mut now = lock(&self.now);
        let at = &mut now[gauge as usize];
        *at = at.saturating_sub(n);
    }

    /// Sets what `gauge` holds to `n`.
    pub(super) fn set(&self, gauge: Gauge, n: u64) {
        lock(&self.now)[gauge as usize] = n;
        self.peak(gauge, n);
    }

    /// The bytes of trees kept, at the end: their cache only grows to its limit.
    pub(super) fn held_trees(&self, bytes: usize) {
        let mut report = lock(&self.report);
        report.held.trees = report.held.trees.max(bytes as u64);
    }

    fn peak(&self, gauge: Gauge, n: u64) {
        let mut report = lock(&self.report);
        let held = &mut report.held;
        let peak = match gauge {
            Gauge::Commits => &mut held.commits,
            Gauge::Blobs => &mut held.blobs,
            Gauge::Queued => &mut held.queued,
            Gauge::Changes => &mut held.changes,
            Gauge::BlobBytes => &mut held.blob_bytes,
            Gauge::BatchBytes => &mut held.batch_bytes,
        };
        *peak = (*peak).max(n);
    }

    /// The batches whose map is written.
    pub(super) fn mapped(&self) -> u64 {
        self.mapped.load(Ordering::Acquire)
    }

    /// Says the map of every batch below `batches` is written.
    pub(super) fn set_mapped(&self, batches: u64) {
        self.mapped.store(batches, Ordering::Release);
    }
}
