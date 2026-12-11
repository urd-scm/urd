//! What readers, the writer and the indexer share: the objects found in memory, the mark
//! up to which the index is trusted, and the frames waiting for their entries.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use urd_env::{Env, FileOf};
use urd_types::Hash;

use crate::index::Index;
use crate::{Options, StoreError};

/// The most locations of the index kept in memory: about 4 MiB.
pub(crate) const LOOKED_UP: usize = 1 << 16;

/// Where the frame of an object is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Location {
    /// The number of its segment.
    pub(crate) segment: u64,
    /// The offset of the frame in the segment.
    pub(crate) offset: u64,
    /// The length of the whole frame.
    pub(crate) len: u64,
}

impl Location {
    /// Where the frame ends.
    pub(crate) fn end(&self) -> u64 {
        self.offset.saturating_add(self.len)
    }

    /// Whether the frame lies wholly before `mark`.
    pub(crate) fn before(&self, mark: Mark) -> bool {
        self.segment < mark.segment || (self.segment == mark.segment && self.end() <= mark.offset)
    }
}

/// A place in the segments: everything before it, in the order of segments and offsets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Mark {
    pub(crate) segment: u64,
    pub(crate) offset: u64,
}

impl Mark {
    /// Before every segment: nothing.
    pub(crate) const NONE: Self = Self {
        segment: 0,
        offset: 0,
    };
}

/// A frame, or the end of a segment, waiting to be written to the index, in the order of
/// the segments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Item {
    /// A frame that verified, durable.
    Frame {
        id: Hash,
        at: Location,
        /// Whether this version can't read it.
        foreign: bool,
        /// Whether its entry is to be written: the first copy of an object, or the first
        /// foreign frame of an id with no other copy.
        entry: bool,
        /// Whether the index is known not to hold the id before the mark: else the indexer
        /// looks first, so that the first copy wins.
        checked: bool,
        /// Whether the index's count of objects holds the id already: its copy before the
        /// mark failed its checks, and this one replaces it.
        counted: bool,
    },
    /// A segment that takes no more frames, and its length.
    End { segment: u64, len: u64 },
}

/// What the writer of a frame knows of its id in the index, before the mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Prior {
    /// Nothing: the indexer looks before it writes the entry.
    Unknown,
    /// The index does not hold the id.
    Absent,
    /// The index holds a copy that failed its checks, which this frame replaces: the
    /// index's count of objects holds the id already.
    Replaced,
}

/// What the indexer is sent.
pub(crate) enum Flush {
    /// Write the entries waiting.
    Now,
    /// Write the entries waiting, and say so once they are written (or the index failed).
    Tell(tokio::sync::oneshot::Sender<()>),
    /// Write the entries waiting, then stop, and say so.
    Close(tokio::sync::oneshot::Sender<()>),
}

/// What the store knows, in memory.
pub(crate) struct State<E: Env> {
    /// The frames found in memory: past the index's mark when the store opened (every frame
    /// without an index, or when it is rebuilt), and those this session wrote. Only frames
    /// that verified, at recovery or because the store wrote and synced them, are here.
    pub(crate) objects: BTreeMap<Hash, Location>,
    /// Ids held only in frames this version can't read, among those found in memory.
    pub(crate) foreign: BTreeSet<Hash>,
    /// The index's entries before this mark are trusted: its mark when the store opened.
    /// Every later frame is in memory.
    pub(crate) trusted: Mark,
    /// The objects the index held before `trusted`.
    pub(crate) indexed: u64,
    /// The objects counted both in `indexed` and in `objects`: copies found in memory of
    /// objects the index holds before `trusted`, once known.
    pub(crate) overlap: u64,
    /// The locations the index gave, before `trusted`, during this session: they hold
    /// until the store opens again, so that an object is looked up in the index once. At
    /// most [`LOOKED_UP`]; emptied when full.
    pub(crate) looked_up: BTreeMap<Hash, Location>,
    /// The frames waiting for their entries, in order, if the store writes an index.
    pub(crate) pending: VecDeque<Item>,
    /// The bytes of the frames in `pending`.
    pub(crate) pending_bytes: u64,
    /// The open file of every segment, by number.
    pub(crate) segments: BTreeMap<u64, Arc<FileOf<E>>>,
    /// The bytes of all segments.
    pub(crate) bytes: u64,
    /// Why the store stopped, once it has: see [`StoreError::Poisoned`].
    pub(crate) poison: Option<Arc<StoreError>>,
    /// Whether the store was closed: see [`StoreError::Closed`].
    pub(crate) closed: bool,
}

impl<E: Env> State<E> {
    pub(crate) fn new() -> Self {
        Self {
            objects: BTreeMap::new(),
            foreign: BTreeSet::new(),
            trusted: Mark::NONE,
            indexed: 0,
            overlap: 0,
            looked_up: BTreeMap::new(),
            pending: VecDeque::new(),
            pending_bytes: 0,
            segments: BTreeMap::new(),
            bytes: 0,
            poison: None,
            closed: false,
        }
    }

    /// Takes in the frame of `id` at `at`, durable, foreign if `foreign`: in memory, the
    /// first copy wins; if `pending`, it waits for the index, as `prior` says of the index.
    /// Says whether it is the first copy of a readable object in memory.
    pub(crate) fn found(
        &mut self,
        id: Hash,
        at: Location,
        foreign: bool,
        pending: bool,
        prior: Prior,
    ) -> bool {
        let item = self.take_in(id, at, foreign, prior);
        if pending {
            self.wait_for_index(item);
        }
        matches!(
            item,
            Item::Frame {
                entry: true,
                foreign: false,
                ..
            }
        )
    }

    /// Takes in the frame of `id` at `at`, foreign if `foreign`, in memory: the first copy
    /// wins, and a get finds it from now on. Returns what waits for the index once the frame
    /// is durable, as `prior` says of the index.
    pub(crate) fn take_in(&mut self, id: Hash, at: Location, foreign: bool, prior: Prior) -> Item {
        let checked = prior != Prior::Unknown;
        let counted = prior == Prior::Replaced;
        let entry = if foreign {
            !self.objects.contains_key(&id) && self.foreign.insert(id)
        } else {
            match self.objects.entry(id) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(at);
                    true
                }
                std::collections::btree_map::Entry::Occupied(_) => false,
            }
        };
        if entry && !foreign && counted {
            self.overlap += 1;
        }
        Item::Frame {
            id,
            at,
            foreign,
            entry,
            checked,
            counted,
        }
    }

    /// Queues `item`, of a durable frame or the end of a segment, for the index.
    pub(crate) fn wait_for_index(&mut self, item: Item) {
        if let Item::Frame { at, .. } = item {
            self.pending_bytes += at.len;
        }
        self.pending.push_back(item);
    }

    /// The objects the store holds: those the index held before `trusted`, and those found
    /// in memory, each once.
    pub(crate) fn object_count(&self) -> u64 {
        (self.indexed + self.objects.len() as u64).saturating_sub(self.overlap)
    }

    /// The error of a call made once the store has stopped, if it has: closed, or poisoned.
    pub(crate) fn stopped(&self) -> Option<StoreError> {
        if self.closed {
            return Some(StoreError::Closed);
        }
        self.poison.clone().map(StoreError::Poisoned)
    }
}

/// What every handle of a store, its writer and its indexer share.
pub(crate) struct Shared<E: Env> {
    pub(crate) env: E,
    pub(crate) dir: PathBuf,
    pub(crate) options: Options,
    /// The index, if the store has one.
    pub(crate) index: Option<Index>,
    state: Mutex<State<E>>,
    /// The puts answered once the frame the index names was read and checked (feature
    /// `counts`, for tests only).
    #[cfg(feature = "counts")]
    pub(crate) checked_puts: std::sync::atomic::AtomicU64,
}

impl<E: Env> Shared<E> {
    pub(crate) fn new(env: E, dir: PathBuf, options: Options, state: State<E>) -> Self {
        Self {
            env,
            dir,
            index: options.index.clone(),
            options,
            state: Mutex::new(state),
            #[cfg(feature = "counts")]
            checked_puts: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// The state, locked. Never held across an `.await`.
    pub(crate) fn state(&self) -> MutexGuard<'_, State<E>> {
        // Nothing panics while holding the lock; if something did, the state is as
        // consistent as any panic leaves it, and the panic is reported where it happened.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stops the store for good: every later call fails with `cause`.
    pub(crate) fn poison(&self, cause: &StoreError) {
        self.state()
            .poison
            .get_or_insert_with(|| Arc::new(cause.clone()));
    }

    /// Whether the frames waiting for the index pass the bound of the options.
    pub(crate) fn flush_due(&self) -> bool {
        self.state().pending_bytes >= self.options.index_lag
    }
}

/// Asks the indexer of `queue`, if there is one, to write the entries waiting.
pub(crate) fn flush(queue: Option<&tokio::sync::mpsc::UnboundedSender<Flush>>) {
    if let Some(queue) = queue {
        // An error says the indexer stopped: there is nothing more to write.
        let _ = queue.send(Flush::Now);
    }
}
