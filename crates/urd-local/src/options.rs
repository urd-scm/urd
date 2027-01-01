//! The options of a repository, and its deliberate bugs for the tests.

use std::time::Duration;

use urd_meta::{Limits, LocalOptions, MetaBackend};
use urd_segstore::Index;
use urd_store::{MAX_KEY_LEN, MAX_VALUE_LEN};
use urd_types::object::ObjectType;

use crate::{OBJECT_INDEX_PREFIX, RECORD_PREFIX};

/// The level of zstd the store of objects compresses the nodes of trees with, roots and
/// shards: `-1`, the first of zstd's fast levels. Their bytes are mostly ids, which are
/// random: on the trees of a long history, level `-1` makes them as small as level `1`
/// does, and 2% larger than zstd's default level `3`, in half the time of level `3`;
/// faster levels lose more (9% at `-3`). Every other type is compressed at zstd's default
/// level.
pub const TREE_LEVEL: i32 = -1;

/// How many stores of bubbles a repository keeps open at most, unless its options say
/// otherwise ([`Options::with_open_bubbles`]). A store keeps a file open for each segment
/// it reads, one for most bubbles: 256 stores take about 256 files, a quarter of the
/// 1,024 a process may open on many systems unless it raises its own limit.
pub const OPEN_BUBBLES: usize = 256;

/// The options of [`Local::init`](crate::Local::init), [`Local::open`](crate::Local::open)
/// and [`Local::open_reading`](crate::Local::open_reading).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    lock_wait: Duration,
    segment_size: u64,
    defer: bool,
    group: Option<u64>,
    open_bubbles: usize,
    #[cfg(feature = "bugs")]
    pub(crate) bug: Option<Bug>,
}

impl Default for Options {
    /// No wait for the lock, the segment store's default segment size, every call answered
    /// once durable, and at most [`OPEN_BUBBLES`] stores of bubbles open.
    fn default() -> Self {
        Self {
            lock_wait: Duration::ZERO,
            segment_size: urd_segstore::Options::DEFAULT_SEGMENT_SIZE,
            defer: false,
            group: None,
            open_bubbles: OPEN_BUBBLES,
            #[cfg(feature = "bugs")]
            bug: None,
        }
    }
}

impl Options {
    /// How long to wait for the lock when another holds it, in the environment's time, the
    /// lock's turnstile included (one wait for both): it is tried again every
    /// [`LOCK_RETRY`](crate::LOCK_RETRY), the last time when the wait has passed. With no
    /// wait, the default, it is tried once. An opening for reading that finds
    /// the repository to repair waits once more, for the lock alone (see the
    /// [crate documentation](crate#reading-only)).
    #[must_use]
    pub fn with_lock_wait(mut self, wait: Duration) -> Self {
        self.lock_wait = wait;
        self
    }

    /// How long to wait for the lock.
    pub fn lock_wait(&self) -> Duration {
        self.lock_wait
    }

    /// The size of a segment of the store of objects: see
    /// [`urd_segstore::Options::with_segment_size`].
    #[must_use]
    pub fn with_segment_size(mut self, bytes: u64) -> Self {
        self.segment_size = bytes;
        self
    }

    /// The size of a segment.
    pub fn segment_size(&self) -> u64 {
        self.segment_size
    }

    /// Whether a repository opened for writing defers durability to a barrier: its puts,
    /// records and transactions answer once applied, and [`Local::barrier`] or the close
    /// makes them durable, in order (see the [crate documentation](crate#deferring-durability-to-a-barrier)).
    /// Off by default: every call answers once durable. A repository opened for reading
    /// writes nothing, and ignores it.
    ///
    /// Safe only because a repository that writes holds its lock alone, which [`Local`]
    /// always takes: no other process sees what a power cut could still undo.
    ///
    /// [`Local`]: crate::Local
    /// [`Local::barrier`]: crate::Local::barrier
    #[must_use]
    pub fn with_defer(mut self, defer: bool) -> Self {
        self.defer = defer;
        self
    }

    /// Whether a repository opened for writing defers durability to a barrier.
    pub fn defers(&self) -> bool {
        self.defer
    }

    /// Whether a repository opened for writing keeps its metadata as the state of a group of
    /// one voter, whose transactions are agreed on in a log before they apply (see the
    /// [crate documentation](crate#the-metadata-as-a-group)): a repository whose metadata
    /// is not a group yet is converted in place, as the node `node`. A repository that is a
    /// group already opens as one without it, keeping its own node. Off by default.
    #[must_use]
    pub fn with_group(mut self, node: u64) -> Self {
        self.group = Some(node);
        self
    }

    /// The node of a repository converted to a group, if it is asked.
    pub fn group(&self) -> Option<u64> {
        self.group
    }

    /// How many stores of bubbles stay open at most, at least one: past that, opening one
    /// closes those no call took for the longest time, each synced first (see the
    /// [crate documentation](crate#bubbles)). [`OPEN_BUBBLES`] by default.
    #[must_use]
    pub fn with_open_bubbles(mut self, stores: usize) -> Self {
        self.open_bubbles = stores.max(1);
        self
    }

    /// How many stores of bubbles stay open at most.
    pub fn open_bubbles(&self) -> usize {
        self.open_bubbles
    }

    /// Switches on a deliberate bug, for the tests that check that the trial catches it.
    #[cfg(feature = "bugs")]
    #[must_use]
    pub fn with_bug(mut self, bug: Bug) -> Self {
        self.bug = Some(bug);
        self
    }

    /// The options of the store of objects, whose index is kept in `meta`: the nodes of
    /// trees compressed at [`TREE_LEVEL`], the rest at the store's default level.
    pub(crate) fn objects(&self, meta: &impl MetaBackend) -> urd_segstore::Options {
        self.objects_of(meta, OBJECT_INDEX_PREFIX)
    }

    /// The options of a store of objects whose index is kept in `meta` under `prefix`: the
    /// public store's, or a region's.
    pub(crate) fn objects_of(
        &self,
        meta: &impl MetaBackend,
        prefix: &[u8],
    ) -> urd_segstore::Options {
        let index = Index::new(meta.clone(), prefix);
        let options = urd_segstore::Options::default()
            .with_segment_size(self.segment_size)
            .with_index(index)
            .with_compression_of(ObjectType::Tree, Some(TREE_LEVEL))
            .with_compression_of(ObjectType::TreeShard, Some(TREE_LEVEL));
        #[cfg(feature = "bugs")]
        if planted!(self, ObjectBeforeSync) {
            return options.with_bug(urd_segstore::Bug::AnswerBeforeSync);
        }
        options
    }

    /// The options of the metadata store: keys long enough for the prefix of the records and
    /// the longest record key, values as long as the longest record value. Never less than
    /// the store's own defaults.
    pub(crate) fn meta() -> LocalOptions {
        let limits = Limits::default();
        LocalOptions {
            limits: Limits {
                max_key_len: limits.max_key_len.max(RECORD_PREFIX.len() + MAX_KEY_LEN),
                max_value_len: limits.max_value_len.max(MAX_VALUE_LEN),
                ..limits
            },
            ..LocalOptions::default()
        }
    }
}

/// A deliberate bug, for the tests that check that the trial catches it (feature `bugs`,
/// for tests only).
#[cfg(feature = "bugs")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bug {
    /// A record is answered before the transaction that sets it is durable: the metadata
    /// store's own deliberate bug.
    RecordBeforeDurable,
    /// An object is answered before its segment is synced: the segment store's own
    /// deliberate bug.
    ObjectBeforeSync,
    /// [`Local::open`](crate::Local::open) opens the stores before it takes the lock.
    StoresBeforeLock,
    /// [`Local::open_reading`](crate::Local::open_reading) does not repair what a crash
    /// left, and fails where it must answer.
    ReadingWithoutRepair,
    /// In a repository that defers durability, a barrier commits the metadata durably
    /// before it syncs the objects.
    MetaBeforeObjects,
    /// In a repository that defers durability, the metadata store commits every group
    /// durably all the same, before any barrier: its own deliberate bug.
    DurableMidSession,
    /// In a repository that defers durability, a put does not wait for a barrier under way.
    PutsPassBarrier,
}
