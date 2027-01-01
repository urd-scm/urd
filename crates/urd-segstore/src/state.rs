//! What readers, the writer and the indexer share: the objects found in memory, the mark
//! up to which the index is trusted, and the frames waiting for their entries.
//!
//! An object stays in memory only until the index holds it: once the transaction that
//! writes its entry, and moves the index's mark past its frame, commits, the object leaves
//! memory and the mark below which the index is trusted moves to the one that transaction
//! wrote, both under the lock of the state ([`State::committed`]). A reader looks in memory,
//! then below the mark, each under the lock: it can't find an object gone from memory
//! while the mark still excludes its entry.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use urd_env::{Env, FileOf};
use urd_types::Hash;

use crate::activity::Counts;
use crate::index::{self, Index};
use crate::{Options, StoreError};

/// The most locations of the index kept in memory: about 4 MiB.
pub(crate) const LOOKED_UP: usize = 1 << 16;

/// The ids whose entries this session wrote, as a filter of fixed size (4 MiB): it may say
/// that it holds an id it was never given, never that it lacks one it was given.
///
/// A session that rebuilds the index, or opens one that holds no entry, trusts only entries
/// it wrote itself. So an id the filter lacks has no entry the store trusts, and a put of a
/// new object, or a get of a missing one, asks nothing of the index, as before the first
/// objects left memory. An id the filter holds by chance is looked up, as without it. The
/// filter fills as the session writes: past some millions of ids it holds most ids by
/// chance, and saves little, but costs no more memory.
pub(crate) struct OwnIds {
    bits: Vec<u64>,
}

impl OwnIds {
    /// The bits of the filter.
    const BITS: usize = 1 << 25;
    /// The bits each id sets.
    const PROBES: usize = 3;

    pub(crate) fn new() -> Self {
        Self {
            bits: vec![0; Self::BITS / 64],
        }
    }

    /// The word and the bit of each probe of `id`: from its bytes, which are uniform, since
    /// an id is a hash.
    fn probes(id: &Hash) -> impl Iterator<Item = (usize, u64)> + '_ {
        id.as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .take(Self::PROBES)
            .map(|four| {
                let bit =
                    usize::try_from(u32::from_le_bytes(*four)).unwrap_or(0) & (Self::BITS - 1);
                (bit / 64, 1 << (bit % 64))
            })
    }

    pub(crate) fn insert(&mut self, id: &Hash) {
        for (index, bit) in Self::probes(id) {
            if let Some(word) = self.bits.get_mut(index) {
                *word |= bit;
            }
        }
    }

    /// The bytes it takes.
    #[cfg(feature = "counts")]
    pub(crate) fn bytes(&self) -> usize {
        self.bits.len() * 8
    }

    /// Whether the filter may hold `id`: `false` only if it was never given.
    pub(crate) fn may_hold(&self, id: &Hash) -> bool {
        Self::probes(id)
            .all(|(index, bit)| self.bits.get(index).is_some_and(|word| word & bit != 0))
    }
}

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

/// A frame, the end of a segment, or the start of one, waiting to be written to the index,
/// in the order of the segments.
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
        /// What compression saved: the bytes the frame would take more if its object were
        /// stored whole. Zero for a frame whole, or foreign.
        saved: u64,
    },
    /// A segment that takes no more frames, and its length.
    End { segment: u64, len: u64 },
    /// A segment started, durable with its directory's entry: an index that holds no frame
    /// says so in its state, and an opening then syncs no directory for it.
    Started { segment: u64 },
}

/// A frame that verified, or a foreign one, as the store takes it in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Taken {
    pub(crate) id: Hash,
    pub(crate) at: Location,
    /// Whether this version can't read it.
    pub(crate) foreign: bool,
    /// What compression saved: see [`Item::Frame`].
    pub(crate) saved: u64,
}

/// What the writer of a frame knows of its id in the index, before the mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Prior {
    /// Nothing: the indexer looks before it writes the entry.
    Unknown,
    /// The index does not hold the id, readable, before this mark: the mark trusted when
    /// the put looked. Once the mark has moved, objects left memory for the index in
    /// between, perhaps this one: the frame then knows nothing, as [`Prior::Unknown`].
    Absent(Mark),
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
///
/// **The count.** [`State::object_count`] is `indexed + objects.len() - overlap`: the
/// objects the index holds before `trusted`, and those in memory, less those known to be
/// in both. Each step keeps it so: a frame taken in adds to `objects`, and to `overlap` if
/// its put found a copy before the mark (which it replaces); the indexer adds to `overlap`
/// when it finds an earlier copy of a frame whose put knew nothing; and when a transaction
/// commits, the objects it covers leave `objects`, those in `overlap` leave it too, and
/// `indexed` becomes the count that transaction wrote, which grew by the others. A frame
/// whose put knew nothing is counted twice until the indexer looks: after a crash, an
/// object past the mark that the index holds before it.
pub(crate) struct State<E: Env> {
    /// The frames found in memory, until the index holds them below its mark: those past
    /// the index's mark when the store opened (every frame without an index, or when it is
    /// rebuilt), and those this session wrote. Only frames that verified, at recovery or
    /// because the store wrote and synced them, are here.
    pub(crate) objects: BTreeMap<Hash, Location>,
    /// Ids held only in frames this version can't read, among those found in memory, until
    /// the index holds them below its mark.
    pub(crate) foreign: BTreeSet<Hash>,
    /// The index's entries before this mark are trusted: its mark when the store opened,
    /// then the mark of each transaction of the indexer that commits. Every later frame is
    /// in memory.
    pub(crate) trusted: Mark,
    /// The objects the index holds before `trusted`: the count its state holds.
    pub(crate) indexed: u64,
    /// The objects counted both in `indexed` and in `objects`: copies found in memory of
    /// objects the index holds before `trusted`, once known.
    pub(crate) overlap: u64,
    /// The locations the index gave, before `trusted`, during this session, so that an
    /// object is looked up in the index once; a location leaves when a later copy of its
    /// object does, which the index names from then on. At most [`LOOKED_UP`]; emptied when
    /// full.
    pub(crate) looked_up: BTreeMap<Hash, Location>,
    /// The ids whose entries this session wrote, once its first transaction committed, if
    /// every entry the store trusts is one of them: a session that rebuilds the index, or
    /// that opened one holding no entry.
    pub(crate) own_ids: Option<OwnIds>,
    /// The frames waiting for their entries, in order, if the store writes an index.
    pub(crate) pending: VecDeque<Item>,
    /// The bytes of the frames in `pending`.
    pub(crate) pending_bytes: u64,
    /// The open file of every segment, by number.
    pub(crate) segments: BTreeMap<u64, Arc<FileOf<E>>>,
    /// The bytes of all segments.
    pub(crate) bytes: u64,
    /// What compression saved in all segments: the bytes the frames that verify would take
    /// more if their objects were stored whole. The index's state gives it for the frames
    /// before its mark when the store opened; each frame taken in since adds its own.
    pub(crate) saved: u64,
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
            own_ids: None,
            pending: VecDeque::new(),
            pending_bytes: 0,
            segments: BTreeMap::new(),
            bytes: 0,
            saved: 0,
            poison: None,
            closed: false,
        }
    }

    /// Takes in the frame of `id` at `at`, durable, foreign if `foreign`, which saved
    /// `saved` bytes: in memory, the first copy wins; if `pending`, it waits for the index,
    /// as `prior` says of the index. Says whether it is the first copy of a readable object
    /// in memory.
    pub(crate) fn found(&mut self, frame: Taken, pending: bool, prior: Prior) -> bool {
        let item = self.take_in(frame, prior);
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

    /// Takes in `frame` in memory: the first copy wins, and a get finds it from now on; what
    /// it saved counts. Returns what waits for the index once the frame is durable, as
    /// `prior` says of the index.
    pub(crate) fn take_in(&mut self, frame: Taken, prior: Prior) -> Item {
        let Taken {
            id,
            at,
            foreign,
            saved,
        } = frame;
        self.saved += saved;
        let prior = match prior {
            // The put looked below a mark that has moved since: objects left memory for the
            // index in between, and this one may be among them, now absent from memory but
            // indexed. The indexer looks again, below the mark it has then.
            Prior::Absent(seen) if seen != self.trusted => Prior::Unknown,
            prior => prior,
        };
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
            saved,
        }
    }

    /// Queues `item`, of a durable frame, the end of a segment or the start of a durable
    /// one, for the index.
    pub(crate) fn wait_for_index(&mut self, item: Item) {
        if let Item::Frame { at, .. } = item {
            self.pending_bytes += at.len;
        }
        self.pending.push_back(item);
    }

    /// The objects the store holds: those the index holds before `trusted`, and those found
    /// in memory, each once (see [the count](State)).
    pub(crate) fn object_count(&self) -> u64 {
        (self.indexed + self.objects.len() as u64).saturating_sub(self.overlap)
    }

    /// The transaction that wrote the entries of `items`, frames of memory in the order
    /// the indexer took them, and the state `written`, committed: the objects of `items`
    /// leave memory, and the mark below which the index is trusted moves to the mark of
    /// `written`, together. The caller holds the lock across both, so that no reader finds
    /// an object gone from memory while the mark still excludes its entry.
    /// If `own`, every entry the store trusts is one this session wrote: the ids of `items`
    /// join the filter of its own ids, made at its first transaction.
    pub(crate) fn committed(&mut self, items: &[Item], written: &index::State, own: bool) {
        if own {
            self.wrote(items);
        }
        self.leave(items, true);
        self.lift(written);
    }

    /// The ids of `items`, whose entries this session wrote, or whose earlier copies the
    /// index holds from this session, join the filter of its own ids, made if need be.
    pub(crate) fn wrote(&mut self, items: &[Item]) {
        let own = self.own_ids.get_or_insert_with(OwnIds::new);
        for item in items {
            if let Item::Frame { id, .. } = item {
                own.insert(id);
            }
        }
    }

    /// The objects and foreign ids of `items` leave memory: the index holds each, below its
    /// mark, at this frame or at an earlier copy that verified. Only the copy memory holds
    /// leaves: a later copy may be there, which a later transaction covers. Forgets the
    /// locations the index gave of them before, if `forget`: a copy that failed its checks
    /// may have been replaced. Returns how many objects left.
    pub(crate) fn leave(&mut self, items: &[Item], forget: bool) -> u64 {
        let mut left = 0;
        for item in items {
            let Item::Frame {
                id,
                at,
                foreign,
                counted,
                ..
            } = *item
            else {
                continue;
            };
            if foreign {
                // A foreign frame whose entry the index holds, or one of an id the index holds
                // otherwise; or of an id memory holds readable, which never was in the set.
                self.foreign.remove(&id);
                continue;
            }
            if self.objects.get(&id) != Some(&at) {
                continue;
            }
            self.objects.remove(&id);
            if counted {
                // Counted in `indexed` already, and known so.
                self.overlap = self.overlap.saturating_sub(1);
            }
            if forget {
                self.looked_up.remove(&id);
            }
            left += 1;
        }
        left
    }

    /// The mark below which the index is trusted moves to the mark of `written`, a state of
    /// the index that committed, and the count of the objects it holds becomes the state's.
    pub(crate) fn lift(&mut self, written: &index::State) {
        self.trusted = written.mark();
        self.indexed = written.objects;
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
    /// What the writer and the indexer were asked and did.
    pub(crate) counts: Counts,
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
            counts: Counts::new(),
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
