//! Blocking work in flight, and where a crash cuts it.
//!
//! The simulation runs blocking work inline, all at once, then sleeps for the disk time of
//! its operations (see [`Env::blocking`](crate::Env::blocking)): other tasks see all of it
//! at once. On the disk, though, the operations of a work happen one after the other, each
//! taking its latency. So a crash during the sleep cuts the work where its time had got to:
//!
//! - An operation whose time had fully passed was issued. If it is a sync, it had
//!   returned: what it covers is durable, as if the work had ended.
//! - The others were never issued: nothing of them survives (the disk drops them, see
//!   `Disk::crash`), and a sync among them does nothing.
//! - An operation that a sync made durable before the crash (a sync of another work, or
//!   one outside blocking work) was issued, and so was everything before it in its work.
//!
//! Each work sleeping at the crash is cut at its own point. The end of a process without a
//! crash (a restart, or its software returning) leaves the machine running: the work in
//! flight had issued all its operations, and its syncs hold.

use std::fmt::Write as _;
use std::ops::RangeInclusive;
use std::time::Duration;

use super::disk::{Disk, SyncPoint};

/// An operation of a blocking work.
struct Op {
    /// Its number on the disk: see `Disk::begin`.
    number: u64,
    /// When it was done, from the start of the work: the sum of the latencies of the
    /// operations up to it, itself included.
    done: Duration,
    /// The sync it made, if it is a sync that succeeded.
    sync: Option<SyncPoint>,
}

/// A blocking work: its operations, in order.
pub(crate) struct Work {
    /// Its number, for the trace.
    id: u64,
    /// When it started, in simulated time.
    started: Duration,
    ops: Vec<Op>,
    /// How many of its operations were issued for sure: up to the last one that a sync
    /// made durable.
    issued: usize,
}

impl Work {
    /// Its disk time so far.
    fn time(&self) -> Duration {
        self.ops.last().map_or(Duration::ZERO, |op| op.done)
    }

    /// The syncs it made, in order.
    fn syncs(&self) -> impl Iterator<Item = SyncPoint> + '_ {
        self.ops.iter().filter_map(|op| op.sync)
    }

    /// Notes that the operations numbered `made`, in increasing order, are durable now:
    /// those of this work were issued, and so was everything before them.
    fn made_durable(&mut self, made: &[u64]) {
        let last = self
            .ops
            .iter()
            .rposition(|op| made.binary_search(&op.number).is_ok());
        if let Some(last) = last {
            self.issued = self.issued.max(last + 1);
        }
    }
}

/// The blocking works of one host: the one that runs, inline, and those that sleep their
/// disk time.
#[derive(Default)]
pub(crate) struct Works {
    /// The number of the last work begun.
    last_id: u64,
    running: Option<Work>,
    /// Oldest first.
    sleeping: Vec<Work>,
}

impl Works {
    /// Begins a work, at the simulated time `now`.
    pub(crate) fn begin(&mut self, now: Duration) {
        self.last_id += 1;
        self.running = Some(Work {
            id: self.last_id,
            started: now,
            ops: Vec::new(),
            issued: 0,
        });
    }

    /// Whether a work runs: then operations take time, and syncs wait for their time.
    pub(crate) fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// Notes an operation of the running work: the disk's operation `number`, which took
    /// `latency`, and made the sync `sync` if it is one.
    pub(crate) fn record(&mut self, number: u64, latency: Duration, sync: Option<SyncPoint>) {
        if let Some(work) = &mut self.running {
            let done = work.time() + latency;
            work.ops.push(Op { number, done, sync });
        }
    }

    /// Ends the run of the running work, which sleeps from now. Returns its number, and the
    /// disk time to sleep.
    pub(crate) fn sleep(&mut self) -> Option<(u64, Duration)> {
        let work = self.running.take()?;
        let slept = (work.id, work.time());
        self.sleeping.push(work);
        Some(slept)
    }

    /// The work `id` slept its time and returns: its syncs take effect.
    pub(crate) fn wake(&mut self, id: u64, disk: &mut Disk) {
        if let Some(at) = self.sleeping.iter().position(|work| work.id == id) {
            let work = self.sleeping.remove(at);
            for point in work.syncs() {
                self.commit(disk, point);
            }
        }
    }

    /// Ends the running work at once, if one runs, as when it panics: what it did is done,
    /// and its syncs hold.
    pub(crate) fn abandon(&mut self, disk: &mut Disk) {
        if let Some(work) = self.running.take() {
            for point in work.syncs() {
                self.commit(disk, point);
            }
        }
    }

    /// Makes `point` durable now, and notes what it made durable in the works that sleep.
    pub(crate) fn commit(&mut self, disk: &mut Disk, point: SyncPoint) {
        let made = disk.commit(point);
        for work in &mut self.sleeping {
            work.made_durable(&made);
        }
    }

    /// Ends the works of a process that stopped, its machine still running: they had
    /// issued all their operations, and their syncs hold.
    pub(crate) fn finish_all(&mut self, disk: &mut Disk) {
        for work in self.take() {
            for point in work.syncs() {
                disk.commit(point);
            }
        }
    }

    /// Takes the works in flight, oldest first, for a crash to cut them.
    pub(crate) fn take(&mut self) -> Vec<Work> {
        let mut works = std::mem::take(&mut self.sleeping);
        works.extend(self.running.take());
        works
    }
}

/// Cuts the works in flight `works`, oldest first, at a crash at the simulated time `now`:
/// makes durable what the syncs that had returned cover, and returns the numbers of the
/// operations that were never issued, and where each work was cut, for the trace.
pub(crate) fn cut(
    mut works: Vec<Work>,
    now: Duration,
    disk: &mut Disk,
) -> (Vec<RangeInclusive<u64>>, Vec<String>) {
    let mut never_issued = Vec::new();
    let mut report = Vec::new();
    // The latest first: a sync that had returned may make durable an operation of an
    // earlier work, which was then issued, with everything before it in that work. A sync
    // only covers what was made before it, so never a later work.
    while let Some(work) = works.pop() {
        let by_time = work
            .ops
            .iter()
            .take_while(|op| work.started + op.done <= now)
            .count();
        let issued = by_time.max(work.issued);
        for point in work.ops[..issued].iter().filter_map(|op| op.sync) {
            let made = disk.commit(point);
            for earlier in &mut works {
                earlier.made_durable(&made);
            }
        }
        if let (Some(first), Some(last)) = (work.ops.get(issued), work.ops.last()) {
            never_issued.push(first.number..=last.number);
        }
        let mut line = format!(
            "blocking work {}: {issued}/{} operations issued",
            work.id,
            work.ops.len()
        );
        if issued > by_time {
            let _ = write!(
                line,
                " ({by_time} by time, the rest as a sync made one durable)"
            );
        }
        report.push(line);
    }
    report.reverse();
    (never_issued, report)
}
