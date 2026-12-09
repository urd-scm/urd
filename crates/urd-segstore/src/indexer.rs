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

use std::collections::BTreeMap;
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};
use urd_env::Env;
use urd_meta::{Key, MetaError, Txn, Value, Write};

use crate::index::{self, Found, Index, Last, MAX_WRITES, Record, State};
use crate::state::{Flush, Item, Location, Mark, Shared};

/// The indexer's task.
pub(crate) struct Indexer<E: Env> {
    shared: Arc<Shared<E>>,
    index: Index,
    queue: mpsc::UnboundedReceiver<Flush>,
    /// The state of the index as last written, or as read when the store opened.
    written: State,
    /// The mark up to which the index was trusted when the store opened: an entry of an
    /// unchecked frame's id before it is an earlier copy.
    trusted: Mark,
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
    pub(crate) written: State,
    pub(crate) trusted: Mark,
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
            trusted: start.trusted,
            clear: start.rebuild,
            must_write: start.rebuild,
            sealed: start.sealed,
            broken: false,
        }
    }

    /// Writes as it is asked, until it is closed or every handle of the store is gone.
    pub(crate) async fn run(mut self) {
        while let Some(first) = self.queue.recv().await {
            let mut told = Vec::new();
            let mut closing = None;
            let mut next = Some(first);
            while let Some(msg) = next.take() {
                match msg {
                    Flush::Now => {}
                    Flush::Tell(answer) => told.push(answer),
                    Flush::Close(answer) => closing = Some(answer),
                }
                if closing.is_none() {
                    next = self.queue.try_recv().ok();
                }
            }
            self.flush().await;
            for answer in told {
                let _ = answer.send(());
            }
            if let Some(closed) = closing {
                self.stop(closed);
                return;
            }
        }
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
        if !frames && !self.must_write {
            // Ends of segments alone wait for the next frame: they move no mark.
            let mut state = self.shared.state();
            for item in items.into_iter().rev() {
                state.pending.push_front(item);
            }
            return Ok(());
        }
        if self.clear {
            if !planted!(self.shared.options, RebuildWithoutClear) {
                self.clear_index().await?;
            }
            self.clear = false;
        }
        let items = self.resolve(items).await?;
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
        self.index.submit(vec![Txn::new(Vec::new(), last)]).await?;
        self.written = state;
        self.must_write = false;
        Ok(())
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
    async fn resolve(&self, mut items: Vec<Item>) -> Result<Vec<Item>, MetaError> {
        if self.trusted == Mark::NONE {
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
            if !held.at.before(self.trusted) {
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
                    ..
                } => {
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
