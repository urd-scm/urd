//! What the stages of an import of a stream share: the report they fill, what each part
//! holds, how far the changesets are put and the map written, and what is told of the
//! progress.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use tokio::sync::Notify;
use tokio::time::Instant;

use super::{OnStreamProgress, StreamProgress, StreamReport, StreamStages};

/// What a batch adds to the report once its changesets and its map are durable.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Settled {
    /// Its commits put.
    pub(super) imported: u64,
    /// Its commits whose original ids were mapped already: not put again.
    pub(super) skipped: u64,
    /// Its commits with an original id, mapped now or before.
    pub(super) mapped: u64,
}

/// A part of the import whose holding is counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Gauge {
    ContentBytes,
    BatchBytes,
}

/// What the stages share.
#[derive(Debug)]
pub(super) struct Shared {
    report: Mutex<StreamReport>,
    /// What each gauge holds now, in the order of [`Gauge`].
    now: Mutex<[u64; 2]>,
    /// The batches whose changesets are all put: every changeset of a batch below it is
    /// known to the repository, and its tree can be read there.
    put: AtomicU64,
    /// Told each time `put` grows.
    put_grew: Notify,
    /// The batches whose map is written.
    mapped: AtomicU64,
    /// The last batch, whose map the barrier after the references makes durable.
    last: Mutex<Option<Settled>>,
    /// The bytes of the stream read.
    read: AtomicU64,
    progress: Option<OnStreamProgress>,
    start: Instant,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    pub(super) fn new(batch: usize, start: Instant, progress: Option<OnStreamProgress>) -> Self {
        Self {
            report: Mutex::new(StreamReport {
                batch,
                ..StreamReport::default()
            }),
            now: Mutex::new([0; 2]),
            put: AtomicU64::new(0),
            put_grew: Notify::new(),
            mapped: AtomicU64::new(0),
            last: Mutex::new(None),
            read: AtomicU64::new(0),
            progress,
            start,
        }
    }

    /// Changes the report.
    pub(super) fn report_with(&self, change: impl FnOnce(&mut StreamReport)) {
        change(&mut lock(&self.report));
    }

    /// Changes the stages of the report.
    pub(super) fn stages(&self, change: impl FnOnce(&mut StreamStages)) {
        change(&mut lock(&self.report).stages);
    }

    /// The report as it is.
    pub(super) fn report(&self) -> StreamReport {
        lock(&self.report).clone()
    }

    /// Counts `bytes` more of the stream read.
    pub(super) fn read(&self, bytes: u64) {
        self.read.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Adds `n` to what `gauge` holds.
    pub(super) fn hold(&self, gauge: Gauge, n: u64) {
        let now = {
            let mut now = lock(&self.now);
            let at = &mut now[gauge as usize];
            *at = at.saturating_add(n);
            *at
        };
        let mut report = lock(&self.report);
        let peak = match gauge {
            Gauge::ContentBytes => &mut report.held.content_bytes,
            Gauge::BatchBytes => &mut report.held.batch_bytes,
        };
        *peak = (*peak).max(now);
    }

    /// Takes `n` from what `gauge` holds.
    pub(super) fn release(&self, gauge: Gauge, n: u64) {
        let mut now = lock(&self.now);
        let at = &mut now[gauge as usize];
        *at = at.saturating_sub(n);
    }

    /// Says every changeset of the batches below `batches` is put.
    pub(super) fn set_put(&self, batches: u64) {
        self.put.store(batches, Ordering::Release);
        self.put_grew.notify_waiters();
    }

    /// The batches whose changesets are all put.
    pub(super) fn put(&self) -> u64 {
        self.put.load(Ordering::Acquire)
    }

    /// Returns once every changeset of the batches below `batches` is put.
    pub(super) async fn wait_put(&self, batches: u64) {
        loop {
            let grew = self.put_grew.notified();
            tokio::pin!(grew);
            // Registered before the look, so that a growth between the two is not missed.
            grew.as_mut().enable();
            if self.put.load(Ordering::Acquire) >= batches {
                return;
            }
            grew.await;
        }
    }

    /// The batches whose map is written.
    pub(super) fn mapped(&self) -> u64 {
        self.mapped.load(Ordering::Acquire)
    }

    /// Says the map of every batch below `batches` is written.
    pub(super) fn set_mapped(&self, batches: u64) {
        self.mapped.store(batches, Ordering::Release);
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

    /// Counts a batch whose changesets and map are durable, and tells it.
    pub(super) fn batch_durable(&self, settled: Settled) {
        let (commits, batches) = {
            let mut report = lock(&self.report);
            report.commits.imported += settled.imported;
            report.commits.skipped += settled.skipped;
            report.commits.mapped += settled.mapped;
            report.batches += 1;
            (report.commits, report.batches)
        };
        if let Some(progress) = &self.progress {
            progress.tell(&StreamProgress {
                commits,
                batches,
                read: self.read.load(Ordering::Relaxed),
                elapsed: self.start.elapsed(),
            });
        }
    }
}
