//! The index in memory, and the rest of the state that readers and the writer share.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use urd_env::{Env, FileOf};
use urd_types::Hash;

use crate::{Options, StoreError};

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

/// What the store knows, in memory.
pub(crate) struct State<E: Env> {
    /// The index: where the frame of each durable object is. Only frames that verified, at
    /// recovery or because the store wrote and synced them, are here.
    pub(crate) objects: BTreeMap<Hash, Location>,
    /// Ids that the store holds only in frames this version can't read.
    pub(crate) foreign: BTreeSet<Hash>,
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
            segments: BTreeMap::new(),
            bytes: 0,
            poison: None,
            closed: false,
        }
    }

    /// Indexes the frame of `id` at `location`, unless the index has a copy already: the
    /// first copy wins. Says whether it did.
    pub(crate) fn index(&mut self, id: Hash, location: Location) -> bool {
        match self.objects.entry(id) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(location);
                true
            }
            std::collections::btree_map::Entry::Occupied(_) => false,
        }
    }

    /// The error of a call made once the store has stopped, if it has: closed, or poisoned.
    pub(crate) fn stopped(&self) -> Option<StoreError> {
        if self.closed {
            return Some(StoreError::Closed);
        }
        self.poison.clone().map(StoreError::Poisoned)
    }
}

/// What every handle of a store, and its writer, share.
pub(crate) struct Shared<E: Env> {
    pub(crate) env: E,
    pub(crate) dir: PathBuf,
    pub(crate) options: Options,
    state: Mutex<State<E>>,
}

impl<E: Env> Shared<E> {
    pub(crate) fn new(env: E, dir: PathBuf, options: Options, state: State<E>) -> Self {
        Self {
            env,
            dir,
            options,
            state: Mutex::new(state),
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
}
