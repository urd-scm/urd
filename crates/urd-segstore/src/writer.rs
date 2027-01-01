//! The writer: the one task that appends to segments, in groups.
//!
//! Puts send their frames here and wait for the answer. When the writer is free, it takes
//! every frame waiting, writes them in one write, makes them durable with one sync, then
//! answers all their callers. So the slow part, the sync, is shared by every put that came
//! while the previous one ran.
//!
//! The writer is a task of its own rather than one of the callers, so that a caller that
//! gives up never leaves a group half done.
//!
//! A close is a message in the same queue: the writer answers the puts sent before it, then
//! stops reading the queue, drops its state, its open segment with it, and only then
//! answers the close. The puts sent after it are never written.
//!
//! With an index, the frames of a group wait for their entries once they are durable, never
//! before; the writer asks the indexer to write them when a segment is sealed and when the
//! frames waiting pass the bound of the options, and goes on without waiting.
//!
//! In a store that defers its syncs, a group is written and answered with no sync: its
//! frames are in memory for every get, and wait to be synced before they wait for their
//! entries. A sync, a message in the same queue, takes no message after it until every put
//! before it is written; then it syncs the active segment, and the directory if this
//! session made a segment since the last sync, and only then hands the frames to the index.
//! A seal does the same first, so that a sealed segment is durable to its end; and so does a
//! close.

use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};
use urd_env::{Env, File, FileOf, Fs, OpenOptions};
use urd_types::Hash;

use crate::activity::WriterDoing;
use crate::segment::{self, HEADER_LEN};
use crate::state::{self, Flush, Item, Location, Prior, Shared, Taken};
use crate::{Put, StoreError};

/// The most bytes one group writes, unless its first frame alone is larger: a bound on the
/// memory a group takes, twice over while it is written.
const MAX_GROUP: u64 = 16 << 20;

/// What the writer is sent.
pub(crate) enum Msg {
    /// A put.
    Put(Request),
    /// A sync: write the puts sent before, make what was written durable, and say how it
    /// went.
    Sync(Synced),
    /// A sync that first starts the segment the next put writes to, if none is active: so
    /// the segment and the directory's entry of it are durable before any put.
    Start(Synced),
    /// A close: answer the puts sent before, then stop, and answer this once stopped.
    Close(oneshot::Sender<()>),
}

/// The answer to a sync.
pub(crate) type Synced = oneshot::Sender<Result<(), StoreError>>;

/// A put waiting for the writer.
pub(crate) struct Request {
    pub(crate) id: Hash,
    /// The object's frame, encoded.
    pub(crate) frame: Vec<u8>,
    /// What compression saved: the bytes the frame would take more with the object whole.
    pub(crate) saved: u64,
    /// What the put found of the object in the index.
    pub(crate) prior: Prior,
    pub(crate) answer: oneshot::Sender<Result<Put, StoreError>>,
}

impl Request {
    fn answer(self, result: Result<Put, StoreError>) {
        // The caller may have given up: the object is stored all the same.
        let _ = self.answer.send(result);
    }
}

/// What the writer starts from.
pub(crate) struct Start<E: Env> {
    /// The segment that takes appends, if any.
    pub(crate) active: Option<Active<E>>,
    /// The number of the next segment, if there is one.
    pub(crate) next_number: Option<u64>,
    /// The last segment and its length, if recovery sealed it.
    pub(crate) sealed: Option<(u64, u64)>,
}

/// The segment that takes appends.
pub(crate) struct Active<E: Env> {
    pub(crate) number: u64,
    pub(crate) file: Arc<FileOf<E>>,
    /// Its length: where the next frame goes.
    pub(crate) len: u64,
}

impl<E: Env> Active<E> {
    /// Whether it holds anything after its header.
    fn has_frames(&self) -> bool {
        self.len > HEADER_LEN as u64
    }
}

/// The writer task's state.
pub(crate) struct Writer<E: Env> {
    shared: Arc<Shared<E>>,
    queue: mpsc::UnboundedReceiver<Msg>,
    /// Puts taken from the queue, not yet in a group.
    waiting: VecDeque<Request>,
    /// The segment that takes appends; `None` when the next group starts a new one.
    active: Option<Active<E>>,
    /// The number of the next segment, if there is one.
    next_number: Option<u64>,
    /// The last segment and its length, once it is sealed: its end waits for the index
    /// when the next segment starts.
    sealed: Option<(u64, u64)>,
    /// The queue of the indexer, if the store writes an index.
    indexer: Option<mpsc::UnboundedSender<Flush>>,
    /// The syncs asked, answered once every put before them is written and synced.
    syncs: Vec<Synced>,
    /// Whether one of `syncs` asks to start a segment first, if none is active.
    start: bool,
    /// In a store that defers its syncs: what waits for the index once synced, from the
    /// frames written since the last sync.
    unsynced: Vec<Item>,
    /// In a store that defers its syncs: whether the active segment holds writes not
    /// synced, its header included.
    dirty: bool,
    /// In a store that defers its syncs: whether the directory holds the entry of a segment
    /// this session made, not synced.
    dir_dirty: bool,
}

/// A new frame of a group.
#[derive(Clone, Copy)]
struct Placed {
    id: Hash,
    /// Where it goes, relative to the group's start.
    at: u64,
    len: u64,
    /// What its put found of the object in the index.
    prior: Prior,
    /// What compression saved.
    saved: u64,
}

impl Placed {
    /// The frame, once written at `offset` of the segment `number`.
    fn taken(&self, number: u64, offset: u64) -> Taken {
        Taken {
            id: self.id,
            at: Location {
                segment: number,
                offset: offset + self.at,
                len: self.len,
            },
            foreign: false,
            saved: self.saved,
        }
    }
}

/// One group: the frames to write and who waits for them.
struct Group {
    bytes: Vec<u8>,
    /// The new frames, in order.
    frames: Vec<Placed>,
    /// The puts of the new frames.
    stored: Vec<Request>,
    /// Puts of an object whose frame is in this group already.
    duplicates: Vec<Request>,
}

impl Group {
    /// Answers every put of the group.
    fn answer(self, result: &Result<(), StoreError>) {
        let answer = |put| result.clone().map(|()| put);
        for request in self.stored {
            request.answer(answer(Put::Stored));
        }
        for request in self.duplicates {
            request.answer(answer(Put::AlreadyPresent));
        }
    }
}

impl<E: Env> Writer<E> {
    pub(crate) fn new(
        shared: Arc<Shared<E>>,
        queue: mpsc::UnboundedReceiver<Msg>,
        start: Start<E>,
        indexer: Option<mpsc::UnboundedSender<Flush>>,
    ) -> Self {
        Self {
            shared,
            queue,
            waiting: VecDeque::new(),
            active: start.active,
            next_number: start.next_number,
            sealed: start.sealed,
            indexer,
            syncs: Vec::new(),
            start: false,
            unsynced: Vec::new(),
            dirty: false,
            dir_dirty: false,
        }
    }

    /// Whether the store defers its syncs.
    fn defers(&self) -> bool {
        self.shared.options.defer
    }

    /// Runs until every handle of the store is gone, the store is closed, or the disk fails.
    pub(crate) async fn run(mut self) {
        self.shared.counts.writer(WriterDoing::Idle);
        let closing = self.serve().await;
        self.shared.counts.writer(WriterDoing::Stopped);
        // The writer's state goes first, its segment with it, so that a closer that runs on
        // another thread at once finds the writer gone.
        drop(self);
        if let Some(closed) = closing {
            // The closer may have given up.
            let _ = closed.send(());
        }
    }

    /// Serves the queue until every handle of the store is gone, a close came, or the disk
    /// failed. Returns the close, if one came, to answer once the writer is gone.
    async fn serve(&mut self) -> Option<oneshot::Sender<()>> {
        // The close that stops the writer, once one came: nothing after it is read.
        let mut closing = None;
        loop {
            // A sync asked stops the reading too, until it is done: the puts after it wait.
            if closing.is_none() && self.syncs.is_empty() {
                if self.waiting.is_empty() {
                    self.shared.counts.writer(WriterDoing::Idle);
                    let received = self.queue.recv().await;
                    self.shared.counts.writer(WriterDoing::Writing);
                    match received {
                        Some(msg) => self.take(msg, &mut closing),
                        None => return None,
                    }
                }
                while closing.is_none() && self.syncs.is_empty() {
                    let Ok(msg) = self.queue.try_recv() else {
                        break;
                    };
                    self.take(msg, &mut closing);
                }
            }
            if !self.waiting.is_empty() {
                if let Err(error) = self.commit_group().await {
                    self.fail(&error);
                    return closing;
                }
                continue;
            }
            // Every put sent before is written: a sync, or a close, makes them durable.
            if !self.syncs.is_empty() || closing.is_some() {
                let synced = self.start_then_sync().await;
                for done in self.syncs.drain(..) {
                    let _ = done.send(synced.clone());
                }
                if let Err(error) = synced {
                    self.fail(&error);
                    return closing;
                }
            }
            if closing.is_some() {
                // Every put sent before the close is answered.
                return closing;
            }
        }
    }

    /// Fail-stop: nobody knows what the disk holds now, so stop before anyone is told
    /// otherwise. Every put still waiting was waiting for this append, so it gets the error
    /// itself, and so does every sync; puts sent later find the store poisoned.
    fn fail(&mut self, error: &StoreError) {
        self.shared.poison(error);
        for request in self.waiting.drain(..) {
            request.answer(Err(error.clone()));
        }
        for done in self.syncs.drain(..) {
            let _ = done.send(Err(error.clone()));
        }
    }

    /// Takes a message from the queue: a put waits for its group, a sync and a close stop
    /// the reading.
    fn take(&mut self, msg: Msg, closing: &mut Option<oneshot::Sender<()>>) {
        match msg {
            Msg::Put(request) => self.waiting.push_back(request),
            Msg::Sync(done) => self.syncs.push(done),
            Msg::Start(done) => {
                self.start = true;
                self.syncs.push(done);
            }
            Msg::Close(closed) => *closing = Some(closed),
        }
    }

    /// [`Writer::sync`], after starting a segment if a start was asked and none is active:
    /// its header and the directory's entry of it are synced with the rest, or at its
    /// start in a store that does not defer.
    async fn start_then_sync(&mut self) -> Result<(), StoreError> {
        if std::mem::take(&mut self.start) && self.active.is_none() {
            let active = self.start_segment().await?;
            self.active = Some(active);
        }
        self.sync().await
    }

    /// Makes what was written durable: the active segment if it holds writes not synced,
    /// then the directory if this session made a segment since; and only then hands the
    /// frames written since the last sync to the index. Syncs nothing if nothing is to be
    /// synced: in a store that does not defer, nothing ever is.
    async fn sync(&mut self) -> Result<(), StoreError> {
        let synced = self.sync_written().await;
        self.shared.counts.writer(WriterDoing::Writing);
        synced
    }

    /// [`Writer::sync`], said to be syncing.
    async fn sync_written(&mut self) -> Result<(), StoreError> {
        self.shared.counts.writer(WriterDoing::Syncing);
        let env = &self.shared.env;
        if self.dirty {
            if let Some(active) = &self.active {
                let file = active.file.clone();
                env.blocking(move || file.sync_data()).await?;
            }
            self.dirty = false;
        }
        if self.dir_dirty {
            if !planted!(self.shared.options, SyncSkipsDirectory) {
                let (fs, dir) = (env.fs().clone(), self.shared.dir.clone());
                env.blocking(move || fs.sync_dir(&dir)).await?;
            }
            self.dir_dirty = false;
        }
        self.release();
        Ok(())
    }

    /// The frames written since the last sync, now durable, wait for their entries; the
    /// indexer is asked to write them if they pass the bound.
    fn release(&mut self) {
        if self.unsynced.is_empty() {
            return;
        }
        {
            let mut state = self.shared.state();
            for item in self.unsynced.drain(..) {
                state.wait_for_index(item);
            }
        }
        if self.shared.flush_due() {
            state::flush(self.indexer.as_ref());
        }
    }

    /// Answers the puts whose object became durable since they were sent.
    fn answer_durable(&mut self) {
        let state = self.shared.state();
        for request in std::mem::take(&mut self.waiting) {
            if state.objects.contains_key(&request.id) {
                request.answer(Ok(Put::AlreadyPresent));
            } else {
                self.waiting.push_back(request);
            }
        }
    }

    /// Writes one group, and answers its puts.
    async fn commit_group(&mut self) -> Result<(), StoreError> {
        self.answer_durable();
        let Some(first) = self.waiting.front() else {
            return Ok(());
        };
        let first_len = first.frame.len() as u64;
        let size = self.shared.options.segment_size;
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.has_frames() && active.len + first_len > size)
        {
            // Sealed. Every group is synced before the next one starts, so the segment is
            // durable to its end already; in a store that defers its syncs, it is synced
            // now, and its directory if this session made it.
            if self.defers() {
                if planted!(self.shared.options, SealWithoutSync) {
                    self.dirty = false;
                }
                self.sync().await?;
            }
            self.sealed = self.active.take().map(|active| (active.number, active.len));
        }
        let active = match self.active.take() {
            Some(active) => active,
            None => self.start_segment().await?,
        };
        let room = size.saturating_sub(active.len).min(MAX_GROUP);
        let group = self.take_group(room);
        let number = active.number;
        let offset = active.len;
        let file = active.file.clone();
        self.active = Some(active);

        let result = self.append(number, offset, file, group).await;
        if let (Ok(written), Some(active)) = (&result, &mut self.active) {
            active.len += written;
        }
        result.map(drop)
    }

    /// Takes from the waiting puts a group of at most `room` bytes, or of one frame.
    fn take_group(&mut self, room: u64) -> Group {
        let mut group = Group {
            bytes: Vec::new(),
            frames: Vec::new(),
            stored: Vec::new(),
            duplicates: Vec::new(),
        };
        let mut ids = BTreeSet::new();
        while let Some(next) = self.waiting.front() {
            let len = next.frame.len() as u64;
            let duplicate = ids.contains(&next.id);
            if !duplicate && !group.bytes.is_empty() && group.bytes.len() as u64 + len > room {
                break;
            }
            let Some(request) = self.waiting.pop_front() else {
                break;
            };
            if duplicate {
                group.duplicates.push(request);
                continue;
            }
            ids.insert(request.id);
            group.frames.push(Placed {
                id: request.id,
                at: group.bytes.len() as u64,
                len,
                prior: request.prior,
                saved: request.saved,
            });
            group.bytes.extend_from_slice(&request.frame);
            group.stored.push(request);
        }
        group
    }

    /// Writes `group` at `offset` of the segment `number`, syncs it, indexes its frames
    /// and answers its puts. Returns how many bytes it wrote. In a store that defers its
    /// syncs, answers once written: the frames wait for the next sync.
    async fn append(
        &mut self,
        number: u64,
        offset: u64,
        file: Arc<FileOf<E>>,
        mut group: Group,
    ) -> Result<u64, StoreError> {
        let written = group.bytes.len() as u64;
        let bytes = std::mem::take(&mut group.bytes);
        let writing = file.clone();
        let result = self
            .shared
            .env
            .blocking(move || writing.write_all_at(&bytes, offset))
            .await;
        if let Err(error) = result {
            let error = StoreError::io(error);
            group.answer(&Err(error.clone()));
            return Err(error);
        }
        self.shared.state().bytes += written;
        if self.defers() {
            self.written(number, offset, &group.frames);
            group.answer(&Ok(()));
            return Ok(written);
        }

        let answer_early = planted!(self.shared.options, AnswerBeforeSync);
        if answer_early || planted!(self.shared.options, IndexBeforeSync) {
            self.index(number, offset, &group.frames, false);
        }
        if planted!(self.shared.options, EntriesBeforeDurable) {
            self.wait_for_index(number, offset, &group.frames);
        }
        let group = if answer_early {
            group.answer(&Ok(()));
            None
        } else {
            Some(group)
        };

        let result = self.shared.env.blocking(move || file.sync_data()).await;
        let result = result.map_err(StoreError::io);
        if result.is_ok() {
            let pending = !planted!(self.shared.options, EntriesBeforeDurable);
            self.index(
                number,
                offset,
                group.iter().flat_map(|g| &g.frames),
                pending,
            );
            if pending && self.shared.flush_due() {
                state::flush(self.indexer.as_ref());
            }
        }
        if let Some(group) = group {
            group.answer(&result);
        }
        result.map(|()| written)
    }

    /// In a store that defers its syncs: takes in the frames written at `offset` of the
    /// segment `number`, not synced, in memory, where a get finds them; with an index, they
    /// wait for the next sync before they wait for their entries.
    fn written(&mut self, number: u64, offset: u64, frames: &[Placed]) {
        self.dirty = true;
        // The deliberate bug that hands them to the index before their sync.
        let early = planted!(self.shared.options, PendingBeforeSync);
        let relies = planted!(self.shared.options, StaleAbsent);
        {
            let mut state = self.shared.state();
            for frame in frames {
                let prior = if relies {
                    relied_on(frame.prior, &state)
                } else {
                    frame.prior
                };
                let item = state.take_in(frame.taken(number, offset), prior);
                if self.indexer.is_none() {
                    continue;
                }
                if early {
                    state.wait_for_index(item);
                } else {
                    self.unsynced.push(item);
                }
            }
        }
        if early && self.shared.flush_due() {
            state::flush(self.indexer.as_ref());
        }
    }

    /// Indexes frames written at `offset` of the segment `number`, now durable, in memory;
    /// and with an index, if `pending`, they wait for their entries.
    fn index<'a>(
        &self,
        number: u64,
        offset: u64,
        frames: impl IntoIterator<Item = &'a Placed>,
        pending: bool,
    ) {
        let pending = pending && self.indexer.is_some();
        let relies = planted!(self.shared.options, StaleAbsent);
        let mut state = self.shared.state();
        for frame in frames {
            let prior = if relies {
                relied_on(frame.prior, &state)
            } else {
                frame.prior
            };
            state.found(frame.taken(number, offset), pending, prior);
        }
    }

    /// The deliberate bug that gives frames to the indexer before they are durable, and
    /// asks it to write them at once.
    fn wait_for_index(&self, number: u64, offset: u64, frames: &[Placed]) {
        if self.indexer.is_none() {
            return;
        }
        {
            let mut state = self.shared.state();
            for frame in frames {
                let entry = !state.objects.contains_key(&frame.id);
                state.pending_bytes += frame.len;
                let Taken { id, at, saved, .. } = frame.taken(number, offset);
                state.pending.push_back(Item::Frame {
                    id,
                    at,
                    foreign: false,
                    entry,
                    checked: frame.prior != Prior::Unknown,
                    counted: frame.prior == Prior::Replaced,
                    saved,
                });
            }
        }
        state::flush(self.indexer.as_ref());
    }

    /// Starts a new segment: creates its file (failing if it exists), writes its header,
    /// syncs it, then syncs the directory. Only then may a put into it be answered. In a
    /// store that defers its syncs, both syncs wait for the next sync, or the seal.
    async fn start_segment(&mut self) -> Result<Active<E>, StoreError> {
        let number = self.next_number.ok_or(StoreError::OutOfSegmentNumbers)?;
        let env = &self.shared.env;
        let fs = env.fs().clone();
        let dir = self.shared.dir.clone();
        let path = dir.join(segment::file_name(number));
        let file = env
            .blocking(move || {
                let file = fs.open(&path, &OpenOptions::create_new())?;
                file.write_all_at(&segment::header(number), 0)?;
                Ok::<_, io::Error>(file)
            })
            .await?;
        let file = Arc::new(file);
        if self.shared.options.defer {
            self.dirty = true;
            self.dir_dirty = true;
        } else {
            let syncing = file.clone();
            env.blocking(move || syncing.sync_data()).await?;
            if !planted!(self.shared.options, SkipDirectorySync) {
                let fs = env.fs().clone();
                env.blocking(move || fs.sync_dir(&dir)).await?;
            }
        }
        let sealed = self.sealed.take().filter(|_| self.indexer.is_some());
        let defers = self.shared.options.defer;
        {
            let mut state = self.shared.state();
            state.segments.insert(number, file.clone());
            state.bytes += HEADER_LEN as u64;
            if let Some((segment, len)) = sealed {
                let end = Item::End { segment, len };
                if defers {
                    // The record of the sealed segment's end waits for the new segment to
                    // be durable: until then, a power cut may lose the new one, and the
                    // sealed one would take appends again as the last.
                    self.unsynced.push(end);
                } else {
                    state.pending.push_back(end);
                }
            }
        }
        // The index says it started once it is durable with its directory's entry: at the
        // next sync, in a store that defers its syncs.
        let started = Item::Started { segment: number };
        if planted!(self.shared.options, StartedBeforeSync) {
            self.shared.state().pending.push_back(started);
            state::flush(self.indexer.as_ref());
        } else if defers {
            self.unsynced.push(started);
        } else {
            self.shared.state().pending.push_back(started);
        }
        if sealed.is_some() {
            // A segment was sealed: the entries waiting are written.
            state::flush(self.indexer.as_ref());
        }
        self.next_number = number.checked_add(1);
        Ok(Active {
            number,
            file,
            len: HEADER_LEN as u64,
        })
    }
}

/// The deliberate bug that relies on a put's finding its object absent from the index,
/// though the mark moved since it looked.
fn relied_on<E: Env>(prior: Prior, state: &state::State<E>) -> Prior {
    match prior {
        Prior::Absent(_) => Prior::Absent(state.trusted),
        prior => prior,
    }
}
