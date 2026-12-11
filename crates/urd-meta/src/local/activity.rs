//! What the committer of a store on disk and its readers are doing: for a caller that wants
//! to say why a store stopped answering, counts of the transactions, barriers and reads
//! asked and answered, the revision known settled, and what the committer waits on. Atomics,
//! written as calls go, read only by [`LocalMeta::activity`](super::LocalMeta::activity).

use std::fmt;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

/// What the committer does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommitterDoing {
    /// It waits for a transaction, a barrier or a close.
    Idle,
    /// It waits for the database, which a close takes alone.
    Database,
    /// It applies a group and commits it, on a blocking thread.
    Applying,
    /// It stopped, or the store has none: open for reading only.
    Stopped,
}

/// What a store on disk was asked and did: see
/// [`LocalMeta::activity`](super::LocalMeta::activity).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Activity {
    /// The transactions given to the committer.
    pub txns_submitted: u64,
    /// The transactions the committer answered.
    pub txns_answered: u64,
    /// The groups the committer applied.
    pub groups: u64,
    /// The barriers asked.
    pub barriers_asked: u64,
    /// The barriers answered.
    pub barriers_answered: u64,
    /// What the committer does.
    pub committer: CommitterDoing,
    /// The reads started.
    pub reads_started: u64,
    /// The reads answered, or failed.
    pub reads_answered: u64,
    /// The last revision known settled: its commit returned.
    pub settled: u64,
}

impl fmt::Display for Activity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "committer {:?}: {} transactions submitted, {} answered, {} groups; barriers: {} \
             asked, {} answered; reads: {} started, {} answered; revision {} settled",
            self.committer,
            self.txns_submitted,
            self.txns_answered,
            self.groups,
            self.barriers_asked,
            self.barriers_answered,
            self.reads_started,
            self.reads_answered,
            self.settled
        )
    }
}

/// The counts behind an [`Activity`].
#[derive(Debug)]
pub(super) struct Counts {
    pub(super) txns_submitted: AtomicU64,
    pub(super) txns_answered: AtomicU64,
    pub(super) groups: AtomicU64,
    pub(super) barriers_asked: AtomicU64,
    pub(super) barriers_answered: AtomicU64,
    pub(super) reads_started: AtomicU64,
    pub(super) reads_answered: AtomicU64,
    committer: AtomicU8,
}

impl Counts {
    /// The counts of a store whose committer, if it has one, is `committer`.
    pub(super) fn new(committer: CommitterDoing) -> Self {
        let counts = Self {
            txns_submitted: AtomicU64::new(0),
            txns_answered: AtomicU64::new(0),
            groups: AtomicU64::new(0),
            barriers_asked: AtomicU64::new(0),
            barriers_answered: AtomicU64::new(0),
            reads_started: AtomicU64::new(0),
            reads_answered: AtomicU64::new(0),
            committer: AtomicU8::new(0),
        };
        counts.committer(committer);
        counts
    }

    /// Adds `n` to `count`.
    pub(super) fn add(count: &AtomicU64, n: u64) {
        count.fetch_add(n, Ordering::Relaxed);
    }

    /// Says what the committer does.
    pub(super) fn committer(&self, doing: CommitterDoing) {
        let code = match doing {
            CommitterDoing::Idle => 0,
            CommitterDoing::Database => 1,
            CommitterDoing::Applying => 2,
            CommitterDoing::Stopped => 3,
        };
        self.committer.store(code, Ordering::Relaxed);
    }

    /// What the counts say, `settled` being the revision known settled.
    pub(super) fn activity(&self, settled: u64) -> Activity {
        let load = |count: &AtomicU64| count.load(Ordering::Relaxed);
        let committer = match self.committer.load(Ordering::Relaxed) {
            0 => CommitterDoing::Idle,
            1 => CommitterDoing::Database,
            2 => CommitterDoing::Applying,
            _ => CommitterDoing::Stopped,
        };
        Activity {
            txns_submitted: load(&self.txns_submitted),
            txns_answered: load(&self.txns_answered),
            groups: load(&self.groups),
            barriers_asked: load(&self.barriers_asked),
            barriers_answered: load(&self.barriers_answered),
            committer,
            reads_started: load(&self.reads_started),
            reads_answered: load(&self.reads_answered),
            settled,
        }
    }
}
