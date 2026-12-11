//! What the writer and the indexer are doing: for a caller that wants to say why a store
//! stopped answering, counts of what was asked of them and answered, and what each one
//! waits on. Atomics, written as they go, read only by [`SegStore::activity`]: a few
//! uncontended writes per put.
//!
//! [`SegStore::activity`]: crate::SegStore::activity

use std::fmt;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

/// What the writer does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WriterDoing {
    /// It waits for a put, a sync or a close.
    Idle,
    /// It writes a group of frames, or starts a segment.
    Writing,
    /// It syncs a segment or the directory.
    Syncing,
    /// It stopped: closed, gone with every handle, or stopped by the disk.
    Stopped,
}

/// What the indexer does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum IndexerDoing {
    /// It waits to be asked to write.
    Idle,
    /// It writes entries to the index's store.
    Writing,
    /// It stopped, or the store has no index.
    Stopped,
}

/// What a store's writer and indexer were asked and did, and what each one waits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Activity {
    /// The puts given to the writer.
    pub puts_sent: u64,
    /// The puts given to the writer and answered.
    pub puts_answered: u64,
    /// The syncs asked.
    pub syncs_asked: u64,
    /// The syncs answered, their entries written.
    pub syncs_answered: u64,
    /// What the writer does.
    pub writer: WriterDoing,
    /// The times the indexer was asked to write.
    pub flushes_asked: u64,
    /// The writes the indexer made, each for all that was asked before it.
    pub flushes_done: u64,
    /// What the indexer does.
    pub indexer: IndexerDoing,
    /// The frames and ends of segments that wait for the index.
    pub waiting_for_index: u64,
}

impl fmt::Display for Activity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "writer {:?}: {} puts sent, {} answered, {} syncs asked, {} answered; \
             indexer {:?}: asked {} times, wrote {} times, {} waiting for it",
            self.writer,
            self.puts_sent,
            self.puts_answered,
            self.syncs_asked,
            self.syncs_answered,
            self.indexer,
            self.flushes_asked,
            self.flushes_done,
            self.waiting_for_index
        )
    }
}

/// The counts behind an [`Activity`].
#[derive(Debug)]
pub(crate) struct Counts {
    pub(crate) puts_sent: AtomicU64,
    pub(crate) puts_answered: AtomicU64,
    pub(crate) syncs_asked: AtomicU64,
    pub(crate) syncs_answered: AtomicU64,
    pub(crate) flushes_asked: AtomicU64,
    pub(crate) flushes_done: AtomicU64,
    writer: AtomicU8,
    indexer: AtomicU8,
}

impl Counts {
    /// The counts of a store whose writer and indexer have not started.
    pub(crate) fn new() -> Self {
        Self {
            puts_sent: AtomicU64::new(0),
            puts_answered: AtomicU64::new(0),
            syncs_asked: AtomicU64::new(0),
            syncs_answered: AtomicU64::new(0),
            flushes_asked: AtomicU64::new(0),
            flushes_done: AtomicU64::new(0),
            writer: AtomicU8::new(WRITER_STOPPED),
            indexer: AtomicU8::new(INDEXER_STOPPED),
        }
    }

    /// Counts one more of `count`.
    pub(crate) fn add(count: &AtomicU64) {
        count.fetch_add(1, Ordering::Relaxed);
    }

    /// Says what the writer does.
    pub(crate) fn writer(&self, doing: WriterDoing) {
        let code = match doing {
            WriterDoing::Idle => WRITER_IDLE,
            WriterDoing::Writing => WRITER_WRITING,
            WriterDoing::Syncing => WRITER_SYNCING,
            WriterDoing::Stopped => WRITER_STOPPED,
        };
        self.writer.store(code, Ordering::Relaxed);
    }

    /// Says what the indexer does.
    pub(crate) fn indexer(&self, doing: IndexerDoing) {
        let code = match doing {
            IndexerDoing::Idle => INDEXER_IDLE,
            IndexerDoing::Writing => INDEXER_WRITING,
            IndexerDoing::Stopped => INDEXER_STOPPED,
        };
        self.indexer.store(code, Ordering::Relaxed);
    }

    /// What the counts say, with `waiting_for_index` frames and ends waiting for the index.
    pub(crate) fn activity(&self, waiting_for_index: u64) -> Activity {
        let load = |count: &AtomicU64| count.load(Ordering::Relaxed);
        let writer = match self.writer.load(Ordering::Relaxed) {
            WRITER_IDLE => WriterDoing::Idle,
            WRITER_WRITING => WriterDoing::Writing,
            WRITER_SYNCING => WriterDoing::Syncing,
            _ => WriterDoing::Stopped,
        };
        let indexer = match self.indexer.load(Ordering::Relaxed) {
            INDEXER_IDLE => IndexerDoing::Idle,
            INDEXER_WRITING => IndexerDoing::Writing,
            _ => IndexerDoing::Stopped,
        };
        Activity {
            puts_sent: load(&self.puts_sent),
            puts_answered: load(&self.puts_answered),
            syncs_asked: load(&self.syncs_asked),
            syncs_answered: load(&self.syncs_answered),
            writer,
            flushes_asked: load(&self.flushes_asked),
            flushes_done: load(&self.flushes_done),
            indexer,
            waiting_for_index,
        }
    }
}

const WRITER_IDLE: u8 = 0;
const WRITER_WRITING: u8 = 1;
const WRITER_SYNCING: u8 = 2;
const WRITER_STOPPED: u8 = 3;
const INDEXER_IDLE: u8 = 0;
const INDEXER_WRITING: u8 = 1;
const INDEXER_STOPPED: u8 = 2;
