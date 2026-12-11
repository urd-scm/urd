//! What a repository's barrier, its gate and its store of objects are doing: for a caller
//! that wants to say why a repository stopped answering. Atomics, written as calls go,
//! read only by [`Local::activity`](crate::Local::activity).

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

/// What the barrier under way does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BarrierDoing {
    /// No barrier runs.
    None,
    /// It waits for the puts that passed the gate to end, to shut it.
    Gate,
    /// It syncs the store of objects, and has the index take their entries.
    Objects,
    /// It commits the metadata store durably.
    Meta,
}

/// What a repository was asked and did: see [`Local::activity`](crate::Local::activity).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Activity {
    /// The puts waiting at the gate, which a barrier or a close shuts.
    pub puts_at_gate: u64,
    /// The puts past the gate, not answered yet.
    pub puts_in: u64,
    /// The barriers asked.
    pub barriers_asked: u64,
    /// The barriers answered.
    pub barriers_answered: u64,
    /// What the barrier under way does.
    pub barrier: BarrierDoing,
    /// The store of objects: its writer and its indexer.
    pub objects: urd_segstore::Activity,
    /// The metadata store: its committer and its reads.
    pub meta: urd_meta::Activity,
}

impl fmt::Display for Activity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} puts at the gate, {} past it; barriers: {} asked, {} answered, the one under \
             way: {:?}; objects: {}; metadata: {}",
            self.puts_at_gate,
            self.puts_in,
            self.barriers_asked,
            self.barriers_answered,
            self.barrier,
            self.objects,
            self.meta
        )
    }
}

/// The counts behind an [`Activity`], shared by the clones of the stores.
#[derive(Debug, Default)]
pub(crate) struct Counts {
    puts_at_gate: AtomicU64,
    puts_in: AtomicU64,
    barriers_asked: AtomicU64,
    barriers_answered: AtomicU64,
    barrier: AtomicU8,
}

impl Counts {
    /// A put comes to the gate: counted there until it passes, then past it until it
    /// answers or is dropped.
    pub(crate) fn put(self: &Arc<Self>) -> Putting {
        self.puts_at_gate.fetch_add(1, Ordering::Relaxed);
        Putting {
            counts: Arc::clone(self),
            passed: false,
        }
    }

    /// A barrier is asked.
    pub(crate) fn barrier_asked(&self) {
        self.barriers_asked.fetch_add(1, Ordering::Relaxed);
        self.barrier(BarrierDoing::Gate);
    }

    /// The barrier under way does `doing`.
    pub(crate) fn barrier(&self, doing: BarrierDoing) {
        let code = match doing {
            BarrierDoing::None => 0,
            BarrierDoing::Gate => 1,
            BarrierDoing::Objects => 2,
            BarrierDoing::Meta => 3,
        };
        self.barrier.store(code, Ordering::Relaxed);
    }

    /// A barrier is answered.
    pub(crate) fn barrier_answered(&self) {
        self.barrier(BarrierDoing::None);
        self.barriers_answered.fetch_add(1, Ordering::Relaxed);
    }

    /// What the counts say, with the store of objects' `objects` and the metadata store's
    /// `meta`.
    pub(crate) fn activity(
        &self,
        objects: urd_segstore::Activity,
        meta: urd_meta::Activity,
    ) -> Activity {
        let load = |count: &AtomicU64| count.load(Ordering::Relaxed);
        let barrier = match self.barrier.load(Ordering::Relaxed) {
            1 => BarrierDoing::Gate,
            2 => BarrierDoing::Objects,
            3 => BarrierDoing::Meta,
            _ => BarrierDoing::None,
        };
        Activity {
            puts_at_gate: load(&self.puts_at_gate),
            puts_in: load(&self.puts_in),
            barriers_asked: load(&self.barriers_asked),
            barriers_answered: load(&self.barriers_answered),
            barrier,
            objects,
            meta,
        }
    }
}

/// A put counted at the gate, then past it, until it is dropped.
pub(crate) struct Putting {
    counts: Arc<Counts>,
    passed: bool,
}

impl Putting {
    /// The put passed the gate.
    pub(crate) fn passed(&mut self) {
        if !self.passed {
            self.passed = true;
            self.counts.puts_at_gate.fetch_sub(1, Ordering::Relaxed);
            self.counts.puts_in.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Putting {
    fn drop(&mut self) {
        // Counts read by a caller who asks, nothing more.
        let count = if self.passed {
            &self.counts.puts_in
        } else {
            &self.counts.puts_at_gate
        };
        count.fetch_sub(1, Ordering::Relaxed);
    }
}
