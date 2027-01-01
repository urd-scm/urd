//! The indexer: the task that writes the entries of durable frames to the index, in the
//! order of the frames, each transaction moving the mark to the end of the frames it
//! covers.
//!
//! It writes when it is asked: when the store closes, when a segment is sealed, and when
//! the frames waiting pass the bound of the options. A put never waits for it. If the
//! metadata store fails, it stops writing for the rest of the session, and the next open
//! scans from the mark the index reached.
//!
//! A rebuild clears the index before the mark moves past anything: the state first says
//! that a rebuild is clearing it, with nothing indexed, then every record and entry is
//! deleted, and only then are entries written. So an entry left by an earlier index is
//! never before the mark.
//!
//! Once a transaction that moves the mark commits, the objects of the frames it covers
//! leave memory, and the store trusts the index below the new mark, under one lock: from
//! then on, a get, a contains or a put finds them through the index. A rebuild's objects
//! leave so only once its clearing has committed, since they leave with a mark written
//! after it. A transaction that fails moves no mark, and nothing leaves: a store whose
//! index failed keeps its objects in memory.

use std::collections::BTreeMap;
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};
use urd_env::Env;
use urd_meta::{Key, MetaError, Txn, Value, Write};

use crate::activity::{Counts, IndexerDoing};
use crate::index::{self, Found, Index, Last, MAX_WRITES, Record, State};
use crate::state::{Flush, Item, Location, Mark, Shared};

/// The indexer's task.
pub(crate) struct Indexer<E: Env> {
    shared: Arc<Shared<E>>,
    index: Index,
    queue: mpsc::UnboundedReceiver<Flush>,
    /// The state of the index as last written, or as read when the store opened. Its mark
    /// is the one the store trusts: an entry of an unchecked frame's id before it is an
    /// earlier copy (see [`Indexer::resolve`]).
    written: State,
    /// The mark of the index when the store opened, for a deliberate bug.
    opened: Mark,
    /// A state whose mark is yet to be lifted, for a deliberate bug.
    late: Option<State>,
    /// Whether every entry the store trusts is one this indexer wrote, once known: it
    /// rebuilds the index, or found it holding no entry. Then the store keeps a filter of
    /// the ids written (see [`crate::state::OwnIds`]).
    own: Option<bool>,
    /// Whether the index must be cleared before any entry is written: a rebuild.
    clear: bool,
    /// Whether the state must be written even with no frame waiting: a rebuild.
    must_write: bool,
    /// The last segment, if recovery sealed it for damage.
    sealed: Option<u64>,
    /// Whether the metadata store failed: nothing more is written.
    broken: bool,
}

/// What the indexer starts from.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Start {
    /// The state of the index: its mark is the one the store trusts as it opens.
    pub(crate) written: State,
    pub(crate) rebuild: bool,
    pub(crate) sealed: Option<u64>,
}

impl<E: Env> Indexer<E> {
    pub(crate) fn new(
        shared: Arc<Shared<E>>,
        index: Index,
        queue: mpsc::UnboundedReceiver<Flush>,
        start: Start,
    ) -> Self {
        Self {
            shared,
            index,
            queue,
            written: start.written,
            opened: start.written.mark(),
            late: None,
            own: None,
            clear: start.rebuild,
            must_write: start.rebuild,
            sealed: start.sealed,
            broken: false,
        }
    }

    /// Writes as it is asked, until it is closed or every handle of the store is gone.
    pub(crate) async fn run(mut self) {
        let counts = Arc::clone(&self.shared);
        let counts = &counts.counts;
        counts.indexer(IndexerDoing::Idle);
        while let Some(first) = self.queue.recv().await {
            if let Some(written) = self.late.take() {
                // The deliberate bug that lifts the mark only once asked again.
                self.shared.state().lift(&written);
            }
            let mut told = Vec::new();
            let mut closing = None;
            let mut next = Some(first);
            while let Some(msg) = next.take() {
                Counts::add(&counts.flushes_asked);
                match msg {
                    Flush::Now => {}
                    Flush::Tell(answer) => told.push(answer),
                    Flush::Close(answer) => closing = Some(answer),
                }
                if closing.is_none() {
                    next = self.queue.try_recv().ok();
                }
            }
            counts.indexer(IndexerDoing::Writing);
            self.flush().await;
            Counts::add(&counts.flushes_done);
            counts.indexer(IndexerDoing::Idle);
            for answer in told {
                let _ = answer.send(());
            }
            if let Some(closed) = closing {
                counts.indexer(IndexerDoing::Stopped);
                self.stop(closed);
                return;
            }
        }
        counts.indexer(IndexerDoing::Stopped);
    }

    /// Stops: answers every message still queued, then the close.
    fn stop(mut self, closed: oneshot::Sender<()>) {
        self.queue.close();
        while let Ok(msg) = self.queue.try_recv() {
            match msg {
                Flush::Now => {}
                Flush::Tell(answer) | Flush::Close(answer) => {
                    let _ = answer.send(());
                }
            }
        }
        let _ = closed.send(());
    }

    /// Writes the entries of the frames waiting, if the index works and the store was not
    /// stopped by its disk.
    async fn flush(&mut self) {
        if self.broken {
            return;
        }
        if self.shared.state().poison.is_some() {
            // Fail-stop: after an error of the disk, nothing more is written.
            return;
        }
        if let Err(_failed) = self.write().await {
            self.broken = true;
        }
    }

    async fn write(&mut self) -> Result<(), MetaError> {
        let items: Vec<Item> = {
            let mut state = self.shared.state();
            state.pending_bytes = 0;
            state.pending.drain(..).collect()
        };
        let frames = items.iter().any(|item| matches!(item, Item::Frame { .. }));
        if !frames && !self.must_write && !self.says_started(&items) {
            // Ends of segments alone wait for the next frame: they move no mark. A start
            // the state need not say is forgotten.
            let mut state = self.shared.state();
            for item in items.into_iter().rev() {
                if !matches!(item, Item::Started { .. }) {
                    state.pending.push_front(item);
                }
            }
            return Ok(());
        }
        if self.clear {
            if planted!(self.shared.options, RebuildLeavesEarly) {
                self.leave_early(&items);
            }
            if !planted!(self.shared.options, RebuildWithoutClear) {
                self.clear_index().await?;
            }
            self.clear = false;
            // Cleared: from now on the index holds only what this indexer writes.
            self.own = Some(true);
        }
        if self.own.is_none() {
            // An index that trusts nothing yet, and holds no entry, holds only what this
            // indexer will write. An entry left past an empty mark by an earlier session,
            // whose state never committed, would be trusted once the mark passes it: then
            // the store asks the index of every id, as before.
            let own = planted!(self.shared.options, OwnIdsOverOthers)
                || (self.written.mark() == Mark::NONE && !self.index.holds_entries().await?);
            self.own = Some(own);
        }
        let items = self.resolve(items).await?;
        if planted!(self.shared.options, LeaveBeforeCommit) {
            self.shared.state().leave(&items, true);
        }
        let (mut chunks, state) = self.batches(&items);
        let mut last = chunks.pop().unwrap_or_default();
        if !chunks.is_empty() {
            // The entries first, at once, and the state only once every one of them is
            // committed: a transaction the store refuses, even one that applies nothing and
            // stops nothing, never leaves the mark past entries it did not write. Entries
            // past the mark are never trusted, so writing them first is safe.
            let entries = chunks
                .into_iter()
                .map(|writes| Txn::new(Vec::new(), writes));
            self.index.submit(entries.collect()).await?;
        }
        last.push(Write::Put(
            self.index.state_key(),
            index::encode_state(&state),
        ));
        let committed = self.index.submit(vec![Txn::new(Vec::new(), last)]).await;
        if committed.is_err() && planted!(self.shared.options, DropOnFailure) {
            self.shared.state().leave(&items, true);
        }
        committed?;
        self.written = state;
        self.must_write = false;
        self.committed(&items, &state);
        Ok(())
    }

    /// Whether `items` start a segment that the state, which indexed no frame, is to name:
    /// an opening then syncs no directory for it.
    fn says_started(&self, items: &[Item]) -> bool {
        self.written.last.is_none()
            && items.iter().any(
                |item| matches!(*item, Item::Started { segment } if segment > self.written.segment),
            )
    }

    /// The transaction that wrote the entries of `items` and the state `written` committed:
    /// their objects leave memory and the store trusts the index below the new mark, under
    /// one lock (see [`crate::state::State::committed`]).
    fn committed(&mut self, items: &[Item], written: &State) {
        let options = &self.shared.options;
        let late = planted!(options, MarkLiftedLate);
        if !late
            && !planted!(options, MarkNotLifted)
            && !planted!(options, CountLeftTwice)
            && !planted!(options, LookedUpKept)
        {
            self.shared
                .state()
                .committed(items, written, self.own == Some(true));
            return;
        }
        // The deliberate bugs of leaving memory.
        {
            let mut state = self.shared.state();
            if self.own == Some(true) {
                state.wrote(items);
            }
            let before = state.indexed;
            let left = state.leave(items, !planted!(options, LookedUpKept));
            if !late && !planted!(options, MarkNotLifted) {
                state.lift(written);
            }
            if planted!(options, CountLeftTwice) {
                state.indexed = before + left;
            }
        }
        if late {
            self.late = Some(*written);
        }
    }

    /// The deliberate bug that has a rebuild's objects leave memory, and the mark move past
    /// them, before the index is cleared.
    fn leave_early(&self, items: &[Item]) {
        let end = items.iter().rev().find_map(|item| match item {
            Item::Frame { at, .. } => Some(Mark {
                segment: at.segment,
                offset: at.end(),
            }),
            Item::End { .. } | Item::Started { .. } => None,
        });
        let mut state = self.shared.state();
        state.leave(items, true);
        if let Some(end) = end {
            state.trusted = end;
        }
    }

    /// Clears the index for a rebuild, if it holds anything but its state.
    async fn clear_index(&mut self) -> Result<(), MetaError> {
        if !self.index.holds_entries().await? {
            return Ok(());
        }
        let clearing = State {
            clearing: true,
            ..State::EMPTY
        };
        let txn = Txn::new(
            Vec::new(),
            vec![Write::Put(
                self.index.state_key(),
                index::encode_state(&clearing),
            )],
        );
        self.index.submit(vec![txn]).await?;
        self.written = clearing;
        self.index.delete_all(self.index.after_state()).await
    }

    /// Looks up the ids of the unchecked frames whose entry is to be written: one the index
    /// holds already before the trusted mark keeps its entry, if its frame still verifies
    /// (the first copy that verifies wins), but for a foreign mark that a readable frame
    /// replaces. An object the index holds readable is counted there already: so noted,
    /// for the index's count and the stats.
    ///
    /// The trusted mark is the one this indexer last wrote, or read as the store opened:
    /// the store's own, which moves with each transaction that commits. Below it, an entry
    /// was trusted when the store opened, or this indexer wrote it, after the index was
    /// cleared if it rebuilds, for a frame that was durable and verified. Either way the
    /// index holds the object there, counted, and the frame looked up, past the mark, is a
    /// later copy: an object that left memory and was written again by a put that could not
    /// tell (the index failed it, or the mark moved while it looked). With the mark of the
    /// opening instead, such an object would be indexed and counted twice. An entry at or
    /// past the mark is never trusted: a transaction of an earlier session may have left it
    /// without its state.
    async fn resolve(&self, mut items: Vec<Item>) -> Result<Vec<Item>, MetaError> {
        let trusted = if planted!(self.shared.options, IndexerTrustsOpenMark) {
            self.opened
        } else {
            self.written.mark()
        };
        if trusted == Mark::NONE {
            return Ok(items);
        }
        for item in &mut items {
            let Item::Frame {
                id,
                foreign,
                entry,
                checked,
                counted,
                ..
            } = item
            else {
                continue;
            };
            if !*entry || *checked {
                continue;
            }
            *checked = true;
            let Some(held) = self.index.lookup(*id).await? else {
                continue;
            };
            if !held.at.before(trusted) {
                continue;
            }
            if !*foreign && !held.foreign {
                *counted = true;
                self.shared.state().overlap += 1;
            }
            *entry = match (*foreign, held.foreign) {
                (true, _) => false,
                (false, true) => true,
                (false, false) => !self.verifies(*id, held.at).await,
            };
        }
        Ok(items)
    }

    /// Whether the frame at `at` is the object `id`, and verifies.
    async fn verifies(&self, id: urd_types::Hash, at: Location) -> bool {
        let file = self.shared.state().segments.get(&at.segment).cloned();
        let Some(file) = file else {
            return false;
        };
        self.shared
            .env
            .blocking(move || crate::read_object(&*file, id, at).is_ok())
            .await
    }

    /// The writes of `items`, in order, in chunks that leave room for the state in a
    /// transaction; and the state after all of them, which says whether the mark's segment
    /// was sealed by damage. At least one chunk, perhaps empty.
    fn batches(&self, items: &[Item]) -> (Vec<Vec<Write>>, State) {
        let mut chunks = Vec::new();
        let mut state = State {
            clearing: false,
            ..self.written
        };
        let mut writes: BTreeMap<Key, Value> = BTreeMap::new();
        let skip_last = planted!(self.shared.options, MarkPastUnindexed);
        let last_frame = items
            .iter()
            .rposition(|item| matches!(item, Item::Frame { .. }));
        for (i, item) in items.iter().enumerate() {
            match *item {
                Item::Frame {
                    id,
                    at,
                    foreign,
                    entry,
                    counted,
                    saved,
                    ..
                } => {
                    // Every frame the mark passes, a later copy of an object too, as every
                    // byte of the segments counts in their length.
                    state.saved += saved;
                    let unindexed = skip_last && Some(i) == last_frame;
                    if entry && !unindexed {
                        let found = Found { foreign, at };
                        writes.insert(self.index.entry_key(id), index::encode_entry(&found));
                        if !foreign && !counted {
                            state.objects += 1;
                        }
                    }
                    state.segment = at.segment;
                    state.last = Some(Last {
                        offset: at.offset,
                        len: at.len,
                        id,
                    });
                }
                Item::End { segment, len } => {
                    let last = state.last.filter(|_| state.segment == segment);
                    let record = Record { len, last };
                    writes.insert(
                        self.index.record_key(segment),
                        index::encode_record(&record),
                    );
                }
                Item::Started { segment } => {
                    // Named only while no frame is indexed: a frame's segment names it
                    // after, with the mark.
                    if state.last.is_none() {
                        state.segment = state.segment.max(segment);
                    }
                }
            }
            if writes.len() + 1 >= MAX_WRITES {
                chunks.push(puts(&mut writes));
            }
        }
        if !writes.is_empty() || chunks.is_empty() {
            chunks.push(puts(&mut writes));
        }
        state.sealed = state.last.is_some() && self.sealed == Some(state.segment);
        (chunks, state)
    }
}

/// The writes of `writes`, which it empties.
fn puts(writes: &mut BTreeMap<Key, Value>) -> Vec<Write> {
    std::mem::take(writes)
        .into_iter()
        .map(|(key, value)| Write::Put(key, value))
        .collect()
}
