//! The local store of immutable objects named by their hash.
//!
//! Almost everything Urd stores is immutable and named by its hash: file contents, chunks,
//! changesets, trees. A [`SegStore`] keeps such objects on one machine's disk, for store
//! servers, caches and the daemon on a developer's machine. It is small, fast to append to,
//! and above all safe across crashes: **an object that was acknowledged is still there
//! after a power cut, and a read never returns bytes that are not the object asked for.**
//!
//! It reaches the disk only through [`urd_env::Env`], so the same code runs on a real disk
//! and in the deterministic simulation, where its tests cut the power, fail the disk and
//! flip its bytes at moments chosen by a seed.
//!
//! # The model
//!
//! - A **store** is one directory. It holds **segments**: files that are only ever appended
//!   to. One store is one keyspace; the layer above decides which store an object goes to.
//! - A segment is a 16-byte header, then one **frame** per object, in the encoding of
//!   [`urd_types::frame`]: magic, id, type tag, codec, lengths, payload and checksum (see
//!   [`segment`] for names and headers). This version writes uncompressed frames only.
//! - The **index** maps an id to the segment, offset and length of its frame. It lives in
//!   memory, and is rebuilt when the store opens, by reading the segments.
//! - Exactly one segment is **active**: appends go to its end. When the next frame would
//!   take it past the segment size ([`Options::with_segment_size`]), it is **sealed** and a
//!   new segment starts, so a segment only grows past the size when one frame alone does.
//!   A sealed segment never changes again.
//! - Objects are never removed. Removing a whole store is the caller's business.
//!
//! # The promises
//!
//! - [`SegStore::put`] returns only when the object is **durable**: its frame is written and
//!   synced, and the segment that holds it is durable in its directory. A put of an object
//!   the store already holds writes nothing, and answers only once the copy it relies on is
//!   durable.
//! - [`SegStore::get`] reads the frame, checks its checksum and that its bytes hash to the
//!   id, and only then returns them. A frame that fails either check is an error
//!   ([`StoreError::Corrupt`]), never data.
//! - [`SegStore::contains`] and [`SegStore::stats`] read memory only. Many tasks may call at
//!   once, and reads never wait for appends.
//! - **Fail-stop.** After any error from the disk while appending, syncing or starting a
//!   segment, the store is **poisoned**: every later put and get fails with
//!   [`StoreError::Poisoned`], until the store is opened again. After a failed sync nobody
//!   knows what the disk holds; recovery finds out. Reads that fail poison nothing.
//! - **Closing.** [`SegStore::close`] writes and answers the puts sent before it, refuses
//!   every later put and get with [`StoreError::Closed`], and returns only once nothing more
//!   will be written: then another store may open the directory.
//!
//! # Group commit
//!
//! Appends are serialized through one writer task, and a sync is the slow part. So puts
//! that wait are **grouped**: all the frames waiting when the writer becomes free are
//! written in one write and made durable by one sync, then all their callers are answered.
//! With `n` puts at once, there are far fewer than `n` syncs. A group is bounded by the
//! room left in the active segment and by 16 MiB, and always holds at least one frame.
//!
//! A new segment is created (failing if its file exists), given its header and synced,
//! then the directory is synced; only then may a put into it be answered. Every group is
//! synced before the next one starts, so a segment is durable to its end when it is sealed.
//!
//! # Opening, and recovery
//!
//! Recovery **never trusts position, only frames that verify**: a frame counts when it
//! decodes with a good checksum, a known type, an uncompressed payload, and bytes that hash
//! to its id. Such a frame *is* the object with that id, wherever it was found, so indexing
//! it can never return wrong data. [`SegStore::open`]:
//!
//! 1. creates the directory if it is missing, and makes its entry durable;
//! 2. lists the segments: the files named exactly as [`segment::file_name`] names them.
//!    Anything else is left alone, and counted;
//! 3. removes the last segment if its creation didn't finish: it is shorter than its header,
//!    or holds only zeros. It can hold no frame;
//! 4. scans each segment from its header with [`scan::scan`], and indexes every frame that
//!    verifies; an object found twice is indexed at its first copy. Where a frame doesn't
//!    verify, the scan searches forward for the frame magic, and goes on from the first
//!    frame that verifies there: the bytes skipped are a **damaged range**;
//! 5. decides the fate of the last segment:
//!    - it scanned clean to its end: it stays the active segment;
//!    - it ends with damage after which nothing verifies (a write cut short, a frame half
//!      written, a tail of zeros): that is a **torn tail**. It is cut at the end of the last
//!      frame, and the segment stays active;
//!    - damage is followed by frames that verify, or its header is damaged: nothing in it
//!      changes. It is sealed as it is, and the next put starts a new segment.
//!
//!    In every case the last segment is synced, since after a process restart it may hold
//!    writes that were never synced, and the index is about to rely on them;
//! 6. leaves damage in sealed segments as it is, and reports it;
//! 7. syncs the directory.
//!
//! It returns a [`Recovery`] report: segments, frames and objects indexed, bytes cut from a
//! torn tail, each damaged range left in place, and more. Recovery fails only if the disk
//! fails. A segment whose header doesn't match its name (a flipped byte, a file copied
//! from elsewhere) is damage like any other: its frames still verify on their own, and it
//! is never written to again.
//!
//! [`SegStore::open_reading`] opens a store for reading only, for a command that writes
//! nothing: steps 2 and 4 alone. It makes no directory, removes no segment, cuts no torn
//! tail (its frames before the tail count, and the tail is reported as damage), syncs
//! nothing, and answers every put with [`StoreError::ReadOnly`]. What it indexes need not
//! be durable: it answers no put that could rely on it. The next open for writing repairs
//! what it left.
//!
//! Frames whose checksum is good but that this version can't read (compressed, or of a type
//! it doesn't know) are **foreign**: the scan steps over them, so that recovery never cuts
//! away what a later version wrote, and a get of their id answers
//! [`StoreError::Unsupported`].
//!
//! # Known costs
//!
//! - Opening reads and hashes every segment, and holds one whole segment in memory at a
//!   time. A persistent index will remove this.
//! - The search after damage may checksum up to a whole frame at each false start of the
//!   magic. It only runs after damage.
//! - Every segment stays open, for reads.
//! - A put hashes its bytes on the caller's task.

/// Whether the deliberate bug `$bug` is on: always `false` without the feature `bugs`.
#[cfg(feature = "bugs")]
macro_rules! planted {
    ($options:expr, $bug:ident) => {
        $options.bug == $crate::Bug::$bug
    };
}

/// Whether the deliberate bug `$bug` is on: always `false` without the feature `bugs`.
#[cfg(not(feature = "bugs"))]
macro_rules! planted {
    ($options:expr, $bug:ident) => {{
        let _ = &$options;
        false
    }};
}

mod error;
mod index;
mod recovery;
pub mod scan;
pub mod segment;
mod writer;

use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};
use urd_env::{Env, File};
use urd_types::Hash;
use urd_types::frame::{self, Codec, Frame, MAX_PAYLOAD_LEN};
use urd_types::object::ObjectType;

pub use error::{Corruption, StoreError};
pub use recovery::{Damage, Recovery};

use recovery::Mode;

use index::{Location, Shared};
use writer::{Msg, Request, Writer};

/// The options of a store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    segment_size: u64,
    #[cfg(feature = "bugs")]
    bug: Bug,
}

impl Options {
    /// The default segment size: 1 GiB.
    pub const DEFAULT_SEGMENT_SIZE: u64 = 1 << 30;

    /// The segment size: a segment is sealed when the next frame would take it past this
    /// many bytes. A segment always holds at least one frame, however small the size.
    #[must_use]
    pub fn with_segment_size(mut self, bytes: u64) -> Self {
        self.segment_size = bytes;
        self
    }

    /// The segment size.
    pub fn segment_size(&self) -> u64 {
        self.segment_size
    }

    /// Switches on a deliberate bug, for the tests that check that the trial catches it.
    #[cfg(feature = "bugs")]
    #[must_use]
    pub fn with_bug(mut self, bug: Bug) -> Self {
        self.bug = bug;
        self
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            segment_size: Self::DEFAULT_SEGMENT_SIZE,
            #[cfg(feature = "bugs")]
            bug: Bug::None,
        }
    }
}

/// A deliberate bug, for the tests that check that the trial catches it (feature `bugs`,
/// for tests only).
#[cfg(feature = "bugs")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Bug {
    /// No bug.
    #[default]
    None,
    /// A put answers once its frame is written, before the sync.
    AnswerBeforeSync,
    /// A new segment takes appends without its directory being synced.
    SkipDirectorySync,
    /// Frames enter the index once written, before their sync, so that a put of the same
    /// object answers [`Put::AlreadyPresent`] while the first copy still waits for its sync.
    IndexBeforeSync,
    /// Recovery cuts the last segment at its first damage, even when frames that verify
    /// follow it.
    CutAtFirstDamage,
}

/// What a put did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Put {
    /// The object is stored now, durably.
    Stored,
    /// The store held the object already, durably; nothing was written.
    AlreadyPresent,
}

/// An object, as a get returns it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored {
    /// The tag of its type (see [`ObjectType::tag`]).
    pub tag: u8,
    /// Its bytes, which hash to its id.
    pub bytes: Vec<u8>,
}

/// The size of a store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// The objects indexed.
    pub objects: u64,
    /// The segments.
    pub segments: u64,
    /// The bytes of all segments.
    pub bytes: u64,
}

/// A store of immutable objects in one directory: see the [crate documentation](crate).
///
/// Cheap to clone: clones share one store. When the last clone is dropped, the writer
/// task ends once it has written the puts sent before. [`SegStore::close`] stops the store
/// for every clone, and returns only once nothing more will be written.
pub struct SegStore<E: Env> {
    shared: Arc<Shared<E>>,
    queue: mpsc::UnboundedSender<Msg>,
    /// Whether it was opened for writing: one opened for reading has no writer.
    writable: bool,
}

impl<E: Env> Clone for SegStore<E> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            queue: self.queue.clone(),
            writable: self.writable,
        }
    }
}

impl<E: Env> fmt::Debug for SegStore<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SegStore")
            .field("dir", &self.shared.dir)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl<E: Env> SegStore<E> {
    /// Opens the store in `dir`, creating it if it is missing, and recovers what its
    /// segments hold (see the [crate documentation](crate#opening-and-recovery)). Give an
    /// absolute path: the entry of a directory in the working directory can't be made
    /// durable.
    ///
    /// Spawns the writer task with `tokio::spawn`, so it must run inside a tokio runtime.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] if the disk fails.
    pub async fn open(
        env: E,
        dir: &Path,
        options: Options,
    ) -> Result<(Self, Recovery), StoreError> {
        let recovered = recovery::recover(&env, dir, &options, Mode::Writing).await?;
        let shared = Arc::new(Shared::new(
            env,
            dir.to_path_buf(),
            options,
            recovered.state,
        ));
        let (queue, receiver) = mpsc::unbounded_channel();
        let writer = Writer::new(
            shared.clone(),
            receiver,
            recovered.active,
            recovered.next_number,
        );
        tokio::spawn(writer.run());
        let store = Self {
            shared,
            queue,
            writable: true,
        };
        Ok((store, recovered.report))
    }

    /// Opens the store in `dir` for reading only: indexes what its segments hold, and writes
    /// nothing, syncs nothing, and refuses every put with [`StoreError::ReadOnly`] (see the
    /// [crate documentation](crate#opening-and-recovery)).
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] if the disk fails, or `dir` is missing.
    pub async fn open_reading(
        env: E,
        dir: &Path,
        options: Options,
    ) -> Result<(Self, Recovery), StoreError> {
        let recovered = recovery::recover(&env, dir, &options, Mode::Reading).await?;
        let shared = Arc::new(Shared::new(
            env,
            dir.to_path_buf(),
            options,
            recovered.state,
        ));
        // No writer takes from the queue: a close finds it gone.
        let (queue, _) = mpsc::unbounded_channel();
        let store = Self {
            shared,
            queue,
            writable: false,
        };
        Ok((store, recovered.report))
    }

    /// Stores the object `id`, of the type whose tag is `tag`, whose bytes are `bytes`, and
    /// returns once it is durable.
    ///
    /// # Errors
    ///
    /// - [`StoreError::Poisoned`] if the store stopped after an earlier error;
    /// - [`StoreError::ReadOnly`] if it was opened for reading only;
    /// - [`StoreError::UnknownTag`], [`StoreError::TooLarge`] or [`StoreError::IdMismatch`]
    ///   if the object is refused, checked in this order. Nothing is written;
    /// - [`StoreError::Io`] if the disk fails: the store is poisoned. The object may or may
    ///   not be stored, as the next opening will tell;
    /// - [`StoreError::OutOfSegmentNumbers`] if no segment can be started: the store is
    ///   poisoned.
    pub async fn put(&self, id: Hash, tag: u8, bytes: &[u8]) -> Result<Put, StoreError> {
        if let Some(stopped) = self.shared.state().stopped() {
            return Err(stopped);
        }
        if !self.writable {
            return Err(StoreError::ReadOnly);
        }
        let ty = ObjectType::from_tag(tag).ok_or(StoreError::UnknownTag(tag))?;
        let too_large = || StoreError::TooLarge {
            len: bytes.len() as u64,
        };
        let raw_len = u32::try_from(bytes.len())
            .ok()
            .filter(|&len| len <= MAX_PAYLOAD_LEN)
            .ok_or_else(too_large)?;
        let actual = ty.hash(bytes);
        if actual != id {
            return Err(StoreError::IdMismatch { id, actual });
        }
        {
            let state = self.shared.state();
            if let Some(stopped) = state.stopped() {
                return Err(stopped);
            }
            if state.objects.contains_key(&id) {
                return Ok(Put::AlreadyPresent);
            }
        }
        let mut encoded = Vec::new();
        let frame = Frame {
            id,
            tag,
            codec: Codec::None,
            raw_len,
            payload: bytes,
        };
        frame::encode(&frame, &mut encoded).map_err(|_| too_large())?;
        let (answer, answered) = oneshot::channel();
        let request = Request {
            id,
            frame: encoded,
            answer,
        };
        if self.queue.send(Msg::Put(request)).is_err() {
            return Err(self.writer_gone());
        }
        answered.await.unwrap_or_else(|_| Err(self.writer_gone()))
    }

    /// The object `id`, if the store holds it.
    ///
    /// # Errors
    ///
    /// - [`StoreError::Poisoned`] if the store stopped after an earlier error;
    /// - [`StoreError::Corrupt`] if its frame fails its checks;
    /// - [`StoreError::Unsupported`] if the store holds it only in a frame this version
    ///   can't read;
    /// - [`StoreError::Io`] if the disk fails. The store is not poisoned.
    pub async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        let (location, file) = {
            let state = self.shared.state();
            if let Some(stopped) = state.stopped() {
                return Err(stopped);
            }
            let Some(&location) = state.objects.get(&id) else {
                return if state.foreign.contains(&id) {
                    Err(StoreError::Unsupported { id })
                } else {
                    Ok(None)
                };
            };
            (location, state.segments.get(&location.segment).cloned())
        };
        let corrupt = |why| StoreError::Corrupt {
            id,
            segment: location.segment,
            offset: location.offset,
            why,
        };
        // Every indexed frame's segment is open: a missing one would be a bug here.
        let file = file.ok_or_else(|| corrupt(Corruption::Truncated))?;
        let read = self
            .shared
            .env
            .blocking(move || read_object(&*file, id, location))
            .await;
        match read {
            Ok(stored) => Ok(Some(stored)),
            Err(ReadError::Io(error)) => Err(StoreError::io(error)),
            Err(ReadError::Corrupt(why)) => Err(corrupt(why)),
        }
    }

    /// Closes the store, for every clone: every later put and get fails with
    /// [`StoreError::Closed`], the puts sent before are written and answered, and the
    /// segment files are closed. Returns once nothing more will be written, so that another
    /// store may then open the directory. Closing again, or closing a store poisoned by an
    /// error, returns as soon as the writer has stopped.
    ///
    /// [`SegStore::contains`] and [`SegStore::stats`] go on answering from memory.
    pub async fn close(&self) {
        self.shared.state().closed = true;
        let (closed, done) = oneshot::channel();
        if self.queue.send(Msg::Close(closed)).is_ok() {
            // An error says that the writer stopped without answering: it is gone all the
            // same.
            let _ = done.await;
        }
        self.shared.state().segments.clear();
    }

    /// Whether the store holds the object `id`, durably, in a frame it can read. Reads
    /// memory only.
    pub fn contains(&self, id: Hash) -> bool {
        self.shared.state().objects.contains_key(&id)
    }

    /// The size of the store. Reads memory only.
    pub fn stats(&self) -> Stats {
        let state = self.shared.state();
        Stats {
            objects: state.objects.len() as u64,
            segments: state.segments.len() as u64,
            bytes: state.bytes,
        }
    }

    /// The error for a put that the writer can't take any more.
    fn writer_gone(&self) -> StoreError {
        self.shared.state().stopped().unwrap_or_else(|| {
            StoreError::Poisoned(Arc::new(StoreError::io(io::Error::other(
                "the writer task stopped",
            ))))
        })
    }
}

/// Why a frame couldn't be read.
enum ReadError {
    Io(io::Error),
    Corrupt(Corruption),
}

/// Reads and checks the frame of `id` at `location` of `file`.
fn read_object<F: File + ?Sized>(
    file: &F,
    id: Hash,
    location: Location,
) -> Result<Stored, ReadError> {
    let len =
        usize::try_from(location.len).map_err(|_| ReadError::Corrupt(Corruption::OtherFrame))?;
    let mut bytes = vec![0; len];
    match file.read_exact_at(&mut bytes, location.offset) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            return Err(ReadError::Corrupt(Corruption::Truncated));
        }
        Err(error) => return Err(ReadError::Io(error)),
    }
    let (frame, used) =
        frame::decode(&bytes).map_err(|error| ReadError::Corrupt(Corruption::Frame(error)))?;
    let ty = ObjectType::from_tag(frame.tag);
    let Some(ty) = ty.filter(|_| used == len && frame.id == id && frame.codec == Codec::None)
    else {
        return Err(ReadError::Corrupt(Corruption::OtherFrame));
    };
    if ty.hash(frame.payload) != id {
        return Err(ReadError::Corrupt(Corruption::Hash));
    }
    Ok(Stored {
        tag: frame.tag,
        bytes: frame.payload.to_vec(),
    })
}
