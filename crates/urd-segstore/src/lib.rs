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
//!   [`segment`] for names and headers). The payload is the object's bytes, whole or
//!   compressed with zstd: see [Compression](#compression).
//! - The **index** maps an id to the segment, offset and length of its frame. It is kept in
//!   a metadata store that the caller gives ([`Options::with_index`]), and in memory for the
//!   frames that follow its mark: see [The index](#the-index). Without one, it lives in
//!   memory only, and every opening rebuilds it by reading every segment.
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
//!   durable; a copy the index holds is read and checked first, and one that fails its
//!   checks is replaced by a new copy. A store that defers its syncs answers once the frame
//!   is written, and [`SegStore::sync`] makes it durable: see [Deferring the
//!   syncs](#deferring-the-syncs).
//! - [`SegStore::get`] reads the frame, checks its checksum, decompresses its payload if it
//!   is compressed, to exactly the length its header gives, checks that the bytes hash to
//!   the id, and only then returns them. A frame that fails any check is an error
//!   ([`StoreError::Corrupt`]), never data.
//! - [`SegStore::frame`] finds a frame as a get does and gives its bytes as the segment
//!   holds them, compressed or not, for a reader that sends objects on as they are stored:
//!   it checks the frame's checksum, type and codec, and that it is the frame of the id
//!   asked, but neither decompresses nor hashes its payload, which is its reader's part.
//! - [`SegStore::get`] and [`SegStore::contains`] look in memory first, then in the index;
//!   [`SegStore::contains_many`] does it for many ids at once, in one read of the index's
//!   store; [`SegStore::stats`] reads memory only. Many tasks may call at once, and reads never
//!   wait for appends, nor for the index's writes.
//! - **Fail-stop.** After any error from the disk while appending, syncing or starting a
//!   segment, the store is **poisoned**: every later put and get fails with
//!   [`StoreError::Poisoned`], until the store is opened again. After a failed sync nobody
//!   knows what the disk holds; recovery finds out. Reads that fail poison nothing.
//! - **Closing.** [`SegStore::close`] writes and answers the puts sent before it, refuses
//!   every later put and get with [`StoreError::Closed`], writes the entries of the frames
//!   past the index's mark, and returns only once nothing more will be written: then
//!   another store may open the directory, and the index's store be closed.
//!
//! # Compression
//!
//! A put compresses the object with zstd, at the level of its type
//! ([`Options::with_compression_of`]), or for a type without a level of its own at the
//! store's ([`Options::with_compression`], zstd's default level `3` unless told otherwise),
//! and writes the frame compressed ([`Codec::Zstd`]) if that saves at least an eighth of the
//! object's bytes, else whole, as earlier versions wrote every frame. So objects that don't
//! compress, already compressed or random, cost no decompression when they are read. The
//! object's id is the hash of its bytes whole, whatever its frame holds, and the frame's
//! checksum covers what is written.
//!
//! A level per type is there because types compress differently: the nodes of a tree are
//! mostly ids, which are random, and gain little at any level, while contents and
//! changesets gain much more. A store may then spend less time on the ones and keep the
//! level of the others.
//!
//! Each object is compressed alone: the likeness between objects, versions of one file say,
//! is not used. A small object is compressed on the caller's task, as its hash is; one larger
//! than 128 KiB in [`urd_env::Env::blocking`], so that the caller's thread does not stop for
//! long.
//!
//! Reading does not depend on the options: frames of both kinds read, whatever wrote them, a
//! store of an earlier version too, and a segment may hold both. A compressed payload is
//! decompressed into room for the length its header gives and no more, and refused if it
//! gives another length (see [`urd_types::frame::Frame::unpack`]); a header that claims more
//! than [`MAX_PAYLOAD_LEN`] is refused before anything is decompressed. [`SegStore::stats`]
//! gives the bytes the segments take and the bytes they would take with every object whole.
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
//! # Deferring the syncs
//!
//! A caller that makes many puts one after the other, and needs them durable only at some
//! point, opens the store with [`Options::with_defer`]. Then a group is written, and its
//! puts answered, with no sync: a get and a contains find each object as soon as its put is
//! answered, and a power cut may lose it. [`SegStore::sync`] makes durable every put
//! answered before it: it syncs the active segment, then the directory if the session made
//! a segment since the last sync, and only then hands their frames to the index. So an
//! entry is written only for a frame that is synced, never before: in every durable state of
//! the index's store, the mark is at or before the last sync. The rest keeps its rules:
//!
//! - a segment is synced before it is sealed, and its directory if the session made it, so
//!   that a sealed segment is durable to its end: the only syncs outside a sync call;
//! - a new segment's own sync and its directory's wait for the next sync call, or its seal;
//! - the close syncs what was written before it stops.
//!
//! [`SegStore::start`] starts the first segment ahead, and syncs it with its directory's
//! entry at once: a store made before its first put, as the store of a workspace's bubble,
//! so spares that put's sync the directory's.
//!
//! What was written after the last sync may be cut anywhere by a power cut, not only at its
//! end: a range that does not verify may be followed by frames that do. The rules of
//! recovery keep it safe as they are: only frames that verify count, such a segment is
//! sealed as it is, and nothing is lost that a sync made durable. Such a range is reported as
//! a damaged range, which it may not be: a write that was never synced.
//!
//! # The index
//!
//! Reading and hashing every segment at every opening costs a millisecond or so per MiB of
//! objects: more than the commands that open a store. So the index is kept in a
//! [`urd_meta::MetaBackend`] that the caller gives, under a prefix it chooses
//! ([`Index`]): a repository passes its own metadata store, whose transactions are already
//! made durable, and safe across crashes. It holds an **entry** per object (where its frame
//! is, or that the store holds it only in foreign frames), and a **state**: the layout's
//! version, the count of objects, and the **mark**, a segment and an offset. One rule holds
//! in every durable state of the metadata store:
//!
//! - every frame that verifies before the mark is indexed, at its first copy;
//! - every entry before the mark names a frame that was durable, and verified, when the
//!   entry was written;
//! - an entry at or past the mark is never trusted: a rebuild under way may have left it.
//!
//! Entries are written in the order of their frames, each transaction moving the mark to
//! the end of the frames it covers. **A put never waits for the index**: it is answered
//! once its frame is durable, and the frame waits for its entry in memory. The entries are
//! written in the background, after the frames they name are durable, never before: when
//! the store closes, when a segment is sealed, and when the frames waiting pass a bound
//! ([`Options::with_index_lag`], 64 MiB by default), so that an opening after a crash
//! scans about that much. A failure of the metadata store fails no put and poisons nothing:
//! the store writes no more entries until it is opened again, and the next opening scans
//! from the mark the index reached.
//!
//! Reads look in memory first (the frames past the mark), then in the index, and read the
//! frame and check it as before. So an opening no longer scans the segments before the
//! mark: damage there is found by the get that reads it ([`StoreError::Corrupt`]), as damage
//! that comes after an opening always was. A scrub that reads every segment is not part of
//! this crate yet.
//!
//! **An object stays in memory only until the index holds it.** Once the transaction that
//! writes its entry, and moves the index's mark past its frame, commits, the object leaves
//! memory and the store trusts the index up to that new mark, both under one lock: no
//! reader finds an object gone from memory while the mark still excludes its entry. From
//! then on a get, a contains or a put finds it through the index, as an object of an
//! earlier session; a put reads its frame and checks it before it answers that the object
//! is there. A rebuild's objects leave so too, once the index is cleared and the mark moves
//! past them. A store that writes no index keeps every object in memory until it is opened
//! again: one given no metadata store, one whose metadata store failed, and one open for
//! reading.
//!
//! # Opening, and recovery
//!
//! Recovery **never trusts position, only frames that verify**: a frame counts when it
//! decodes with a good checksum, a known type, a payload whole or compressed with zstd that
//! decompresses to the length its header gives, and bytes that hash to its id. Such a frame
//! *is* the object with that id, wherever it was found, so indexing it can never return
//! wrong data. The index is trusted only up to its mark, and only if the segments agree with
//! it. [`SegStore::open`]:
//!
//! 1. reads the index's state and the records of the segments its mark has passed;
//! 2. creates the directory if it is missing, and makes its entry durable, unless the index
//!    says that an earlier opening made it so;
//! 3. lists the segments: the files named exactly as [`segment::file_name`] names them.
//!    Anything else is left alone, and counted;
//! 4. removes the last segment if its creation didn't finish: it is shorter than its header,
//!    or holds only zeros. It can hold no frame;
//! 5. checks that the segments agree with the index: every segment the mark has passed is
//!    there, as long as it was then, with its last indexed frame where the index says; the
//!    mark's segment is there, at least as long as the mark, with the frame just before the
//!    mark (a header read each). A missing index, a state of another layout, a rebuild that
//!    did not finish, or segments that disagree make a **rebuild**: every segment is
//!    scanned, as without an index, then the index is cleared and written again, in the
//!    background. Clearing comes before the mark moves past anything, so that no stale
//!    entry is ever trusted;
//! 6. scans from the mark, through every later segment, with [`scan::scan`], and indexes
//!    every frame that verifies, in memory; an object found twice is indexed at its first
//!    copy. Where a frame doesn't verify, the scan searches forward for the frame magic, and
//!    goes on from the first frame that verifies there: the bytes skipped are a **damaged
//!    range**;
//! 7. decides the fate of the last segment:
//!    - it scanned clean to its end: it stays the active segment;
//!    - it ends with damage after which nothing verifies (a write cut short, a frame half
//!      written, a tail of zeros): that is a **torn tail**. It is cut at the end of the last
//!      frame, and the segment stays active;
//!    - damage is followed by frames that verify, or its header is damaged, or the index
//!      says that damage before its mark sealed it: nothing in it changes. It is sealed as
//!      it is, and the next put starts a new segment.
//!
//!    The last segment is synced if it holds anything past the mark, since after a process
//!    restart it may hold writes that were never synced, and the store is about to rely on
//!    them;
//! 8. leaves damage in sealed segments as it is, and reports what it scanned;
//! 9. syncs the directory, unless every segment is the mark's or before it and nothing was
//!    removed: the directory's entries of indexed segments are durable already. So is the
//!    entry of a segment that the index says was started, durably with its entry, before
//!    it took any frame the index holds ([`SegStore::start`]); and a directory that holds
//!    no segment, and lost none, has no entry to make durable.
//!
//! So after a clean close an opening writes nothing, syncs nothing, and reads no frame;
//! nor does one of a store started and never written, after a power cut too.
//!
//! It returns a [`Recovery`] report: what it made of the index, and why; segments, frames
//! scanned and objects indexed, bytes scanned and cut from a torn tail, each damaged range
//! left in place, and more. Recovery fails only if the disk fails: a failure of the
//! metadata store makes a rebuild. A segment whose header doesn't match its name (a flipped
//! byte, a file copied from elsewhere) is damage like any other: its frames still verify on
//! their own, and it is never written to again.
//!
//! [`SegStore::open_reading`] opens a store for reading only, for a command that writes
//! nothing: steps 1, 3, 5 and 6 alone. It makes no directory, removes no segment, cuts no
//! torn tail (its frames before the tail count, and the tail is reported as damage), syncs
//! nothing, writes nothing to the index, and answers every put with
//! [`StoreError::ReadOnly`]. An index that is missing or disagrees makes it scan every
//! segment in memory. What it indexes need not be durable: it answers no put that could
//! rely on it. The next open for writing repairs what it left, and writes the index.
//!
//! Frames whose checksum is good but that this version can't read (compressed with a
//! dictionary, or of a type it doesn't know) are **foreign**: the scan steps over them, so
//! that recovery never cuts away what a later version wrote, and a get of their id answers
//! [`StoreError::Unsupported`].
//!
//! **An entry the index marks foreign is not taken at its word.** The mark is the verdict of
//! the version that wrote it, which may read less than this one: a version that stored
//! every object whole, rebuilding the index of a store that a later version wrote, marks
//! foreign every frame compressed with zstd. So a get, a contains or a put of an id the
//! index holds only so reads the frame and checks it as any other: if this version reads
//! its codec and its bytes hash to the id, the object is there, and its location is kept
//! for the session. Only a frame this version can't read, or that fails its checks, leaves
//! the object [`StoreError::Unsupported`]. The entry itself stays as it is, until a rebuild
//! by a version that reads the frame writes it again. Until then the stats undercount: the
//! index's count of objects leaves out the objects of such entries, and what compression
//! saved in their frames was never added.
//!
//! # Known costs
//!
//! - A rebuild reads and hashes every segment, decompressing every compressed frame, and
//!   holds one whole segment in memory at a time. So does an opening for what follows the
//!   index's mark.
//! - **Memory**, in a store that writes an index, is bounded by what waits for the index,
//!   whatever a session writes:
//!   - the frames past the mark: at most the index lag ([`Options::with_index_lag`], 64 MiB
//!     of frames by default), and those that come while a transaction of the index is under
//!     way, at about 150 bytes each (its id and location, twice): about 60 MiB for objects
//!     of 100 bytes at the default lag, 10 MiB for objects of 1 KiB. While a transaction is
//!     under way, its writes take about as much again;
//!   - in a store that defers its syncs, the frames written since the last sync too: they
//!     wait for a sync, or a seal, before they wait for the index;
//!   - the locations the index gave, at most 65,536 (about 4 MiB);
//!   - in a session that wrote every entry it trusts, the filter of their ids: 4 MiB;
//!   - the ids held only in foreign frames, which wait for the index with their frames.
//!
//!   A store that writes no index keeps every object of the session in memory until it is
//!   opened again: one given no metadata store, one whose metadata store failed, and one
//!   open for reading.
//! - The first get, contains or put in a session of an object the index holds, of an
//!   earlier session or of this one, reads the index, through its store; the location it
//!   gives is kept in memory for the session, within the bound above. A put of such an
//!   object reads and hashes its frame too.
//! - A put of a new object reads the index first, to find it absent, once the store
//!   trusts any entry: in a session that opened with entries in the index, at every put.
//!   A session that rebuilds the index, or opens it holding none, trusts only entries it
//!   wrote itself: it keeps a filter of their ids, of fixed size, and reads the index only
//!   for an id the filter may hold, about one in 30,000 new ids at 300,000 ids written, one
//!   in 20 at 5,000,000.
//! - The search after damage may checksum up to a whole frame at each false start of the
//!   magic. It only runs after damage.
//! - Every segment stays open, for reads.
//! - A put hashes its bytes on the caller's task, and compresses a new object there too,
//!   up to 128 KiB: zstd at its default level takes a few hundred microseconds for that much.
//!   A get decompresses in the blocking pool, where it reads.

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

mod activity;
mod error;
mod index;
mod indexer;
mod recovery;
pub mod scan;
pub mod segment;
mod state;
mod writer;

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};
use urd_env::{Env, File, FileOf};
use urd_meta::MetaError;
use urd_types::Hash;
use urd_types::frame::{self, Codec, Frame, MAX_PAYLOAD_LEN};
use urd_types::object::ObjectType;

pub use activity::{Activity, IndexerDoing, WriterDoing};
pub use error::{Corruption, StoreError};
pub use index::{Disagreement, Index, Rebuild};
pub use recovery::{Damage, IndexOpen, Recovery};

use activity::Counts;
use indexer::Indexer;
use recovery::Mode;
use state::{Flush, Location, Mark, Prior, Shared};
use writer::{Msg, Request, Synced, Writer};

/// The options of a store.
#[derive(Clone, Debug)]
pub struct Options {
    segment_size: u64,
    index: Option<Index>,
    index_lag: u64,
    defer: bool,
    compression: Option<i32>,
    /// The levels of the types that have their own, by tag.
    levels: BTreeMap<u8, Option<i32>>,
    #[cfg(feature = "bugs")]
    bug: Bug,
}

impl Options {
    /// The default segment size: 1 GiB.
    pub const DEFAULT_SEGMENT_SIZE: u64 = 1 << 30;

    /// The default bound of the frames past the index's mark: 64 MiB.
    pub const DEFAULT_INDEX_LAG: u64 = 64 << 20;

    /// The default level of zstd that puts compress with: zstd's own default, `3`.
    pub const DEFAULT_ZSTD_LEVEL: i32 = 3;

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

    /// Keeps the index in `index`, so that an opening reads no segment after a clean close,
    /// and only what follows the index's mark after a crash: see the
    /// [crate documentation](crate#the-index). Without one, every opening scans every
    /// segment.
    #[must_use]
    pub fn with_index(mut self, index: Index) -> Self {
        self.index = Some(index);
        self
    }

    /// The index, if the store has one.
    pub fn index(&self) -> Option<&Index> {
        self.index.as_ref()
    }

    /// The bound of the frames past the index's mark: once the frames waiting for their
    /// entries pass this many bytes, their entries are written, in the background. So an
    /// opening after a crash scans about this much, and a segment more at most.
    #[must_use]
    pub fn with_index_lag(mut self, bytes: u64) -> Self {
        self.index_lag = bytes;
        self
    }

    /// The bound of the frames past the index's mark.
    pub fn index_lag(&self) -> u64 {
        self.index_lag
    }

    /// Whether the store defers its syncs: a put is answered once its group is written,
    /// before it is synced, and [`SegStore::sync`] (or a seal, or the close) syncs it. See
    /// [Deferring the syncs](crate#deferring-the-syncs). Off by default: a put is answered
    /// once durable.
    #[must_use]
    pub fn with_defer(mut self, defer: bool) -> Self {
        self.defer = defer;
        self
    }

    /// Whether the store defers its syncs.
    pub fn defers(&self) -> bool {
        self.defer
    }

    /// The level of zstd a put compresses an object with, from `-131072` (fastest) to `22`
    /// (smallest), or `None` to store every object whole; for the types without a level of
    /// their own ([`Options::with_compression_of`]). An object is stored compressed only if
    /// that saves at least an eighth of its bytes: see [Compression](crate#compression).
    /// [`Options::DEFAULT_ZSTD_LEVEL`] by default. Reads don't depend on it: a store reads
    /// frames of both kinds, whatever level wrote them.
    #[must_use]
    pub fn with_compression(mut self, level: Option<i32>) -> Self {
        self.compression = level;
        self
    }

    /// The level of zstd puts compress with, if they compress, for the types without a
    /// level of their own.
    pub fn compression(&self) -> Option<i32> {
        self.compression
    }

    /// The level of zstd a put compresses an object of type `ty` with, or `None` to store
    /// every object of that type whole, whatever the level of the other types
    /// ([`Options::with_compression`]). The last level given for a type holds. Reads don't
    /// depend on it.
    #[must_use]
    pub fn with_compression_of(mut self, ty: ObjectType, level: Option<i32>) -> Self {
        self.levels.insert(ty.tag(), level);
        self
    }

    /// The level of zstd puts compress an object of type `ty` with, if they compress it:
    /// the level of its type if it has one, else the store's.
    pub fn compression_of(&self, ty: ObjectType) -> Option<i32> {
        self.levels
            .get(&ty.tag())
            .copied()
            .unwrap_or(self.compression)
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
    /// Segments of 1 GiB, no index, a bound of 64 MiB for one, every put answered once
    /// durable, and objects of every type compressed at zstd's default level when that
    /// saves enough.
    fn default() -> Self {
        Self {
            segment_size: Self::DEFAULT_SEGMENT_SIZE,
            index: None,
            index_lag: Self::DEFAULT_INDEX_LAG,
            defer: false,
            compression: Some(Self::DEFAULT_ZSTD_LEVEL),
            levels: BTreeMap::new(),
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
    /// Frames wait for their entries once written, before their sync, and the indexer is
    /// asked to write them at once.
    EntriesBeforeDurable,
    /// The indexer moves the mark past the last frame it was given without writing that
    /// frame's entry.
    MarkPastUnindexed,
    /// A read trusts an entry of the index at or past the mark.
    TrustPastMark,
    /// A rebuild writes its entries without clearing the index first.
    RebuildWithoutClear,
    /// An opening trusts the index over segments shorter than its frames, or changed.
    TrustShorterSegment,
    /// A store open for reading writes the index when it closes.
    ReaderWrites,
    /// A put waits for the entry of its frame to be written before it answers.
    PutWaitsForIndex,
    /// In a store that defers its syncs, frames wait for their entries once written, before
    /// they are synced: an entry may name a frame that a power cut then loses.
    PendingBeforeSync,
    /// In a store that defers its syncs, the sync skips the directory of a segment the
    /// session created.
    SyncSkipsDirectory,
    /// In a store that defers its syncs, a segment is sealed without its sync.
    SealWithoutSync,
    /// In a store that defers its syncs, the index says a new segment was started as soon
    /// as it is created, before the sync that makes it and its directory's entry durable.
    StartedBeforeSync,
    /// An opening fails, as damage, where the last segment holds a range that does not
    /// verify followed by frames that do: what a write never synced may leave.
    FailOnDamage,
    /// Objects leave memory once the indexer takes their frames, before the transaction
    /// that writes their entries commits.
    LeaveBeforeCommit,
    /// Objects leave memory once their entries commit, and the mark stays where it was.
    MarkNotLifted,
    /// The mark is lifted only after the objects leave memory: when the indexer is next
    /// asked to write, with other tasks running in between.
    MarkLiftedLate,
    /// The count of the objects the index holds grows by every object that leaves memory,
    /// even one the index counted already.
    CountLeftTwice,
    /// A rebuild's objects leave memory, and the mark moves, before the index is cleared.
    RebuildLeavesEarly,
    /// A put looks for its object in memory only: one that left memory is written again.
    RePutWithoutIndex,
    /// Objects leave memory even when the transaction that would write their entries
    /// fails.
    DropOnFailure,
    /// A put that found its object absent from the index relies on it, though objects left
    /// memory for the index since.
    StaleAbsent,
    /// The indexer looks for earlier copies only before the mark the index had when the
    /// store opened.
    IndexerTrustsOpenMark,
    /// A location the index gave stays in memory when a later copy of the object leaves
    /// memory for the index.
    LookedUpKept,
    /// The store keeps the filter of the ids it wrote though the index held entries of an
    /// earlier session, and takes an id the filter lacks for absent.
    OwnIdsOverOthers,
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

/// What a store holds in memory, counted: for the tests that check that it stays bounded
/// (feature `counts`, for tests only).
#[cfg(feature = "counts")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Held {
    /// The objects whose frame's location is held in memory.
    pub objects: usize,
    /// The ids held only in foreign frames, in memory.
    pub foreign: usize,
    /// The locations the index gave, kept for the session.
    pub looked_up: usize,
    /// The frames and ends of segments waiting for the index.
    pub pending: usize,
    /// The puts answered [`Put::AlreadyPresent`] once the frame the index names was read and
    /// checked.
    pub checked_puts: u64,
    /// The bytes of all the entries above, each counted at its size, without what the maps
    /// themselves take around them; and of the filter of the ids the session wrote, once
    /// made (4 MiB).
    pub bytes: usize,
}

/// The size of a store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// The objects indexed.
    pub objects: u64,
    /// The segments.
    pub segments: u64,
    /// The bytes of all segments: what the store takes on the disk.
    pub bytes: u64,
    /// The bytes the segments would take with every object stored whole: `bytes`, and what
    /// compression saved in every frame that verifies, later copies of an object included.
    /// So `whole / bytes` is what compression gains. After an earlier version rebuilt the
    /// index of a store this one wrote, it leaves out what the frames compressed before
    /// that index's mark saved, until a rebuild by this version: see
    /// [Opening, and recovery](crate#opening-and-recovery).
    pub whole: u64,
}

/// A store of immutable objects in one directory: see the [crate documentation](crate).
///
/// Cheap to clone: clones share one store. When the last clone is dropped, the writer
/// task ends once it has written the puts sent before. [`SegStore::close`] stops the store
/// for every clone, and returns only once nothing more will be written.
pub struct SegStore<E: Env> {
    shared: Arc<Shared<E>>,
    queue: mpsc::UnboundedSender<Msg>,
    /// The queue of the indexer, if the store writes an index.
    indexer: Option<mpsc::UnboundedSender<Flush>>,
    /// Whether it was opened for writing: one opened for reading has no writer.
    writable: bool,
}

impl<E: Env> Clone for SegStore<E> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            queue: self.queue.clone(),
            indexer: self.indexer.clone(),
            writable: self.writable,
        }
    }
}

/// Where the index says an object is, or that it holds it only in a frame marked foreign,
/// and where that frame is.
enum Lookup {
    At(Location),
    /// An entry marked foreign: by this version, or by an earlier one that could read less.
    /// Its frame is read and checked before anyone relies on it: see
    /// [`SegStore::readable_foreign`].
    Foreign(Location),
    Absent,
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
    /// Spawns the writer task, and the indexer's with an index, with `tokio::spawn`, so it
    /// must run inside a tokio runtime.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] if the disk fails. A failure of the index's store fails nothing:
    /// the opening scans every segment.
    pub async fn open(
        env: E,
        dir: &Path,
        options: Options,
    ) -> Result<(Self, Recovery), StoreError> {
        let recovered = recovery::recover(&env, dir, &options, Mode::Writing).await?;
        let index = options.index.clone();
        let shared = Arc::new(Shared::new(
            env,
            dir.to_path_buf(),
            options,
            recovered.state,
        ));
        let indexer = match (index, recovered.indexer) {
            (Some(index), Some(start)) => {
                let (indexer, receiver) = mpsc::unbounded_channel();
                shared.counts.indexer(IndexerDoing::Idle);
                tokio::spawn(Indexer::new(shared.clone(), index, receiver, start).run());
                Some(indexer)
            }
            _ => None,
        };
        let (queue, receiver) = mpsc::unbounded_channel();
        let writer = Writer::new(shared.clone(), receiver, recovered.writer, indexer.clone());
        shared.counts.writer(WriterDoing::Idle);
        tokio::spawn(writer.run());
        if shared.flush_due() {
            // What the opening scanned passes the bound already.
            state::flush(indexer.as_ref());
        }
        let store = Self {
            shared,
            queue,
            indexer,
            writable: true,
        };
        Ok((store, recovered.report))
    }

    /// Opens the store in `dir` for reading only: reads the index, scans what follows its
    /// mark, and writes nothing, syncs nothing, not even to the index, and refuses every put
    /// with [`StoreError::ReadOnly`] (see the
    /// [crate documentation](crate#opening-and-recovery)). The index's store may be open for
    /// reading only.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] if the disk fails, or `dir` is missing.
    pub async fn open_reading(
        env: E,
        dir: &Path,
        options: Options,
    ) -> Result<(Self, Recovery), StoreError> {
        let mut recovered = recovery::recover(&env, dir, &options, Mode::Reading).await?;
        let index = options.index.clone();
        let writes = planted!(options, ReaderWrites);
        if !writes {
            recovered.state.pending.clear();
        }
        let shared = Arc::new(Shared::new(
            env,
            dir.to_path_buf(),
            options,
            recovered.state,
        ));
        // The deliberate bug that has a reader write the index.
        let indexer = match index.filter(|_| writes) {
            Some(index) => {
                let (indexer, receiver) = mpsc::unbounded_channel();
                let start = indexer::Start {
                    written: index::State::EMPTY,
                    rebuild: true,
                    sealed: None,
                };
                shared.counts.indexer(IndexerDoing::Idle);
                tokio::spawn(Indexer::new(shared.clone(), index, receiver, start).run());
                Some(indexer)
            }
            None => None,
        };
        // No writer takes from the queue: a close finds it gone.
        let (queue, _) = mpsc::unbounded_channel();
        let store = Self {
            shared,
            queue,
            indexer,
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
        let (ty, raw_len) = self.checked_put(id, tag, bytes)?;
        let Some(prior) = self.prior(id).await? else {
            return Ok(Put::AlreadyPresent);
        };
        let (frame, saved) = self.encoded(ty, id, raw_len, bytes).await?;
        self.append(id, frame, saved, prior).await
    }

    /// Stores the object `id`, of the type whose tag is `tag`, whose bytes are `bytes`, as
    /// [`put`](Self::put) does; `frame` is a frame of it as another store holds it, for a
    /// writer that received the object that way. If `frame` is one whole frame of the
    /// object, compressed with a codec this version reads into fewer bytes than the
    /// object's, it is written as it is, and the object is not compressed again. Any other
    /// frame is not kept: one that is not compressed, or saves nothing, as the store's
    /// options may compress the object better; and one that fails a check, as no frame is
    /// written unless it gives back `bytes`. The object is then stored as `put` stores it.
    ///
    /// # Errors
    ///
    /// Those of [`put`](Self::put), checked on `bytes` in the same order. A frame that is
    /// not kept is no error.
    pub async fn put_frame(
        &self,
        id: Hash,
        tag: u8,
        bytes: &[u8],
        frame: Vec<u8>,
    ) -> Result<Put, StoreError> {
        let (ty, raw_len) = self.checked_put(id, tag, bytes)?;
        let Some(prior) = self.prior(id).await? else {
            return Ok(Put::AlreadyPresent);
        };
        let (frame, saved) = match kept(&frame, id, tag, bytes) {
            Some(payload_len) => (frame, (bytes.len() - payload_len) as u64),
            None => self.encoded(ty, id, raw_len, bytes).await?,
        };
        self.append(id, frame, saved, prior).await
    }

    /// The checks of a put, in their order: the store's state, the object's type, its
    /// length and its id. Gives its type and length.
    fn checked_put(
        &self,
        id: Hash,
        tag: u8,
        bytes: &[u8],
    ) -> Result<(ObjectType, u32), StoreError> {
        if let Some(stopped) = self.shared.state().stopped() {
            return Err(stopped);
        }
        if !self.writable {
            return Err(StoreError::ReadOnly);
        }
        let ty = ObjectType::from_tag(tag).ok_or(StoreError::UnknownTag(tag))?;
        let raw_len = u32::try_from(bytes.len())
            .ok()
            .filter(|&len| len <= MAX_PAYLOAD_LEN)
            .ok_or(StoreError::TooLarge {
                len: bytes.len() as u64,
            })?;
        let actual = ty.hash(bytes);
        if actual != id {
            return Err(StoreError::IdMismatch { id, actual });
        }
        Ok((ty, raw_len))
    }

    /// What a put of `id` finds before it writes: `None` if the store holds the object, so
    /// that the put writes nothing, else what the write replaces.
    async fn prior(&self, id: Hash) -> Result<Option<Prior>, StoreError> {
        {
            let state = self.shared.state();
            if let Some(stopped) = state.stopped() {
                return Err(stopped);
            }
            if state.objects.contains_key(&id) {
                return Ok(None);
            }
        }
        // What the index holds before its mark is durable: a put of it writes nothing, once
        // its frame is read and checked, as no opening checks it any more; so is an object
        // of this session that left memory for the index. A copy that fails its checks is
        // replaced: the new frame's entry takes its place. If the index can't tell, the
        // frame is written all the same, and the indexer looks again before it writes the
        // entry.
        let looked = if planted!(self.shared.options, RePutWithoutIndex) {
            Ok((Lookup::Absent, self.shared.state().trusted))
        } else {
            self.lookup(id).await
        };
        Ok(Some(match looked {
            Ok((Lookup::At(location), _)) => {
                if self.verifies(id, location).await {
                    #[cfg(feature = "counts")]
                    self.shared
                        .checked_puts
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return Ok(None);
                }
                Prior::Replaced
            }
            Ok((Lookup::Foreign(at), below)) => {
                if self.readable_foreign(id, at, below).await {
                    #[cfg(feature = "counts")]
                    self.shared
                        .checked_puts
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return Ok(None);
                }
                Prior::Absent(below)
            }
            Ok((Lookup::Absent, below)) => Prior::Absent(below),
            Err(_) => Prior::Unknown,
        }))
    }

    /// The frame the store writes of the object `id` of type `ty`, whose bytes are
    /// `bytes`, of length `raw_len`, compressed as its options say; and the bytes its
    /// compression saves.
    async fn encoded(
        &self,
        ty: ObjectType,
        id: Hash,
        raw_len: u32,
        bytes: &[u8],
    ) -> Result<(Vec<u8>, u64), StoreError> {
        let compressed = self.compress(ty, bytes).await;
        let (codec, payload) = match &compressed {
            Some(payload) => (Codec::Zstd, payload.as_slice()),
            None => (Codec::None, bytes),
        };
        let mut encoded = Vec::new();
        let frame = Frame {
            id,
            tag: ty.tag(),
            codec,
            raw_len,
            payload,
        };
        frame::encode(&frame, &mut encoded).map_err(|_| StoreError::TooLarge {
            len: bytes.len() as u64,
        })?;
        Ok((encoded, (bytes.len() - payload.len()) as u64))
    }

    /// Hands `frame`, the frame of `id`, to the writer, and waits until it is durable.
    async fn append(
        &self,
        id: Hash,
        frame: Vec<u8>,
        saved: u64,
        prior: Prior,
    ) -> Result<Put, StoreError> {
        let (answer, answered) = oneshot::channel();
        let request = Request {
            id,
            frame,
            saved,
            prior,
            answer,
        };
        let counts = &self.shared.counts;
        Counts::add(&counts.puts_sent);
        if self.queue.send(Msg::Put(request)).is_err() {
            return Err(self.writer_gone());
        }
        let answer = answered.await.unwrap_or_else(|_| Err(self.writer_gone()));
        Counts::add(&counts.puts_answered);
        if planted!(self.shared.options, PutWaitsForIndex)
            && let Some(indexer) = &self.indexer
        {
            let (written, wait) = oneshot::channel();
            if indexer.send(Flush::Tell(written)).is_ok() {
                let _ = wait.await;
            }
        }
        answer
    }

    /// The payload of `bytes`, an object of type `ty`, compressed at the level the options
    /// give its type, if they compress it and that saves at least an eighth of them. On the
    /// caller's task, as the hash; in the blocking pool for an object larger than
    /// [`COMPRESSED_HERE`].
    async fn compress(&self, ty: ObjectType, bytes: &[u8]) -> Option<Vec<u8>> {
        let level = self.shared.options.compression_of(ty)?;
        let limit = bytes.len() - bytes.len().div_ceil(MIN_SAVING);
        if bytes.len() <= COMPRESSED_HERE {
            return frame::compress(bytes, level, limit);
        }
        let bytes = bytes.to_vec();
        self.shared
            .env
            .blocking(move || frame::compress(&bytes, level, limit))
            .await
    }

    /// Whether the frame at `at`, which the index marks foreign below the mark `trusted`, is
    /// the object `id` in a frame this version reads, and verifies. The mark is the
    /// verdict of the version that wrote the entry: an earlier version that rebuilt the
    /// index of a store a later one wrote marks foreign every frame compressed with zstd. If
    /// the frame verifies, its location is kept for the session, as one the index gave, so
    /// that the next lookup of `id` finds it at once. The entry stays as it is.
    async fn readable_foreign(&self, id: Hash, at: Location, trusted: Mark) -> bool {
        if !self.verifies(id, at).await {
            return false;
        }
        self.keep_looked_up(id, at, trusted);
        true
    }

    /// Keeps `at`, which the index gave for `id` below the mark `trusted`, for the session:
    /// only if no transaction committed since the index was read, since one may have
    /// replaced the entry, and its objects left memory, their locations with them.
    fn keep_looked_up(&self, id: Hash, at: Location, trusted: Mark) {
        let mut state = self.shared.state();
        if state.trusted == trusted {
            if state.looked_up.len() >= state::LOOKED_UP {
                state.looked_up.clear();
            }
            state.looked_up.insert(id, at);
        }
    }

    /// Whether the frame at `location` is the object `id`, and it verifies.
    async fn verifies(&self, id: Hash, location: Location) -> bool {
        let file = self.shared.state().segments.get(&location.segment).cloned();
        let Some(file) = file else {
            return false;
        };
        self.shared
            .env
            .blocking(move || read_object(&*file, id, location).is_ok())
            .await
    }

    /// What the index says of `id`, trusted only below the mark the store trusts, and that
    /// mark: every later frame is in memory. Asks nothing of the index when it holds
    /// nothing trusted.
    ///
    /// The caller looked in memory first: an object that left memory since did so with the
    /// mark moved past it, under the lock this reads the mark under, so the index answers
    /// for it.
    async fn lookup(&self, id: Hash) -> Result<(Lookup, Mark), StoreError> {
        let (trusted, kept, not_written) = {
            let state = self.shared.state();
            let not_written = state.own_ids.as_ref().is_some_and(|own| !own.may_hold(&id));
            (
                state.trusted,
                state.looked_up.get(&id).copied(),
                not_written,
            )
        };
        if let Some(location) = kept {
            return Ok((Lookup::At(location), trusted));
        }
        let trust_any = planted!(self.shared.options, TrustPastMark);
        let Some(index) = &self.shared.index else {
            return Ok((Lookup::Absent, trusted));
        };
        // Nothing trusted, or the session wrote every entry it trusts and never this id.
        if (trusted == Mark::NONE || not_written) && !trust_any {
            return Ok((Lookup::Absent, trusted));
        }
        let found = match index.lookup(id).await.map_err(index_failed)? {
            Some(found) if found.foreign && (found.at.before(trusted) || trust_any) => {
                Lookup::Foreign(found.at)
            }
            Some(found) if found.at.before(trusted) => {
                self.keep_looked_up(id, found.at, trusted);
                Lookup::At(found.at)
            }
            Some(found) if trust_any => Lookup::At(found.at),
            _ => Lookup::Absent,
        };
        Ok((found, trusted))
    }

    /// The object `id`, if the store holds it.
    ///
    /// # Errors
    ///
    /// - [`StoreError::Poisoned`] if the store stopped after an earlier error;
    /// - [`StoreError::Corrupt`] if its frame fails its checks;
    /// - [`StoreError::Unsupported`] if the store holds it only in a frame this version
    ///   can't read;
    /// - [`StoreError::Io`] if the disk fails, or the index's store. The store is not
    ///   poisoned.
    pub async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        self.read(id, read_object).await
    }

    /// The frame of the object `id`, as its segment holds it, compressed or not, if the
    /// store holds the object: for a reader that sends objects on as they are stored, and
    /// leaves their decompression to whoever reads them last.
    ///
    /// The frame is found as [`SegStore::get`] finds it, and checked as far as a store can
    /// without reading the object: it decodes whole, with a good checksum, a known type and
    /// a payload this version reads, and it is the frame of `id`. Its payload is neither
    /// decompressed nor hashed: whoever reads the object checks that its bytes hash to
    /// `id`.
    ///
    /// # Errors
    ///
    /// As [`SegStore::get`]: [`StoreError::Corrupt`] if the frame fails the checks above.
    pub async fn frame(&self, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.read(id, read_frame).await
    }

    /// What `read` gives of the frame of `id`, found in memory or in the index.
    async fn read<T: Send + 'static>(
        &self,
        id: Hash,
        read: fn(&FileOf<E>, Hash, Location) -> Result<T, ReadError>,
    ) -> Result<Option<T>, StoreError> {
        let (in_memory, foreign) = {
            let state = self.shared.state();
            if let Some(stopped) = state.stopped() {
                return Err(stopped);
            }
            (state.objects.get(&id).copied(), state.foreign.contains(&id))
        };
        let location = match in_memory {
            Some(location) => location,
            None => match self.lookup(id).await? {
                (Lookup::At(location), _) => location,
                (Lookup::Foreign(at), trusted) => {
                    if !self.readable_foreign(id, at, trusted).await {
                        return Err(StoreError::Unsupported { id });
                    }
                    at
                }
                (Lookup::Absent, _) if foreign => return Err(StoreError::Unsupported { id }),
                (Lookup::Absent, _) => return Ok(None),
            },
        };
        let file = {
            let state = self.shared.state();
            if let Some(stopped) = state.stopped() {
                return Err(stopped);
            }
            state.segments.get(&location.segment).cloned()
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
            .blocking(move || read(&*file, id, location))
            .await;
        match read {
            Ok(read) => Ok(Some(read)),
            Err(ReadError::Io(error)) => Err(StoreError::io(error)),
            Err(ReadError::Corrupt(why)) => Err(corrupt(why)),
        }
    }

    /// Closes the store, for every clone: every later put and get fails with
    /// [`StoreError::Closed`], the puts sent before are written and answered, the entries of
    /// the frames past the index's mark are written, and the segment files are closed.
    /// Returns once nothing more will be written, to the segments or to the index, so that
    /// another store may then open the directory, and the index's store be closed. Closing
    /// again, or closing a store poisoned by an error, returns as soon as the writer and the
    /// indexer have stopped: a store poisoned writes nothing more to its index.
    ///
    /// [`SegStore::contains`] and [`SegStore::stats`] go on answering, from memory and
    /// from the index while its store is open.
    pub async fn close(&self) {
        self.shared.state().closed = true;
        let (closed, done) = oneshot::channel();
        if self.queue.send(Msg::Close(closed)).is_ok() {
            // An error says that the writer stopped without answering: it is gone all the
            // same.
            let _ = done.await;
        }
        if let Some(indexer) = &self.indexer {
            let (closed, done) = oneshot::channel();
            if indexer.send(Flush::Close(closed)).is_ok() {
                // An error says that the indexer stopped: it writes nothing more.
                let _ = done.await;
            }
        }
        self.shared.state().segments.clear();
    }

    /// Starts the segment the next put writes to, if none is active, and makes it durable
    /// with its directory's entry, then syncs as [`SegStore::sync`] does: a store made ahead
    /// of its first put, as the store of a workspace's bubble is when the workspace is
    /// made, so spares the first sync after that put the directory's. With a segment active
    /// already, it is a sync. In a store open for reading, it does nothing.
    ///
    /// In a store with an index that holds no frame yet, the index's state then says so:
    /// the segment is durable, with its entry. So the store opens again, after a restart,
    /// syncing nothing, as after a clean close.
    ///
    /// A power cut before it returns leaves the segment whole, or none: a segment whose
    /// header is not whole is removed at the next opening.
    ///
    /// # Errors
    ///
    /// As [`SegStore::sync`].
    pub async fn start(&self) -> Result<(), StoreError> {
        self.sync_by(Msg::Start).await
    }

    /// Makes every put answered before it durable, and has the index take the entries of
    /// their frames: in a store that defers its syncs, it syncs the active segment if it
    /// holds writes not synced, then the directory if the session made a segment since, then
    /// hands the frames to the indexer and waits for their entries to be written to the
    /// index's store. With nothing written since, it syncs nothing. Puts sent after it wait
    /// until it is done. See [Deferring the syncs](crate#deferring-the-syncs).
    ///
    /// In a store that does not defer, every put answered is durable already: it only waits
    /// for the entries. In a store open for reading, it does nothing.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] if the disk fails, which poisons the store: the puts since the last
    /// sync may or may not be durable, as the next opening finds. [`StoreError::Poisoned`] or
    /// [`StoreError::Closed`] if the store stopped before. A failure of the index's store
    /// fails nothing, as for a put.
    pub async fn sync(&self) -> Result<(), StoreError> {
        self.sync_by(Msg::Sync).await
    }

    /// [`SegStore::sync`], asking the writer with the message `ask` makes of its answer.
    async fn sync_by(&self, ask: fn(Synced) -> Msg) -> Result<(), StoreError> {
        if !self.sync_writer(ask).await? {
            return Ok(());
        }
        if let Some(indexer) = &self.indexer {
            let (written, wait) = oneshot::channel();
            if indexer.send(Flush::Tell(written)).is_ok() {
                // An error says the indexer stopped: it writes nothing more.
                let _ = wait.await;
            }
        }
        Counts::add(&self.shared.counts.syncs_answered);
        Ok(())
    }

    /// Makes every put answered before it durable, as [`SegStore::sync`] does, without
    /// waiting for the index to take the entries of their frames: for a caller whose index's
    /// store waits on this very sync, as a log that syncs the objects before its entries
    /// does. The index takes the entries later, and an opening finds the frames after its
    /// mark (see [Opening, and recovery](crate#opening-and-recovery)).
    ///
    /// # Errors
    ///
    /// As for [`SegStore::sync`].
    pub async fn sync_segments(&self) -> Result<(), StoreError> {
        if self.sync_writer(Msg::Sync).await? {
            Counts::add(&self.shared.counts.syncs_answered);
        }
        Ok(())
    }

    /// Has the writer sync what it wrote, asking it with the message `ask` makes of its
    /// answer; says whether it was asked, which a store open for reading never is.
    async fn sync_writer(&self, ask: fn(Synced) -> Msg) -> Result<bool, StoreError> {
        if let Some(stopped) = self.shared.state().stopped() {
            return Err(stopped);
        }
        if !self.writable {
            return Ok(false);
        }
        Counts::add(&self.shared.counts.syncs_asked);
        let (done, synced) = oneshot::channel();
        if self.queue.send(ask(done)).is_err() {
            return Err(self.writer_gone());
        }
        synced.await.unwrap_or_else(|_| Err(self.writer_gone()))?;
        Ok(true)
    }

    /// What the writer and the indexer were asked and did, and what each waits on: for a
    /// caller that wants to say why the store stopped answering. Reads memory only.
    pub fn activity(&self) -> Activity {
        let waiting = self.shared.state().pending.len() as u64;
        self.shared.counts.activity(waiting)
    }

    /// Whether the store holds the object `id`, durably, in a frame it can read. Reads
    /// memory, then the index; and the frame, if the index marks it foreign (see
    /// [Opening, and recovery](crate#opening-and-recovery)).
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] if the index's store fails.
    pub async fn contains(&self, id: Hash) -> Result<bool, StoreError> {
        if self.shared.state().objects.contains_key(&id) {
            return Ok(true);
        }
        Ok(match self.lookup(id).await? {
            (Lookup::At(_), _) => true,
            (Lookup::Foreign(at), trusted) => self.readable_foreign(id, at, trusted).await,
            (Lookup::Absent, _) => false,
        })
    }

    /// Whether the store holds each of `ids`, in the order given: for each, what
    /// [`SegStore::contains`] says. Memory first, for all of them under one lock; then the
    /// index, for those it may hold, in one read of its store for every
    /// [`CONTAINS_READ`] of them ([`urd_meta::MetaBackend::get_many`]), where a lookup of
    /// each would make one read of each.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] if the index's store fails.
    pub async fn contains_many(&self, ids: &[Hash]) -> Result<Vec<bool>, StoreError> {
        let trust_any = planted!(self.shared.options, TrustPastMark);
        let mut held = vec![false; ids.len()];
        // Those the index may hold: by their place in `ids`.
        let mut asked = Vec::new();
        // One look at memory, and at the mark, for all: an object that left memory before it
        // did so with the mark moved past it, so the index answers for it.
        let trusted = {
            let state = self.shared.state();
            for (at, id) in ids.iter().enumerate() {
                if state.objects.contains_key(id) || state.looked_up.contains_key(id) {
                    held[at] = true;
                    continue;
                }
                // Nothing trusted, or the session wrote every entry it trusts and never this id.
                let not_written = state.own_ids.as_ref().is_some_and(|own| !own.may_hold(id));
                if (state.trusted == Mark::NONE || not_written) && !trust_any {
                    continue;
                }
                asked.push(at);
            }
            state.trusted
        };
        let Some(index) = &self.shared.index else {
            return Ok(held);
        };
        for chunk in asked.chunks(CONTAINS_READ) {
            let chunk_ids: Vec<Hash> = chunk.iter().map(|&at| ids[at]).collect();
            let found = index.lookup_many(&chunk_ids).await.map_err(index_failed)?;
            for ((&at, id), found) in chunk.iter().zip(chunk_ids).zip(found) {
                held[at] = match found {
                    Some(found) if found.foreign && (found.at.before(trusted) || trust_any) => {
                        self.readable_foreign(id, found.at, trusted).await
                    }
                    Some(found) if found.at.before(trusted) => {
                        self.keep_looked_up(id, found.at, trusted);
                        true
                    }
                    Some(_) => trust_any,
                    None => false,
                };
            }
        }
        Ok(held)
    }

    /// The ids of the objects the store holds in a frame it reads, between `start` and
    /// `end`, in their order: at most `limit` of them, with where to go on. For a reader
    /// that walks what a store holds, by ranges of ids, as a comparison of two stores does.
    ///
    /// It takes the objects in memory and the store's trusted mark together, under one
    /// lock, then reads the index's entries before that mark: an object that leaves memory
    /// meanwhile does so with the mark moved past its entry, and is among those taken from
    /// memory. So the listing holds every object the store held when it began, in that
    /// range, and none it did not hold by its end. An entry the index marks foreign, and an
    /// id held only in foreign frames, are left out: a get of them fails. So is an entry at
    /// or past the mark, which a transaction of an earlier session may have left.
    ///
    /// # Errors
    ///
    /// [`StoreError::Poisoned`] or [`StoreError::Closed`] if the store stopped;
    /// [`StoreError::Io`] if the index's store fails.
    pub async fn ids(
        &self,
        start: std::ops::Bound<Hash>,
        end: std::ops::Bound<Hash>,
        limit: usize,
    ) -> Result<Listed, StoreError> {
        let limit = limit.max(1);
        let (in_memory, trusted) = {
            let state = self.shared.state();
            if let Some(stopped) = state.stopped() {
                return Err(stopped);
            }
            let ids: Vec<Hash> = state
                .objects
                .range((start, end))
                .map(|(id, _)| *id)
                .take(limit)
                .collect();
            (ids, state.trusted)
        };
        // Where each source stops short of the end of the range, if it does.
        let memory_cut = (in_memory.len() == limit).then(|| in_memory[limit - 1]);
        let (indexed, index_cut) = match &self.shared.index {
            Some(index) if trusted != Mark::NONE => {
                let page = index
                    .entries(start, end, limit)
                    .await
                    .map_err(index_failed)?;
                let cut = (page.len() == limit).then(|| page[limit - 1].0);
                let trusted_ids = page
                    .into_iter()
                    .filter(|(_, found)| !found.foreign && found.at.before(trusted))
                    .map(|(id, _)| id);
                (trusted_ids.collect(), cut)
            }
            _ => (Vec::new(), None),
        };
        Ok(merged(in_memory, indexed, memory_cut, index_cut, limit))
    }

    /// The size of the store. Reads memory only: the count of the objects the index holds
    /// below its mark, as its last transaction wrote it (or as the store found it when it
    /// opened), and the objects in memory. An object that the index holds and that was
    /// found again past the mark, by an opening after a crash, counts twice until the
    /// index's next transaction. An object the index marks foreign is not counted, even one
    /// this version reads in a frame an earlier version marked so; nor is what its frame
    /// saved.
    pub fn stats(&self) -> Stats {
        let state = self.shared.state();
        Stats {
            objects: state.object_count(),
            segments: state.segments.len() as u64,
            bytes: state.bytes,
            whole: state.bytes + state.saved,
        }
    }

    /// What the store holds in memory, counted (feature `counts`, for tests only).
    #[cfg(feature = "counts")]
    pub fn held(&self) -> Held {
        use std::mem::size_of;
        let state = self.shared.state();
        let location = size_of::<(Hash, Location)>();
        Held {
            objects: state.objects.len(),
            foreign: state.foreign.len(),
            looked_up: state.looked_up.len(),
            pending: state.pending.len(),
            checked_puts: self
                .shared
                .checked_puts
                .load(std::sync::atomic::Ordering::Relaxed),
            bytes: (state.objects.len() + state.looked_up.len()) * location
                + state.foreign.len() * size_of::<Hash>()
                + state.pending.len() * size_of::<state::Item>()
                + state.own_ids.as_ref().map_or(0, state::OwnIds::bytes),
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

/// What [`SegStore::ids`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listed {
    /// The ids of the objects found, in their order.
    pub ids: Vec<Hash>,
    /// Where the listing stopped short of the end of its range, if it did: the ids after
    /// this one are yet to list.
    pub next: Option<Hash>,
}

/// The ids of `in_memory` and of `indexed`, each in order, as one list in order, each id
/// once, cut where one of them stopped short of the end of the range (`memory_cut`,
/// `index_cut`), and at `limit`.
fn merged(
    in_memory: Vec<Hash>,
    indexed: Vec<Hash>,
    memory_cut: Option<Hash>,
    index_cut: Option<Hash>,
    limit: usize,
) -> Listed {
    let cut = match (memory_cut, index_cut) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (one, other) => one.or(other),
    };
    let mut ids: Vec<Hash> = in_memory
        .into_iter()
        .chain(indexed)
        .filter(|id| cut.is_none_or(|cut| *id <= cut))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let next = if ids.len() > limit {
        ids.truncate(limit);
        ids.last().copied()
    } else {
        cut
    };
    Listed { ids, next }
}

/// A put stores an object compressed only if that saves at least one byte in this many.
const MIN_SAVING: usize = 8;

/// The most ids of [`SegStore::contains_many`] one read of the index's store looks up: the
/// entries it reads are held in memory together.
pub const CONTAINS_READ: usize = 1024;

/// The largest object a put compresses on its caller's task: a larger one is compressed in
/// the blocking pool, so that the caller's thread does not stop for long.
const COMPRESSED_HERE: usize = 128 << 10;

/// The most ids one call of [`SegStore::ids`] gives, for a caller that wants large pages.
pub const IDS_PAGE: usize = 4096;

/// The error of a read that the index's store failed: an error of the disk to the caller,
/// as the store's own disk errors are, with the store's error as its cause.
fn index_failed(error: MetaError) -> StoreError {
    StoreError::io(io::Error::other(error))
}

/// Why a frame couldn't be read.
enum ReadError {
    Io(io::Error),
    Corrupt(Corruption),
}

/// The bytes at `location` of `file`: a segment that ends before them is corrupt.
fn read_at<F: File + ?Sized>(file: &F, location: Location) -> Result<Vec<u8>, ReadError> {
    let len =
        usize::try_from(location.len).map_err(|_| ReadError::Corrupt(Corruption::OtherFrame))?;
    let mut bytes = vec![0; len];
    match file.read_exact_at(&mut bytes, location.offset) {
        Ok(()) => Ok(bytes),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            Err(ReadError::Corrupt(Corruption::Truncated))
        }
        Err(error) => Err(ReadError::Io(error)),
    }
}

/// `bytes`, the frame of `id` as read, decoded and checked without its payload: it decodes
/// whole, with a good checksum, a known type and a codec this version reads, and it names
/// `id`.
fn checked(bytes: &[u8], id: Hash) -> Result<(Frame<'_>, ObjectType), ReadError> {
    let (frame, used) =
        frame::decode(bytes).map_err(|error| ReadError::Corrupt(Corruption::Frame(error)))?;
    let ty = ObjectType::from_tag(frame.tag);
    match ty.filter(|_| used == bytes.len() && frame.id == id && scan::readable(frame.codec)) {
        Some(ty) => Ok((frame, ty)),
        None => Err(ReadError::Corrupt(Corruption::OtherFrame)),
    }
}

/// If `frame` is one whole frame of the object `id` of the type `tag`, whose bytes are
/// `bytes`, compressed with a codec this version reads into fewer bytes than the object's,
/// the length of its payload: a frame a put may write as it is.
fn kept(frame: &[u8], id: Hash, tag: u8, bytes: &[u8]) -> Option<usize> {
    let (decoded, _) = checked(frame, id).ok()?;
    let fits = decoded.tag == tag
        && decoded.codec != Codec::None
        && decoded.payload.len() < bytes.len()
        && usize::try_from(decoded.raw_len).is_ok_and(|len| len == bytes.len());
    let gives = fits && decoded.unpack().is_ok_and(|unpacked| *unpacked == *bytes);
    gives.then_some(decoded.payload.len())
}

/// Reads the frame of `id` at `location` of `file`, and checks it without its payload: see
/// [`checked`].
fn read_frame<F: File + ?Sized>(
    file: &F,
    id: Hash,
    location: Location,
) -> Result<Vec<u8>, ReadError> {
    let bytes = read_at(file, location)?;
    checked(&bytes, id)?;
    Ok(bytes)
}

/// Reads and checks the frame of `id` at `location` of `file`, and gives its object.
fn read_object<F: File + ?Sized>(
    file: &F,
    id: Hash,
    location: Location,
) -> Result<Stored, ReadError> {
    let bytes = read_at(file, location)?;
    let (frame, ty) = checked(&bytes, id)?;
    let object = frame
        .unpack()
        .map_err(|error| ReadError::Corrupt(Corruption::Payload(error)))?;
    if ty.hash(&object) != id {
        return Err(ReadError::Corrupt(Corruption::Hash));
    }
    Ok(Stored {
        tag: frame.tag,
        bytes: object.into_owned(),
    })
}
