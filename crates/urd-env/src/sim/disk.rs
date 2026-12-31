//! The simulated disk: one per host, in memory, with what a real disk promises after a
//! crash and no more.
//!
//! # The model
//!
//! Files, directories and symbolic links are nodes. A **file** has a durable image and the
//! operations made since its last sync (writes and length changes), applied in order to a
//! live image that readers see. A **directory** has durable and live entries; the changes to
//! entries (creations, renames, removals) wait in a journal, in the order they were made. A
//! **link** holds its target, which never changes: it exists as far as its entry does.
//! Changes to a file's executable bit wait in the same journal, as changes to its directory,
//! and so do the changes that make a directory private, as changes to its parent.
//!
//! - [`File::sync_data`](crate::File::sync_data) makes the file's operations so far durable.
//! - [`Fs::sync_dir`](crate::Fs::sync_dir) makes changes of the journal durable in one of
//!   two ways, the simulation's [`DirSync`]:
//!   - In [`DirSync::Journal`], every change up to the last one that touches the directory,
//!     as a file system with one ordered journal commits it in order. A change to another
//!     directory made earlier becomes durable with it.
//!   - In [`DirSync::Own`], the changes that touch the directory and were made before the
//!     sync: entries created, removed or renamed in it, and changes of the executable bit of
//!     its files; not its own entry in its parent. A change made durable takes with it every
//!     earlier change of each directory it touches, and so on, so that the durable entries
//!     of each directory are always those of a prefix of its changes. A rename between two
//!     directories touches both. A directory moved to another directory touches every
//!     directory: see [`DirSync::Own`] for why.
//! - [`Fs::sync_fs`](crate::Fs::sync_fs) makes durable every change of the disk made before
//!   it, in both modes: every file's operations so far, and every change of the journal so
//!   far. It covers the whole disk, every file system mounted in it included (see "File
//!   systems" below).
//! - A sync takes effect when it **returns**: outside blocking work, at once. Inside
//!   [`Env::blocking`](crate::Env::blocking) work, the operations happen one after the
//!   other while the work sleeps its disk time, each taking the latency drawn for it, and a
//!   sync returns when its own time has passed, even if the work never ends.
//! - A crash during that sleep **cuts the work** where its time had got to. The operations
//!   whose time had fully passed were issued, and the syncs among them had returned: what
//!   they cover is durable. The others were never issued: nothing of them survives, in
//!   data, in the journal, in lengths or in times, and a sync among them does nothing. An
//!   operation that a sync made durable before the crash was issued, and so was everything
//!   before it in its work. Each work that sleeps is cut at its own point; other tasks
//!   still saw all of it at once.
//! - A **crash** keeps every durable thing, and what the seed lets survive of the rest. Of
//!   the journal, in [`DirSync::Journal`], a prefix, which ends before the first change
//!   that was never issued. In [`DirSync::Own`], of each directory's changes, a prefix
//!   that the seed picks for that directory alone, which ends before the directory's first
//!   change that was never issued; then the prefixes are shortened until every change that
//!   touches several directories survives in all of them or in none. The changes that
//!   survive are applied in the order they were made. A directory whose own entry did not
//!   survive is gone, with everything below it, whatever was synced inside. Of each file's
//!   pending operations, up to the first that was never issued (whatever came after it
//!   came later):
//!   - **Lengths survive in order.** The seed picks how many of the operations, a prefix,
//!     keep their effect on the length: replayed in order, a change of length cuts the file
//!     or extends it with zeros, and a write past the end extends it. If the last of them
//!     is a write that made the file longer, the length may stop at a sector boundary
//!     inside what it added: a torn write.
//!   - **Bytes survive within the lengths.** In [`CrashMode::Prefix`], the bytes of a
//!     prefix of the operations, the last write possibly torn at a sector boundary: usually
//!     the prefix whose lengths survived, now and then a shorter one (see
//!     [`ZERO_TAIL_CHANCE`]). In the harder [`CrashMode::AnySubset`], the bytes of any
//!     subset of the writes, each possibly torn; but a write whose change of length was
//!     lost lands only on bytes that the file held without a break since: never past the
//!     length that survived, never on bytes that a later change of length, lost too, had
//!     cut. A write whose bytes did not survive leaves what was there: the old bytes, or
//!     zeros where the file had none.
//!
//!   So a file's length after a crash is always one that its operations gave it, in order,
//!   or a sector boundary inside the last extension that survived.
//! - Then, a file that had pending operations gets a **modification time** the seed picks
//!   (from its own random stream, so that the choice shifts no other): the time of its last
//!   synced operation, or the time any pending operation that was issued gave it, the
//!   latest included, whatever survived of them. A file without pending operations keeps
//!   its time.
//! - Then the live state becomes the durable state. A directory keeps its modification
//!   time, even if the crash undid changes to its entries.
//!
//! So a new file or link may vanish unless its directory was synced, an unsynced rename may
//! be undone (but never half done), unsynced data may be lost, cut, followed by zeros or, in
//! the harder mode, holed, and a file may keep the time of writes it lost. In
//! [`DirSync::Own`], a new directory may vanish with all it holds unless its parent was
//! synced too. All of this assumes a file system that logs its changes of length in order,
//! and its changes of directories in order (one journal) or each directory's in order.
//!
//! # Settled cases of `DirSync::Own`
//!
//! Each directory keeps a prefix of its own changes, and every outcome below is one that
//! some such prefixes give:
//! - A file removed, then another made at its name, in one directory: after a crash, the
//!   old file, no file, or the new one; never the old one with the new one's data.
//! - A rename over an existing file is one change: the old file is there or the new one.
//! - A change of one directory made after a change of another that a blocking work never
//!   issued may survive: the two directories' histories are apart.
//! - A directory moved to another directory is a change of every directory. Without that,
//!   a directory moved into another, then out of it, then the other moved into it, could
//!   come back from a crash that kept the first and last moves and lost the one between:
//!   each inside the other, a loop that no file system can hold, and both gone with it.
//!   File systems serialize such moves.
//!
//! # Times
//!
//! Every change takes the host's wall-clock time ([`Env::now`](crate::Env::now), without
//! its trace event) rounded down to the granularity of the simulation, from the Unix
//! epoch. Inside blocking work, all its operations happen at the time it started.
//!
//! # Ids
//!
//! A node's id ([`Metadata::id`]) is the number of its disk and its own number, which it
//! keeps while it exists, through every change and every crash it survives. Numbers are
//! never given twice, even after a crash: a node that a crash lost leaves its number unused.
//!
//! # File systems
//!
//! The disk is one file system ([`Metadata::file_system`]), told by the number of its disk.
//! A test may make an empty directory the root of another, as if one were mounted there
//! ([`Disk::mount`]): the directory and everything made below it tell that one, and a rename
//! can't move an entry across. Every file system of a disk shares its clock, its journal and
//! its syncs: a sync of one is a sync of all.
//!
//! # Paths
//!
//! Paths start at the root, and have no `..`. A link's target may be relative to the link's
//! directory, and have `..`, which goes up from the directory the walk is in. Resolving a
//! path follows at most [`LINK_LIMIT`] links.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::io;
use std::ops::RangeInclusive;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::rng::SimRng;
use crate::{EntryKind, FileId, FileSystemId, Metadata};

/// The unit of a torn write: a crash keeps or loses each sector of a write.
pub const SECTOR_SIZE: u64 = 512;

/// The most symbolic links that resolving one path follows, as on Linux. Past it, the
/// operation fails, which also ends a loop of links.
pub const LINK_LIMIT: u32 = 40;

/// The probability that a crash leaves a **zero tail** after a file, in
/// [`CrashMode::Prefix`].
///
/// A crash keeps the changes of length of a prefix of a file's unsynced operations, and the
/// bytes of a prefix too: usually the same. With this probability, the prefix of the bytes
/// is shorter, and the seed picks it: the length went ahead of the data, and the part that
/// never landed reads as zeros. Some file systems make a file's new length durable before
/// its data, and a power cut then leaves such zeros. A zero tail never makes a file longer
/// than its operations made it, and never follows a file whose operations were all synced.
/// In [`CrashMode::AnySubset`], each write keeps its bytes or not, which leaves such zeros
/// anyway.
pub const ZERO_TAIL_CHANCE: f64 = 0.25;

/// What a crash keeps of the operations not yet synced.
///
/// In both modes, directory changes and the changes of length of each file survive as a
/// prefix of the order they were made in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CrashMode {
    /// The bytes of a prefix of each file's pending operations, the last write possibly
    /// torn: the prefix whose lengths survived, or now and then a shorter one (see
    /// [`ZERO_TAIL_CHANCE`]).
    #[default]
    Prefix,
    /// The bytes of any subset of each file's pending writes, any of them possibly torn. A
    /// write whose change of length was lost lands only on bytes that the file held without
    /// a break since.
    AnySubset,
}

/// What a sync of a directory makes durable, and so what a crash may undo: changes of
/// entries (files, directories and links created, renamed or removed) and of executable
/// bits.
///
/// A setting of the whole simulation: see `SimBuilder::dir_sync`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DirSync {
    /// One ordered journal for all directories: a sync of a directory makes durable every
    /// change up to its last one, to any directory, and a crash keeps a prefix of them all.
    ///
    /// File systems that log their metadata in one ordered journal behave so, as ext4 (with
    /// its journal) and XFS do. It is kinder than [`Fs::sync_dir`](crate::Fs::sync_dir)
    /// promises: a sync of one directory hides a sync of another that was forgotten.
    #[default]
    Journal,
    /// Each directory on its own: a sync of a directory makes durable the changes of that
    /// directory, made before it, and no other's. Not the directory's own entry in its
    /// parent: a new directory whose parent was never synced may vanish at a crash, with
    /// everything in it, whatever was synced inside.
    ///
    /// This is what [`Fs::sync_dir`](crate::Fs::sync_dir) promises, as POSIX does, and all
    /// that code may rely on: a file system whose journal does not order the changes of
    /// different directories, or that writes each directory on its own, may give no more.
    /// It is kinder than the bare promise in three ways, so that each directory's history
    /// stays whole and a crash leaves a tree:
    /// - A rename between two directories is one change, never half done, which a sync of
    ///   either directory makes durable; the promise asks for a sync of both.
    /// - Making a change durable makes durable every earlier change of each directory it
    ///   touches, and so on.
    /// - A directory moved to another directory is a change of every directory: a crash
    ///   keeps it only with every change made before it, and a sync of any directory made
    ///   after it makes it durable, with all of those.
    ///
    /// A crash keeps a prefix of each directory's changes, which the seed picks for each
    /// directory on its own, shortened until every rename between two directories survives
    /// in both or in neither.
    Own,
}

/// The faults of one host's disk. Probabilities are per operation, and the seed decides.
///
/// They can change while a simulation runs: see `Sim::set_disk_faults`.
#[derive(Clone, Debug, PartialEq)]
pub struct DiskFaults {
    /// The probability that a read (of a file or a directory) fails.
    pub read_error: f64,
    /// The probability that a change fails: a write, a length change, or creating, renaming
    /// or removing an entry. A failed change changes nothing.
    pub write_error: f64,
    /// The probability that a sync (of a file or a directory) fails. A failed sync makes
    /// nothing durable.
    pub sync_error: f64,
    /// The size of the disk: a change that would make the files larger fails with
    /// [`io::ErrorKind::StorageFull`]. `None` for no limit.
    pub capacity: Option<u64>,
    /// The shortest time an operation other than a sync takes.
    ///
    /// Disk time passes only inside [`Env::blocking`](crate::Env::blocking) work, which
    /// sleeps the sum of its operations' times once it has run, as a thread blocked on the
    /// disk would hold its caller. Its operations happen one after the other over that
    /// time, and a crash cuts it where it had got to. Outside blocking work, operations take
    /// no time.
    pub min_latency: Duration,
    /// The longest time an operation other than a sync takes. Each takes a time in between,
    /// chosen by the seed. Note that tokio's timers round a sleep up to a whole millisecond.
    pub max_latency: Duration,
    /// The shortest time a sync takes: syncs reach the device, and are slower.
    pub min_sync_latency: Duration,
    /// The longest time a sync takes.
    pub max_sync_latency: Duration,
    /// What a crash keeps.
    pub crash_mode: CrashMode,
}

impl Default for DiskFaults {
    /// No faults, no limit, 100 µs per operation, syncs included, crashes keep prefixes.
    fn default() -> Self {
        Self {
            read_error: 0.0,
            write_error: 0.0,
            sync_error: 0.0,
            capacity: None,
            min_latency: Duration::from_micros(100),
            max_latency: Duration::from_micros(100),
            min_sync_latency: Duration::from_micros(100),
            max_sync_latency: Duration::from_micros(100),
            crash_mode: CrashMode::Prefix,
        }
    }
}

/// Formats the faults for a trace line.
impl fmt::Display for DiskFaults {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "read_error={} write_error={} sync_error={} capacity={:?} latency={:?}..{:?} \
             sync_latency={:?}..{:?} crash={:?}",
            self.read_error,
            self.write_error,
            self.sync_error,
            self.capacity,
            self.min_latency,
            self.max_latency,
            self.min_sync_latency,
            self.max_sync_latency,
            self.crash_mode
        )
    }
}

/// What a disk operation costs in time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cost {
    /// A read or a change.
    Plain,
    /// A sync.
    Sync,
}

impl DiskFaults {
    /// The range of the latency of an operation that costs `cost`.
    pub(crate) fn latency(&self, cost: Cost) -> (Duration, Duration) {
        match cost {
            Cost::Plain => (self.min_latency, self.max_latency),
            Cost::Sync => (self.min_sync_latency, self.max_sync_latency),
        }
    }
}

type NodeId = u64;

const ROOT: NodeId = 0;

/// The fewest nodes a disk holds before it forgets those nothing reaches: see
/// [`Disk::collect_garbage`].
const GARBAGE_MIN: usize = 256;

enum Node {
    File(FileNode),
    Dir(DirNode),
    Symlink(SymlinkNode),
}

struct FileNode {
    durable: Vec<u8>,
    live: Vec<u8>,
    pending: Vec<Pending>,
    /// How many operations ever left `pending`, made durable or lost: the number of the
    /// first one in it.
    consumed: u64,
    /// Open handles, so that a removed file lives on while one is open.
    open: u32,
    /// The modification time that readers see.
    modified: SystemTime,
    /// The modification time of the durable image: the one its last synced operation gave.
    durable_modified: SystemTime,
    /// The executable bit that readers see.
    executable: bool,
    /// The executable bit as far as the journal made it durable.
    durable_executable: bool,
}

impl FileNode {
    /// An empty file, created at `now`.
    fn new(now: SystemTime) -> Self {
        Self {
            durable: Vec::new(),
            live: Vec::new(),
            pending: Vec::new(),
            consumed: 0,
            open: 0,
            modified: now,
            durable_modified: now,
            executable: false,
            durable_executable: false,
        }
    }
}

/// An operation not yet synced, the modification time it gave the file, and the number of
/// the disk operation that made it (see [`Disk::begin`]).
struct Pending {
    op: DataOp,
    modified: SystemTime,
    number: u64,
}

/// A symbolic link. Its target never changes.
struct SymlinkNode {
    target: PathBuf,
    /// When it was made.
    modified: SystemTime,
}

/// A sync that takes effect later: it makes durable what was pending when it was asked
/// for, and nothing after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SyncPoint {
    /// A file's operations, up to this number.
    File { node: NodeId, through: u64 },
    /// The journal's changes, up to this number.
    Journal { through: u64 },
    /// In [`DirSync::Own`], the changes that touch the directory `dir` and whose sequence
    /// number is below `before`, with every change they need (see [`Disk::covered`]).
    Dir { dir: NodeId, before: u64 },
    /// Every change of the disk, to files and to the journal, made by an operation whose
    /// number is below `before`: a sync of the whole file system.
    Everything { before: u64 },
}

/// What the syncs of a disk do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Syncs {
    /// What a sync of a directory makes durable.
    pub(crate) dir: DirSync,
    /// Whether a sync of a whole file system is supported.
    pub(crate) file_system: bool,
}

struct DirNode {
    durable: BTreeMap<OsString, NodeId>,
    live: BTreeMap<OsString, NodeId>,
    /// The time of the last change to the live entries. A crash leaves it as it is.
    modified: SystemTime,
    /// Whether it is private, as readers see it: a new directory is not, as with the usual
    /// mask of Unix.
    private: bool,
    /// Whether it is private, as far as the journal made it durable.
    durable_private: bool,
}

impl DirNode {
    /// An empty directory, created at `now`.
    fn new(now: SystemTime) -> Self {
        Self {
            durable: BTreeMap::new(),
            live: BTreeMap::new(),
            modified: now,
            private: false,
            durable_private: false,
        }
    }
}

enum DataOp {
    Write { offset: u64, data: Vec<u8> },
    SetLen(u64),
}

/// A change to directory entries, to the executable bit of a file in a directory, or to the
/// mode of a directory in a directory, waiting in the journal.
enum MetaOp {
    Link {
        dir: NodeId,
        name: OsString,
        node: NodeId,
    },
    Unlink {
        dir: NodeId,
        name: OsString,
        node: NodeId,
    },
    Rename {
        from_dir: NodeId,
        from_name: OsString,
        to_dir: NodeId,
        to_name: OsString,
        node: NodeId,
        /// Whether it moves a directory to another directory: in [`DirSync::Own`], a change
        /// of every directory.
        moves_dir: bool,
    },
    /// The executable bit of the file `node`, whose name is in `dir`.
    SetExecutable {
        dir: NodeId,
        node: NodeId,
        executable: bool,
    },
    /// The directory `node`, whose name is in `dir`, made private.
    SetPrivate { dir: NodeId, node: NodeId },
}

/// A change in the journal, the number of the disk operation that made it (see
/// [`Disk::begin`]), and its own sequence number, which tells the order changes were made
/// in.
struct Logged {
    op: MetaOp,
    number: u64,
    seq: u64,
}

impl MetaOp {
    fn touches(&self, dir: NodeId) -> bool {
        match self {
            Self::Link { dir: d, .. }
            | Self::Unlink { dir: d, .. }
            | Self::SetExecutable { dir: d, .. }
            | Self::SetPrivate { dir: d, .. } => *d == dir,
            Self::Rename {
                from_dir, to_dir, ..
            } => *from_dir == dir || *to_dir == dir,
        }
    }

    /// The directories whose entries it changes: one, or the two of a rename between them.
    fn dirs(&self) -> Vec<NodeId> {
        match self {
            Self::Link { dir, .. }
            | Self::Unlink { dir, .. }
            | Self::SetExecutable { dir, .. }
            | Self::SetPrivate { dir, .. } => vec![*dir],
            Self::Rename {
                from_dir, to_dir, ..
            } if from_dir == to_dir => vec![*from_dir],
            Self::Rename {
                from_dir, to_dir, ..
            } => vec![*from_dir, *to_dir],
        }
    }

    /// Whether, in [`DirSync::Own`], it is a change of every directory: a directory moved to
    /// another directory.
    fn touches_all(&self) -> bool {
        matches!(
            self,
            Self::Rename {
                moves_dir: true,
                ..
            }
        )
    }

    fn nodes(&self) -> [NodeId; 3] {
        match self {
            Self::Link { dir, node, .. }
            | Self::Unlink { dir, node, .. }
            | Self::SetExecutable { dir, node, .. }
            | Self::SetPrivate { dir, node } => [*dir, *dir, *node],
            Self::Rename {
                from_dir,
                to_dir,
                node,
                ..
            } => [*from_dir, *to_dir, *node],
        }
    }
}

/// One host's disk.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent settings, each of something a real system may lack"
)]
pub(crate) struct Disk {
    nodes: BTreeMap<NodeId, Node>,
    next_id: NodeId,
    journal: Vec<Logged>,
    /// How many changes ever left the journal: in [`DirSync::Journal`], the number of the
    /// first one in it.
    journal_consumed: u64,
    /// The sequence number of the next change.
    next_seq: u64,
    /// What a sync of a directory makes durable.
    dir_sync: DirSync,
    /// The number of the operation under way: every change it makes carries it.
    number: u64,
    /// The wall-clock time of the operation under way: see [`Disk::set_now`].
    now: SystemTime,
    /// What modification times are rounded down to.
    granularity: Duration,
    /// Whether files have an executable bit and directories may be private, as on Unix, or
    /// neither, as on Windows.
    executable_bit: bool,
    /// The number of the disk, in the ids of its nodes and of its file systems.
    device: u64,
    /// Whether its file system gives ids to its nodes.
    file_ids: bool,
    /// Whether a sync of a whole file system is supported.
    sync_fs: bool,
    /// The nodes that are on another file system than the disk's own, and the number of
    /// that file system: see [`Disk::mount`].
    mounted: BTreeMap<NodeId, u64>,
    /// How many file systems were mounted.
    mounts: u64,
    /// Whether the system refuses to make links: see [`Disk::refuse_links`].
    links_refused: bool,
    /// How many nodes it held after it last forgot those nothing reaches: see
    /// [`Disk::collect_garbage`].
    collected: usize,
}

fn error(kind: io::ErrorKind, message: &'static str) -> io::Error {
    io::Error::new(kind, message)
}

/// The names along `path`, from the root.
fn components(path: &Path) -> io::Result<Vec<OsString>> {
    let mut names = Vec::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => names.push(name.to_os_string()),
            Component::ParentDir | Component::Prefix(_) => {
                return Err(error(
                    io::ErrorKind::InvalidInput,
                    "simulated paths have no `..` and no drive prefix",
                ));
            }
        }
    }
    Ok(names)
}

/// One step of a walk along a path.
enum Step {
    /// Back to the root: an absolute link target starts with it.
    Root,
    /// Up to the parent directory: only a link target has it.
    Up,
    /// Into the entry of this name.
    Name(OsString),
}

/// The steps of a path that code gave: names from the root.
fn steps(path: &Path) -> io::Result<Vec<Step>> {
    Ok(components(path)?.into_iter().map(Step::Name).collect())
}

/// The steps of a link's target, from the link's directory unless it is absolute.
fn target_steps(target: &Path) -> io::Result<Vec<Step>> {
    let mut steps = Vec::new();
    for component in target.components() {
        match component {
            Component::RootDir => steps.push(Step::Root),
            Component::CurDir => {}
            Component::ParentDir => steps.push(Step::Up),
            Component::Normal(name) => steps.push(Step::Name(name.to_os_string())),
            Component::Prefix(_) => {
                return Err(error(
                    io::ErrorKind::InvalidInput,
                    "simulated link targets have no drive prefix",
                ));
            }
        }
    }
    Ok(steps)
}

/// Counts one more link followed, and fails past [`LINK_LIMIT`].
fn hop(hops: &mut u32) -> io::Result<()> {
    *hops += 1;
    if *hops > LINK_LIMIT {
        return Err(error(
            io::ErrorKind::Other,
            "too many levels of symbolic links",
        ));
    }
    Ok(())
}

/// Where a walk along a path ends: the directories from the root to the one that holds the
/// last name, and that name, not followed; no name if the path ends at a directory itself.
struct Place {
    /// Never empty: it starts at the root.
    chain: Vec<NodeId>,
    name: Option<OsString>,
}

impl Place {
    /// The directory the walk ended in.
    fn dir(&self) -> NodeId {
        self.chain.last().copied().unwrap_or(ROOT)
    }

    /// The directory that holds the last name, and that name; a path that ends at a
    /// directory itself is refused as `refused`.
    fn into_entry(self, refused: io::Error) -> io::Result<(NodeId, OsString)> {
        let dir = self.dir();
        self.name.map(|name| (dir, name)).ok_or(refused)
    }
}

/// `time` rounded down to a multiple of `granularity` (taken as 1 ns if shorter), counted
/// from the Unix epoch.
fn round_down(time: SystemTime, granularity: Duration) -> SystemTime {
    let step = granularity.as_nanos().max(1);
    let nanos = |nanos: u128| {
        let secs = u64::try_from(nanos / 1_000_000_000).unwrap_or(u64::MAX);
        let subsec = u32::try_from(nanos % 1_000_000_000).unwrap_or(0);
        Duration::new(secs, subsec)
    };
    let rounded = match time.duration_since(UNIX_EPOCH) {
        Ok(after) => UNIX_EPOCH.checked_add(nanos(after.as_nanos() / step * step)),
        Err(before) => {
            UNIX_EPOCH.checked_sub(nanos(before.duration().as_nanos().div_ceil(step) * step))
        }
    };
    rounded.unwrap_or(time)
}

impl Disk {
    /// An empty disk numbered `device`, made at `now`, whose times are rounded down to
    /// `granularity`, whose files have an executable bit if `executable_bit` and ids if
    /// `file_ids`, and whose syncs do what `syncs` says.
    pub(crate) fn new(
        now: SystemTime,
        granularity: Duration,
        executable_bit: bool,
        device: u64,
        file_ids: bool,
        syncs: Syncs,
    ) -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(ROOT, Node::Dir(DirNode::new(round_down(now, granularity))));
        Self {
            nodes,
            next_id: ROOT + 1,
            journal: Vec::new(),
            journal_consumed: 0,
            next_seq: 0,
            dir_sync: syncs.dir,
            number: 0,
            now,
            granularity,
            executable_bit,
            device,
            file_ids,
            sync_fs: syncs.file_system,
            mounted: BTreeMap::new(),
            mounts: 0,
            links_refused: false,
            collected: 1,
        }
    }

    /// Sets the wall-clock time of the operations that follow.
    pub(crate) fn set_now(&mut self, now: SystemTime) {
        self.now = now;
    }

    /// Begins an operation, and returns its number: the changes it makes carry it, so that
    /// a crash can tell which operation made each, and drop those never issued.
    pub(crate) fn begin(&mut self) -> u64 {
        self.number += 1;
        self.number
    }

    /// Puts `op` in the journal, as a change of the operation under way.
    fn log(&mut self, op: MetaOp) {
        self.journal.push(Logged {
            op,
            number: self.number,
            seq: self.next_seq,
        });
        self.next_seq += 1;
    }

    /// The modification time a change made now gives.
    fn stamp(&self) -> SystemTime {
        round_down(self.now, self.granularity)
    }

    /// Whether files have an executable bit.
    pub(crate) fn has_executable_bit(&self) -> bool {
        self.executable_bit
    }

    fn dir(&self, id: NodeId) -> io::Result<&DirNode> {
        match self.nodes.get(&id) {
            Some(Node::Dir(dir)) => Ok(dir),
            Some(Node::File(_) | Node::Symlink(_)) => {
                Err(error(io::ErrorKind::NotADirectory, "not a directory"))
            }
            None => Err(error(io::ErrorKind::NotFound, "no such directory")),
        }
    }

    fn dir_mut(&mut self, id: NodeId) -> io::Result<&mut DirNode> {
        match self.nodes.get_mut(&id) {
            Some(Node::Dir(dir)) => Ok(dir),
            Some(Node::File(_) | Node::Symlink(_)) => {
                Err(error(io::ErrorKind::NotADirectory, "not a directory"))
            }
            None => Err(error(io::ErrorKind::NotFound, "no such directory")),
        }
    }

    fn file(&self, id: NodeId) -> io::Result<&FileNode> {
        match self.nodes.get(&id) {
            Some(Node::File(file)) => Ok(file),
            Some(Node::Dir(_)) => Err(error(io::ErrorKind::IsADirectory, "a directory")),
            Some(Node::Symlink(_)) => Err(error(io::ErrorKind::InvalidInput, "a symbolic link")),
            None => Err(error(io::ErrorKind::NotFound, "no such file")),
        }
    }

    fn file_mut(&mut self, id: NodeId) -> io::Result<&mut FileNode> {
        match self.nodes.get_mut(&id) {
            Some(Node::File(file)) => Ok(file),
            Some(Node::Dir(_)) => Err(error(io::ErrorKind::IsADirectory, "a directory")),
            Some(Node::Symlink(_)) => Err(error(io::ErrorKind::InvalidInput, "a symbolic link")),
            None => Err(error(io::ErrorKind::NotFound, "no such file")),
        }
    }

    fn is_dir(&self, id: NodeId) -> bool {
        matches!(self.nodes.get(&id), Some(Node::Dir(_)))
    }

    /// The node of the entry `name` of the directory `dir`, in the live tree.
    fn entry(&self, dir: NodeId, name: &OsString) -> io::Result<Option<NodeId>> {
        Ok(self.dir(dir)?.live.get(name).copied())
    }

    /// The node at `place`: the directory itself if it has no name; `None` if the name is
    /// missing.
    fn node_at(&self, place: &Place) -> io::Result<Option<NodeId>> {
        match &place.name {
            Some(name) => self.entry(place.dir(), name),
            None => Ok(Some(place.dir())),
        }
    }

    /// Walks `steps` from the directories `chain`, following the links on the way, but not
    /// the last name. `hops` counts the links followed.
    fn walk(&self, mut chain: Vec<NodeId>, steps: Vec<Step>, hops: &mut u32) -> io::Result<Place> {
        let mut todo = steps;
        todo.reverse();
        while let Some(step) = todo.pop() {
            match step {
                Step::Root => chain.truncate(1),
                Step::Up => {
                    if chain.len() > 1 {
                        chain.pop();
                    }
                }
                Step::Name(name) => {
                    if todo.is_empty() {
                        return Ok(Place {
                            chain,
                            name: Some(name),
                        });
                    }
                    let dir = chain.last().copied().unwrap_or(ROOT);
                    let id = self
                        .entry(dir, &name)?
                        .ok_or_else(|| error(io::ErrorKind::NotFound, "no such directory"))?;
                    match self.nodes.get(&id) {
                        Some(Node::Dir(_)) => chain.push(id),
                        Some(Node::Symlink(link)) => {
                            hop(hops)?;
                            // Its steps come next, before the rest of the path.
                            todo.extend(target_steps(&link.target)?.into_iter().rev());
                        }
                        _ => return Err(error(io::ErrorKind::NotADirectory, "not a directory")),
                    }
                }
            }
        }
        Ok(Place { chain, name: None })
    }

    /// Follows the links at the end of `place`, until it ends at something else or at a
    /// missing name.
    fn follow(&self, mut place: Place, hops: &mut u32) -> io::Result<Place> {
        loop {
            let target = match self.node_at(&place)?.map(|id| self.nodes.get(&id)) {
                Some(Some(Node::Symlink(link))) => target_steps(&link.target)?,
                _ => return Ok(place),
            };
            hop(hops)?;
            place = self.walk(place.chain, target, hops)?;
        }
    }

    /// Where `path` leads, its last name not followed.
    fn locate(&self, path: &Path) -> io::Result<Place> {
        self.walk(vec![ROOT], steps(path)?, &mut 0)
    }

    /// Where `path` leads, its last name followed too.
    fn locate_followed(&self, path: &Path) -> io::Result<Place> {
        let mut hops = 0;
        let place = self.walk(vec![ROOT], steps(path)?, &mut hops)?;
        self.follow(place, &mut hops)
    }

    /// The node at `path`, in the live tree, following every link.
    fn lookup(&self, path: &Path) -> io::Result<NodeId> {
        self.node_at(&self.locate_followed(path)?)?
            .ok_or_else(|| error(io::ErrorKind::NotFound, "no such file or directory"))
    }

    /// The directory that holds `path`, and the last name of `path`, not followed.
    fn parent(&self, path: &Path) -> io::Result<(NodeId, OsString)> {
        let (dir, name) = self
            .locate(path)?
            .into_entry(error(io::ErrorKind::InvalidInput, "the root has no parent"))?;
        self.dir(dir)?;
        Ok((dir, name))
    }

    fn new_node(&mut self, node: Node) -> NodeId {
        let id = self.next_id;
        self.next_id += 1;
        self.nodes.insert(id, node);
        id
    }

    /// Marks the entries of `dir` as changed now.
    fn touch_dir(&mut self, dir: NodeId) {
        let now = self.stamp();
        if let Ok(dir) = self.dir_mut(dir) {
            dir.modified = now;
        }
    }

    /// Links a new node as `name` in `dir`, in the live tree and the journal. It is on the
    /// file system of `dir`.
    fn link(&mut self, dir: NodeId, name: OsString, node: Node) -> io::Result<NodeId> {
        self.dir(dir)?;
        let id = self.new_node(node);
        if let Some(&mounted) = self.mounted.get(&dir) {
            self.mounted.insert(id, mounted);
        }
        self.dir_mut(dir)?.live.insert(name.clone(), id);
        self.touch_dir(dir);
        self.log(MetaOp::Link {
            dir,
            name,
            node: id,
        });
        Ok(id)
    }

    /// Whether opening `path` would create a file, for the faults of changes.
    pub(crate) fn would_create(&self, path: &Path) -> bool {
        self.locate_followed(path)
            .is_ok_and(|place| place.name.is_some() && matches!(self.node_at(&place), Ok(None)))
    }

    /// Opens the file at `path`, following a link there; the options have been checked.
    pub(crate) fn open(
        &mut self,
        path: &Path,
        create: bool,
        create_new: bool,
        truncate: bool,
    ) -> io::Result<NodeId> {
        let mut hops = 0;
        let place = self.walk(vec![ROOT], steps(path)?, &mut hops)?;
        if place.name.is_none() {
            return Err(error(io::ErrorKind::InvalidInput, "the root has no parent"));
        }
        // A new file needs a free name: a link there, even to nothing, is in the way.
        if create_new && self.node_at(&place)?.is_some() {
            return Err(error(io::ErrorKind::AlreadyExists, "the file exists"));
        }
        let (dir, name) = self
            .follow(place, &mut hops)?
            .into_entry(error(io::ErrorKind::IsADirectory, "a directory"))?;
        let id = match self.entry(dir, &name)? {
            Some(id) => {
                self.file(id)?;
                if truncate {
                    self.set_len(id, 0, None)?;
                }
                id
            }
            None if create || create_new => {
                let file = FileNode::new(self.stamp());
                self.link(dir, name, Node::File(file))?
            }
            None => return Err(error(io::ErrorKind::NotFound, "no such file")),
        };
        self.file_mut(id)?.open += 1;
        Ok(id)
    }

    /// Forgets an open handle of the file `id`.
    pub(crate) fn close(&mut self, id: NodeId) {
        if let Ok(file) = self.file_mut(id) {
            file.open = file.open.saturating_sub(1);
        }
        self.collect_garbage();
    }

    /// Forgets every open handle: their process is gone.
    pub(crate) fn close_all(&mut self) {
        for node in self.nodes.values_mut() {
            if let Node::File(file) = node {
                file.open = 0;
            }
        }
        self.collect_garbage();
    }

    /// Whether `create_dir_all(path)` would create anything.
    pub(crate) fn would_create_dirs(&self, path: &Path) -> bool {
        self.lookup(path).is_err()
    }

    pub(crate) fn create_dir_all(&mut self, path: &Path) -> io::Result<()> {
        let mut chain = vec![ROOT];
        let mut hops = 0;
        for name in components(path)? {
            let dir = chain.last().copied().unwrap_or(ROOT);
            match self.entry(dir, &name)? {
                None => {
                    let made = DirNode::new(self.stamp());
                    chain.push(self.link(dir, name, Node::Dir(made))?);
                }
                Some(id) if self.is_dir(id) => chain.push(id),
                Some(_) => {
                    // A link is followed; it must lead to a directory.
                    let place = Place {
                        chain,
                        name: Some(name),
                    };
                    let place = self.follow(place, &mut hops)?;
                    match self.node_at(&place)? {
                        Some(id) if self.is_dir(id) => {
                            let named = place.name.is_some();
                            chain = place.chain;
                            if named {
                                chain.push(id);
                            }
                        }
                        Some(_) => {
                            return Err(error(io::ErrorKind::NotADirectory, "not a directory"));
                        }
                        None => {
                            return Err(error(
                                io::ErrorKind::AlreadyExists,
                                "a link to nothing is in the way",
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn read_dir(&self, path: &Path) -> io::Result<Vec<crate::DirEntry>> {
        let dir = self.dir(self.lookup(path)?)?;
        Ok(dir
            .live
            .iter()
            .map(|(name, id)| crate::DirEntry {
                name: name.clone(),
                kind: match self.nodes.get(id) {
                    Some(Node::Dir(_)) => EntryKind::Dir,
                    Some(Node::Symlink(_)) => EntryKind::Symlink,
                    _ => EntryKind::File,
                },
            })
            .collect())
    }

    /// The entries of the directory at `path`, its last name followed, each with what it is.
    pub(crate) fn read_dir_with_metadata(
        &self,
        path: &Path,
    ) -> io::Result<Vec<(OsString, Metadata)>> {
        let dir = self.dir(self.lookup(path)?)?;
        dir.live
            .iter()
            .map(|(name, &id)| Ok((name.clone(), self.describe(id)?)))
            .collect()
    }

    pub(crate) fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        let (from_dir, from_name) = self.parent(from)?;
        let node = *self
            .dir(from_dir)?
            .live
            .get(&from_name)
            .ok_or_else(|| error(io::ErrorKind::NotFound, "no such file or directory"))?;
        let (to_dir, to_name) = self.parent(to)?;
        if from_dir == to_dir && from_name == to_name {
            return Ok(());
        }
        if self.mounted.get(&node) != self.mounted.get(&to_dir) {
            return Err(error(
                io::ErrorKind::CrossesDevices,
                "a rename can't move an entry to another file system",
            ));
        }
        if let Some(&target) = self.dir(to_dir)?.live.get(&to_name) {
            if self.is_dir(target) {
                return Err(error(
                    io::ErrorKind::IsADirectory,
                    "a rename can't replace a directory",
                ));
            }
            if self.is_dir(node) {
                return Err(error(
                    io::ErrorKind::NotADirectory,
                    "a directory can't replace a file",
                ));
            }
        }
        if self.is_dir(node) && self.is_within(to_dir, node) {
            return Err(error(
                io::ErrorKind::InvalidInput,
                "a directory can't move into itself",
            ));
        }
        let moves_dir = from_dir != to_dir && self.is_dir(node);
        self.dir_mut(from_dir)?.live.remove(&from_name);
        self.dir_mut(to_dir)?.live.insert(to_name.clone(), node);
        self.touch_dir(from_dir);
        self.touch_dir(to_dir);
        self.log(MetaOp::Rename {
            from_dir,
            from_name,
            to_dir,
            to_name,
            node,
            moves_dir,
        });
        self.collect_garbage();
        Ok(())
    }

    /// Whether the directory `id` is `ancestor` or below it, in the live tree.
    fn is_within(&self, id: NodeId, ancestor: NodeId) -> bool {
        let mut stack = vec![ancestor];
        while let Some(dir) = stack.pop() {
            if dir == id {
                return true;
            }
            if let Ok(dir) = self.dir(dir) {
                stack.extend(dir.live.values().copied().filter(|&c| self.is_dir(c)));
            }
        }
        false
    }

    pub(crate) fn remove(&mut self, path: &Path, want_dir: bool) -> io::Result<()> {
        let (dir, name) = self.parent(path)?;
        let node = *self
            .dir(dir)?
            .live
            .get(&name)
            .ok_or_else(|| error(io::ErrorKind::NotFound, "no such file or directory"))?;
        match (want_dir, self.is_dir(node)) {
            (true, false) => {
                return Err(error(io::ErrorKind::NotADirectory, "not a directory"));
            }
            (false, true) => return Err(error(io::ErrorKind::IsADirectory, "a directory")),
            (true, true) if !self.dir(node)?.live.is_empty() => {
                return Err(error(
                    io::ErrorKind::DirectoryNotEmpty,
                    "the directory is not empty",
                ));
            }
            _ => {}
        }
        self.dir_mut(dir)?.live.remove(&name);
        self.touch_dir(dir);
        self.log(MetaOp::Unlink { dir, name, node });
        self.collect_garbage();
        Ok(())
    }

    /// What is at `path`, its last name not followed.
    pub(crate) fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        let id = self
            .node_at(&self.locate(path)?)?
            .ok_or_else(|| error(io::ErrorKind::NotFound, "no such file or directory"))?;
        self.describe(id)
    }

    /// The id that the node `id` shows, if the disk gives ids.
    fn id_of(&self, id: NodeId) -> Option<FileId> {
        self.file_ids.then(|| FileId::new(self.device, id))
    }

    /// The file system the node `id` is on: the disk's own, numbered 0, or one mounted in
    /// it, each with the disk's number.
    fn file_system_of(&self, id: NodeId) -> FileSystemId {
        let mounted = self.mounted.get(&id).copied().unwrap_or(0);
        FileSystemId::new(self.device << 32 | mounted)
    }

    /// What the node `id` is.
    pub(crate) fn describe(&self, id: NodeId) -> io::Result<Metadata> {
        let (kind, len, modified, executable) = match self.nodes.get(&id) {
            Some(Node::File(file)) => (
                EntryKind::File,
                file.live.len() as u64,
                file.modified,
                self.executable_bit.then_some(file.executable),
            ),
            Some(Node::Dir(dir)) => (EntryKind::Dir, 0, dir.modified, None),
            // The length of the target, as on Unix.
            Some(Node::Symlink(link)) => (
                EntryKind::Symlink,
                link.target.as_os_str().len() as u64,
                link.modified,
                None,
            ),
            None => return Err(error(io::ErrorKind::NotFound, "no such file")),
        };
        let private = match self.nodes.get(&id) {
            Some(Node::Dir(dir)) => self.executable_bit.then_some(dir.private),
            _ => None,
        };
        Ok(Metadata {
            kind,
            len,
            modified,
            executable,
            private,
            id: self.id_of(id),
            file_system: Some(self.file_system_of(id)),
        })
    }

    /// Makes the empty directory at `path` the root of a file system of its own, as if one
    /// were mounted there: it, and everything made below it, tell another file system, and
    /// a rename can't move an entry into it or out of it.
    pub(crate) fn mount(&mut self, path: &Path) -> io::Result<()> {
        let id = self.lookup(path)?;
        if !self.dir(id)?.live.is_empty() {
            return Err(error(
                io::ErrorKind::DirectoryNotEmpty,
                "only an empty directory becomes a file system of its own",
            ));
        }
        self.mounts += 1;
        self.mounted.insert(id, self.mounts);
        Ok(())
    }

    /// From now on, refuses to make links if `refused`, as Windows does for a user without
    /// the privilege to make them, or makes them again.
    pub(crate) fn refuse_links(&mut self, refused: bool) {
        self.links_refused = refused;
    }

    /// Whether the system refuses to make links.
    pub(crate) fn refuses_links(&self) -> bool {
        self.links_refused
    }

    /// Whether a sync of a whole file system is supported.
    pub(crate) fn syncs_file_systems(&self) -> bool {
        self.sync_fs
    }

    /// The sync of the whole file system that holds `path`: every change made before it, on
    /// every file system of the disk.
    pub(crate) fn sync_fs(&self, path: &Path) -> io::Result<SyncPoint> {
        self.lookup(path)?;
        Ok(SyncPoint::Everything {
            before: self.number,
        })
    }

    /// The target of the link at `path`.
    pub(crate) fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        let id = self
            .node_at(&self.locate(path)?)?
            .ok_or_else(|| error(io::ErrorKind::NotFound, "no such file or directory"))?;
        match self.nodes.get(&id) {
            Some(Node::Symlink(link)) => Ok(link.target.clone()),
            _ => Err(error(io::ErrorKind::InvalidInput, "not a symbolic link")),
        }
    }

    /// Creates a link at `path` to `target`, in the live tree and the journal.
    pub(crate) fn symlink(&mut self, target: &Path, path: &Path) -> io::Result<()> {
        if target.as_os_str().is_empty() {
            return Err(error(io::ErrorKind::NotFound, "a link needs a target"));
        }
        let (dir, name) = self.parent(path)?;
        if self.entry(dir, &name)?.is_some() {
            return Err(error(io::ErrorKind::AlreadyExists, "the name is taken"));
        }
        let link = SymlinkNode {
            target: target.to_path_buf(),
            modified: self.stamp(),
        };
        self.link(dir, name, Node::Symlink(link))?;
        Ok(())
    }

    /// Sets the executable bit of the file at `path`, not followed, in the live tree and
    /// the journal; on a disk without the bit, only checks that it is a file.
    pub(crate) fn set_executable(&mut self, path: &Path, executable: bool) -> io::Result<()> {
        let (dir, name) = self.parent(path)?;
        let node = self
            .entry(dir, &name)?
            .ok_or_else(|| error(io::ErrorKind::NotFound, "no such file"))?;
        if !matches!(self.nodes.get(&node), Some(Node::File(_))) {
            return Err(error(
                io::ErrorKind::InvalidInput,
                "only a file has an executable bit",
            ));
        }
        if self.executable_bit {
            self.file_mut(node)?.executable = executable;
            self.log(MetaOp::SetExecutable {
                dir,
                node,
                executable,
            });
        }
        Ok(())
    }

    /// Makes the directory at `path`, not followed, private, in the live tree and the
    /// journal, as a change of its parent; on a disk without modes, only checks that it is a
    /// directory. The root, which has no parent, is made private at once.
    pub(crate) fn make_dir_private(&mut self, path: &Path) -> io::Result<()> {
        let place = self.locate(path)?;
        let (dir, node) = if let Some(name) = &place.name {
            let dir = place.dir();
            let node = self
                .entry(dir, name)?
                .ok_or_else(|| error(io::ErrorKind::NotFound, "no such directory"))?;
            (Some(dir), node)
        } else {
            // A path that ends at a directory itself, as `/a/..` does.
            let parent = place.chain.len().checked_sub(2);
            (parent.map(|at| place.chain[at]), place.dir())
        };
        if !self.is_dir(node) {
            return Err(error(
                io::ErrorKind::InvalidInput,
                "only a directory is made private",
            ));
        }
        if !self.executable_bit {
            return Ok(());
        }
        let made = self.dir_mut(node)?;
        made.private = true;
        match dir {
            Some(dir) => self.log(MetaOp::SetPrivate { dir, node }),
            None => made.durable_private = true,
        }
        Ok(())
    }

    pub(crate) fn check_dir(&self, path: &Path) -> io::Result<()> {
        self.dir(self.lookup(path)?).map(drop)
    }

    /// The sync of the directory at `path`: the journal up to its last change to the
    /// directory, or in [`DirSync::Own`] the directory's changes so far.
    pub(crate) fn sync_dir(&self, path: &Path) -> io::Result<SyncPoint> {
        let id = self.lookup(path)?;
        self.dir(id)?;
        if self.dir_sync == DirSync::Own {
            return Ok(SyncPoint::Dir {
                dir: id,
                before: self.next_seq,
            });
        }
        let upto = self
            .journal
            .iter()
            .rposition(|change| change.op.touches(id))
            .map_or(0, |last| last + 1);
        Ok(SyncPoint::Journal {
            through: self.journal_consumed + upto as u64,
        })
    }

    /// The sync of the file `id`: its operations so far.
    pub(crate) fn sync_data(&self, id: NodeId) -> io::Result<SyncPoint> {
        let file = self.file(id)?;
        Ok(SyncPoint::File {
            node: id,
            through: file.consumed + file.pending.len() as u64,
        })
    }

    /// Makes durable what `point` covers and is still pending: a crash since may have taken
    /// it, and another sync made it durable already. Returns the numbers of the operations
    /// whose changes it made durable, in increasing order.
    pub(crate) fn commit(&mut self, point: SyncPoint) -> Vec<u64> {
        let mut made = Vec::new();
        match point {
            SyncPoint::File { node, through } => {
                if let Ok(FileNode {
                    durable,
                    pending,
                    consumed,
                    durable_modified,
                    ..
                }) = self.file_mut(node)
                {
                    let count = usize::try_from(through.saturating_sub(*consumed))
                        .unwrap_or(usize::MAX)
                        .min(pending.len());
                    for done in pending.drain(..count) {
                        apply(durable, &done.op);
                        *durable_modified = done.modified;
                        made.push(done.number);
                    }
                    *consumed += count as u64;
                }
            }
            SyncPoint::Journal { through } => {
                let count = usize::try_from(through.saturating_sub(self.journal_consumed))
                    .unwrap_or(usize::MAX)
                    .min(self.journal.len());
                let committed: Vec<Logged> = self.journal.drain(..count).collect();
                for change in &committed {
                    self.apply_durable(&change.op);
                    made.push(change.number);
                }
                self.journal_consumed += count as u64;
                self.collect_garbage();
            }
            SyncPoint::Dir { dir, before } => {
                let covered = self.covered(dir, before);
                let journal = std::mem::take(&mut self.journal);
                for (change, durable) in journal.into_iter().zip(covered) {
                    if durable {
                        self.apply_durable(&change.op);
                        made.push(change.number);
                    } else {
                        self.journal.push(change);
                    }
                }
                self.journal_consumed += made.len() as u64;
                self.collect_garbage();
            }
            SyncPoint::Everything { before } => {
                // It walks every node, and says which operations it made durable: those of
                // nodes nothing reaches go first, as after each change.
                self.collect_all_garbage();
                // Operations are numbered in the order they were made: what came before is a
                // prefix of each file's pending operations, and of the journal.
                for node in self.nodes.values_mut() {
                    let Node::File(FileNode {
                        durable,
                        pending,
                        consumed,
                        durable_modified,
                        ..
                    }) = node
                    else {
                        continue;
                    };
                    let count = pending.iter().take_while(|op| op.number < before).count();
                    for done in pending.drain(..count) {
                        apply(durable, &done.op);
                        *durable_modified = done.modified;
                        made.push(done.number);
                    }
                    *consumed += count as u64;
                }
                let count = self
                    .journal
                    .iter()
                    .take_while(|change| change.number < before)
                    .count();
                let committed: Vec<Logged> = self.journal.drain(..count).collect();
                for change in &committed {
                    self.apply_durable(&change.op);
                    made.push(change.number);
                }
                self.journal_consumed += count as u64;
                self.collect_garbage();
                made.sort_unstable();
                made.dedup();
            }
        }
        made
    }

    /// Which changes of the journal a sync of the directory `dir` makes durable in
    /// [`DirSync::Own`]: those that touch `dir` and come before `before`, and every earlier
    /// change of each directory that one of them touches, and so on. One for each change.
    ///
    /// Walking from the latest change back, each directory has a bound: every change of it
    /// below the bound is needed. A change that is needed raises the bound of each directory
    /// it touches to itself; one that touches every directory raises them all.
    fn covered(&self, dir: NodeId, before: u64) -> Vec<bool> {
        let mut bound = BTreeMap::from([(dir, before)]);
        // The highest bound, and the one that every directory has.
        let (mut highest, mut everywhere) = (before, 0);
        let mut covered = vec![false; self.journal.len()];
        for (at, change) in self.journal.iter().enumerate().rev() {
            let seq = change.seq;
            let dirs = change.op.dirs();
            let needed = seq < everywhere
                || if change.op.touches_all() {
                    seq < highest
                } else {
                    dirs.iter()
                        .any(|d| bound.get(d).is_some_and(|&limit| seq < limit))
                };
            if !needed {
                continue;
            }
            covered[at] = true;
            if change.op.touches_all() {
                everywhere = everywhere.max(seq);
            }
            for d in dirs {
                let limit = bound.entry(d).or_insert(0);
                *limit = (*limit).max(seq);
                highest = highest.max(*limit);
            }
        }
        covered
    }

    fn apply_durable(&mut self, op: &MetaOp) {
        match op {
            MetaOp::Link { dir, name, node } => {
                if let Ok(dir) = self.dir_mut(*dir) {
                    dir.durable.insert(name.clone(), *node);
                }
            }
            MetaOp::Unlink { dir, name, node } => {
                if let Ok(dir) = self.dir_mut(*dir)
                    && dir.durable.get(name) == Some(node)
                {
                    dir.durable.remove(name);
                }
            }
            MetaOp::Rename {
                from_dir,
                from_name,
                to_dir,
                to_name,
                node,
                ..
            } => {
                if let Ok(dir) = self.dir_mut(*from_dir)
                    && dir.durable.get(from_name) == Some(node)
                {
                    dir.durable.remove(from_name);
                }
                if let Ok(dir) = self.dir_mut(*to_dir) {
                    dir.durable.insert(to_name.clone(), *node);
                }
            }
            MetaOp::SetExecutable {
                node, executable, ..
            } => {
                if let Ok(file) = self.file_mut(*node) {
                    file.durable_executable = *executable;
                }
            }
            MetaOp::SetPrivate { node, .. } => {
                if let Ok(dir) = self.dir_mut(*node) {
                    dir.durable_private = true;
                }
            }
        }
    }

    pub(crate) fn read_at(&self, id: NodeId, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let live = &self.file(id)?.live;
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(live.len());
        let n = buf.len().min(live.len() - start);
        buf[..n].copy_from_slice(&live[start..start + n]);
        Ok(n)
    }

    pub(crate) fn len(&self, id: NodeId) -> io::Result<u64> {
        Ok(self.file(id)?.live.len() as u64)
    }

    /// The bytes all files hold, in their live images.
    fn used(&self) -> u64 {
        self.nodes
            .values()
            .map(|node| match node {
                Node::File(file) => file.live.len() as u64,
                Node::Dir(_) | Node::Symlink(_) => 0,
            })
            .sum()
    }

    fn check_growth(&mut self, id: NodeId, new_len: u64, capacity: Option<u64>) -> io::Result<()> {
        let Some(capacity) = capacity else {
            return Ok(());
        };
        // The count walks every node: those nothing reaches go first, as after each change.
        self.collect_all_garbage();
        let old_len = self.len(id)?;
        if new_len > old_len && self.used() + (new_len - old_len) > capacity {
            return Err(error(io::ErrorKind::StorageFull, "the disk is full"));
        }
        Ok(())
    }

    pub(crate) fn write_at(
        &mut self,
        id: NodeId,
        data: &[u8],
        offset: u64,
        capacity: Option<u64>,
    ) -> io::Result<()> {
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| error(io::ErrorKind::InvalidInput, "the write ends past 2^64"))?;
        self.check_growth(id, end.max(self.len(id)?), capacity)?;
        let (now, number) = (self.stamp(), self.number);
        let file = self.file_mut(id)?;
        apply_write(&mut file.live, offset, data)?;
        // Writing nothing changes nothing, as on the real systems.
        if !data.is_empty() {
            file.modified = now;
        }
        file.pending.push(Pending {
            op: DataOp::Write {
                offset,
                data: data.to_vec(),
            },
            modified: file.modified,
            number,
        });
        Ok(())
    }

    pub(crate) fn set_len(
        &mut self,
        id: NodeId,
        len: u64,
        capacity: Option<u64>,
    ) -> io::Result<()> {
        self.check_growth(id, len, capacity)?;
        let (now, number) = (self.stamp(), self.number);
        let file = self.file_mut(id)?;
        resize(&mut file.live, len)?;
        file.modified = now;
        file.pending.push(Pending {
            op: DataOp::SetLen(len),
            modified: now,
            number,
        });
        Ok(())
    }

    /// What the open file `id` is.
    pub(crate) fn file_metadata(&self, id: NodeId) -> io::Result<Metadata> {
        self.file(id)?;
        self.describe(id)
    }

    /// The live content of the file at `path`, or `None` if there is no such file.
    pub(crate) fn read_file(&self, path: &Path) -> Option<Vec<u8>> {
        let id = self.lookup(path).ok()?;
        self.file(id).ok().map(|file| file.live.clone())
    }

    /// Flips one byte of the durable image of the file at `path`, chosen by `rng`, and
    /// returns its offset; `None` if there is no such file or it is empty.
    ///
    /// The live image changes too if the file has no pending operations; otherwise the
    /// running host only sees the damage after a crash, as with a page cache.
    pub(crate) fn corrupt(&mut self, path: &Path, rng: &mut SimRng) -> Option<u64> {
        let id = self.lookup(path).ok()?;
        let file = self.file_mut(id).ok()?;
        if file.durable.is_empty() {
            return None;
        }
        let offset = rng.index(file.durable.len());
        let mask = u8::try_from(1 + rng.below(255)).unwrap_or(1);
        file.durable[offset] ^= mask;
        if file.pending.is_empty()
            && let Some(byte) = file.live.get_mut(offset)
        {
            *byte ^= mask;
        }
        Some(offset as u64)
    }

    /// A power loss: keeps what is durable and what the seed lets survive of the rest, then
    /// makes the live state the durable state. Returns what happened, for the trace.
    ///
    /// The operations whose numbers are in `never_issued` never happened (see the module
    /// `work`): of the journal, and of each file's pending operations, nothing survives
    /// from the first of them on, since what came after came later.
    ///
    /// `rng` decides what survives of the journal and of the data, and `times_rng` the
    /// modification times, so that drawing times shifts none of the other choices.
    pub(crate) fn crash(
        &mut self,
        never_issued: &[RangeInclusive<u64>],
        rng: &mut SimRng,
        times_rng: &mut SimRng,
        mode: CrashMode,
    ) -> String {
        // It walks every node: those nothing reaches go first, as after each change.
        self.collect_all_garbage();
        let issued = |number: u64| !never_issued.iter().any(|ops| ops.contains(&number));
        let journal = std::mem::take(&mut self.journal);
        self.journal_consumed += journal.len() as u64;
        let changes = match self.dir_sync {
            DirSync::Journal => {
                let upto = journal
                    .iter()
                    .position(|change| !issued(change.number))
                    .unwrap_or(journal.len());
                let kept = rng.index(upto + 1);
                for change in &journal[..kept] {
                    self.apply_durable(&change.op);
                }
                let mut changes = format!("kept {kept}/{upto} directory changes");
                if upto < journal.len() {
                    let _ = write!(changes, ", {} after the cut", journal.len() - upto);
                }
                changes
            }
            DirSync::Own => self.survive_by_directory(&journal, issued, rng),
        };
        let mut report = vec![changes];

        let ids: Vec<NodeId> = self.nodes.keys().copied().collect();
        for id in ids {
            let Some(Node::File(file)) = self.nodes.get_mut(&id) else {
                continue;
            };
            if !file.pending.is_empty() {
                let pending = std::mem::take(&mut file.pending);
                file.consumed += pending.len() as u64;
                let upto = pending
                    .iter()
                    .position(|op| !issued(op.number))
                    .unwrap_or(pending.len());
                let mut parts = Vec::new();
                if upto > 0 {
                    parts.push(survive(&mut file.durable, &pending[..upto], rng, mode));
                    // The time of the last synced operation, or of any pending one.
                    let pick = times_rng.index(upto + 1);
                    if let Some(chosen) = pick.checked_sub(1).and_then(|i| pending.get(i)) {
                        file.durable_modified = chosen.modified;
                    }
                    parts.push(format!("modified {pick}/{upto}"));
                }
                if upto < pending.len() {
                    parts.push(format!("{} after the cut", pending.len() - upto));
                }
                report.push(format!("node {id}: {}", parts.join(", ")));
            }
            file.live.clone_from(&file.durable);
            file.modified = file.durable_modified;
            file.executable = file.durable_executable;
            file.open = 0;
        }
        for node in self.nodes.values_mut() {
            if let Node::Dir(dir) = node {
                dir.live.clone_from(&dir.durable);
                dir.private = dir.durable_private;
            }
        }
        self.collect_garbage();
        report.join("; ")
    }

    /// Applies what a crash keeps of `journal`, the changes that no sync made durable, in
    /// [`DirSync::Own`], and says what it kept. `issued` tells whether an operation was
    /// issued.
    ///
    /// Each directory has the list of its changes, in order; a change of every directory is
    /// in every list. The seed picks a prefix of each list, which ends before the list's
    /// first change that was never issued. Then a change kept in one of its lists and not
    /// in another cuts each of its lists before itself, until no change does: it survives
    /// in all of its directories, or in none.
    fn survive_by_directory(
        &mut self,
        journal: &[Logged],
        issued: impl Fn(u64) -> bool,
        rng: &mut SimRng,
    ) -> String {
        let mut lists: BTreeMap<NodeId, Vec<usize>> = BTreeMap::new();
        for change in journal {
            for dir in change.op.dirs() {
                lists.entry(dir).or_default();
            }
        }
        // Where each change is in the lists of its directories.
        let mut places: Vec<Vec<(NodeId, usize)>> = Vec::with_capacity(journal.len());
        for (at, change) in journal.iter().enumerate() {
            let dirs = if change.op.touches_all() {
                lists.keys().copied().collect()
            } else {
                change.op.dirs()
            };
            let mut here = Vec::with_capacity(dirs.len());
            for dir in dirs {
                if let Some(list) = lists.get_mut(&dir) {
                    here.push((dir, list.len()));
                    list.push(at);
                }
            }
            places.push(here);
        }
        // How many changes of each list may survive, and how many do.
        let mut limits = BTreeMap::new();
        let mut keep = BTreeMap::new();
        for (&dir, list) in &lists {
            let limit = list
                .iter()
                .position(|&at| !issued(journal[at].number))
                .unwrap_or(list.len());
            limits.insert(dir, limit);
            keep.insert(dir, rng.index(limit + 1));
        }
        let drawn = keep.clone();
        let within = |counts: &BTreeMap<NodeId, usize>, (dir, place): &(NodeId, usize)| {
            counts.get(dir).is_some_and(|count| place < count)
        };
        loop {
            let mut shortened = false;
            for here in &places {
                let kept = here.iter().filter(|place| within(&keep, place)).count();
                if kept == 0 || kept == here.len() {
                    continue;
                }
                for (dir, place) in here {
                    if let Some(count) = keep.get_mut(dir)
                        && *count > *place
                    {
                        *count = *place;
                        shortened = true;
                    }
                }
            }
            if !shortened {
                break;
            }
        }
        let (mut survived, mut eligible) = (0, 0);
        for (change, here) in journal.iter().zip(&places) {
            eligible += usize::from(here.iter().all(|place| within(&limits, place)));
            if here.iter().all(|place| within(&keep, place)) {
                self.apply_durable(&change.op);
                survived += 1;
            }
        }
        let by_dir: Vec<String> = keep
            .iter()
            .map(|(dir, count)| {
                let limit = limits.get(dir).copied().unwrap_or(0);
                match drawn.get(dir) {
                    Some(first) if first != count => {
                        format!("{dir}: {count}/{limit} shortened from {first}")
                    }
                    _ => format!("{dir}: {count}/{limit}"),
                }
            })
            .collect();
        let mut report = format!("kept {survived}/{eligible} directory changes");
        if !by_dir.is_empty() {
            let _ = write!(report, " (by directory {})", by_dir.join(", "));
        }
        if eligible < journal.len() {
            let _ = write!(report, ", {} after the cut", journal.len() - eligible);
        }
        report
    }

    /// Forgets the nodes nothing can reach any more, once it holds twice as many nodes as
    /// it did the last time, and at least [`GARBAGE_MIN`]: each walk of every node costs as
    /// much as the disk holds, too much after each change of a disk of thousands.
    ///
    /// A node nothing reaches is never reached again: no entry names it, no handle holds
    /// it, and only a change of something reached can name a node. So keeping it a while
    /// changes no answer, but where every node is walked: a crash, a sync of the whole
    /// disk, and the count of the bytes it holds forget them first
    /// ([`Disk::collect_all_garbage`]), and see the nodes an eager collection leaves.
    fn collect_garbage(&mut self) {
        if self.nodes.len() >= self.collected.saturating_mul(2).max(GARBAGE_MIN) {
            self.collect_all_garbage();
        }
    }

    /// Forgets the nodes nothing can reach any more: not the live or durable tree, not the
    /// journal, not an open handle.
    fn collect_all_garbage(&mut self) {
        let mut reachable = std::collections::BTreeSet::new();
        let mut stack = vec![ROOT];
        for change in &self.journal {
            stack.extend(change.op.nodes());
        }
        for (&id, node) in &self.nodes {
            if let Node::File(file) = node
                && file.open > 0
            {
                stack.push(id);
            }
        }
        while let Some(id) = stack.pop() {
            if !reachable.insert(id) {
                continue;
            }
            if let Some(Node::Dir(dir)) = self.nodes.get(&id) {
                stack.extend(dir.live.values().chain(dir.durable.values()).copied());
            }
        }
        self.nodes.retain(|id, _| reachable.contains(id));
        self.mounted.retain(|id, _| reachable.contains(id));
        self.collected = self.nodes.len();
    }
}

/// Applies to `durable`, a file's durable image, what a crash keeps of its pending
/// operations `pending`, and says what it kept.
///
/// Changes of length survive in order: those of a prefix of the operations, the first
/// `lengths`, the last possibly torn inside what it added. The bytes of a write survive
/// within those lengths; a write after them lands only on bytes that the file held without
/// a break since. See "The model" in the module's documentation.
fn survive(
    durable: &mut Vec<u8>,
    pending: &[Pending],
    rng: &mut SimRng,
    mode: CrashMode,
) -> String {
    let count = pending.len();
    let lengths = rng.index(count + 1);
    // In `Prefix`, the bytes of the first `bytes` operations survive: usually of all those
    // whose lengths did; sometimes fewer, the length having gone ahead of the data.
    let bytes = if mode == CrashMode::Prefix && lengths > 0 && rng.chance(ZERO_TAIL_CHANCE) {
        rng.index(lengths)
    } else {
        lengths
    };
    // The writes whose bytes survived, and where each was torn.
    let mut landed = Vec::new();
    let mut length_before_last = durable.len() as u64;
    for (i, Pending { op, .. }) in pending[..lengths].iter().enumerate() {
        length_before_last = durable.len() as u64;
        apply_length(durable, op);
        let DataOp::Write { offset, .. } = op else {
            continue;
        };
        let (lands, may_tear) = match mode {
            // Only the last write of the prefix may be torn.
            CrashMode::Prefix => (i < bytes, i + 1 == bytes),
            CrashMode::AnySubset => (rng.chance(0.5), true),
        };
        if lands {
            let cut = if may_tear {
                tear(op, *offset, rng)
            } else {
                None
            };
            if apply_bytes(durable, op, cut, u64::MAX) {
                landed.push((i, cut));
            }
        }
    }
    let length_cut = lengths
        .checked_sub(1)
        .and_then(|last| tear(&pending[last].op, length_before_last, rng));
    if mode == CrashMode::AnySubset {
        // A write whose change of length was lost lands only on bytes that the file held
        // without a break since the last change of length that survived: never past its
        // length then, never on what a later change of length, lost too, had cut. Its other
        // bytes went to blocks that the file never got.
        let mut held = durable.len() as u64;
        for (i, Pending { op, .. }) in pending.iter().enumerate().skip(lengths) {
            match op {
                DataOp::SetLen(len) => held = held.min(*len),
                DataOp::Write { offset, .. } => {
                    if *offset < held && rng.chance(0.5) {
                        let cut = tear(op, *offset, rng);
                        if apply_bytes(durable, op, cut, held) {
                            landed.push((i, cut));
                        }
                    }
                }
            }
        }
    }
    let mut report = format!("lengths of {lengths}/{count}");
    if let Some(cut) = length_cut {
        durable.truncate(usize::try_from(cut).unwrap_or(usize::MAX));
        let _ = write!(report, " torn at {cut}");
    }
    let landed: Vec<String> = landed
        .iter()
        .map(|&(i, cut)| match cut {
            Some(cut) => format!("{} torn at {cut}", i + 1),
            None => (i + 1).to_string(),
        })
        .collect();
    report + &format!(", bytes of [{}]", landed.join(", "))
}

/// Where to tear the write `op`, if at all: half the time, at a sector boundary strictly
/// inside it and past `above`, if there is one. With `above` at the write's offset, that is
/// any boundary inside the write; at the length of the file before it, any boundary inside
/// what it added.
fn tear(op: &DataOp, above: u64, rng: &mut SimRng) -> Option<u64> {
    let DataOp::Write { offset, data } = op else {
        return None;
    };
    let end = offset.saturating_add(data.len() as u64);
    let first = ((*offset).max(above) / SECTOR_SIZE + 1) * SECTOR_SIZE;
    if first >= end || !rng.chance(0.5) {
        return None;
    }
    let boundaries = (end - 1 - first) / SECTOR_SIZE + 1;
    Some(first + rng.below(boundaries) * SECTOR_SIZE)
}

/// The length of a file of length `len` after `op`: a write that goes past the end extends
/// it.
fn length_after(len: u64, op: &DataOp) -> u64 {
    match op {
        DataOp::Write { offset, data } => len.max(offset.saturating_add(data.len() as u64)),
        DataOp::SetLen(to) => *to,
    }
}

/// Applies the change of length of `op` alone: a cut, or an extension with zeros.
fn apply_length(image: &mut Vec<u8>, op: &DataOp) {
    let result = resize(image, length_after(image.len() as u64, op));
    // Every operation was applied to the live image before, so it fits in memory.
    debug_assert!(result.is_ok());
}

/// Puts the bytes of the write `op` into `image`, those before the absolute offset `cut` if
/// it is torn, and before `limit`; never past the end of `image`, whose length it leaves.
/// Returns whether any byte landed.
fn apply_bytes(image: &mut [u8], op: &DataOp, cut: Option<u64>, limit: u64) -> bool {
    let DataOp::Write { offset, data } = op else {
        return false;
    };
    let end = offset
        .saturating_add(data.len() as u64)
        .min(cut.unwrap_or(u64::MAX))
        .min(limit)
        .min(image.len() as u64);
    let (Ok(start), Ok(end)) = (usize::try_from(*offset), usize::try_from(end)) else {
        return false;
    };
    if end <= start {
        return false;
    }
    image[start..end].copy_from_slice(&data[..end - start]);
    true
}

/// Applies `op` whole, as a sync makes it durable.
fn apply(image: &mut Vec<u8>, op: &DataOp) {
    let result = match op {
        DataOp::Write { offset, data } => apply_write(image, *offset, data),
        DataOp::SetLen(len) => resize(image, *len),
    };
    // Every operation was applied to the live image before, so it fits in memory.
    debug_assert!(result.is_ok());
}

fn apply_write(image: &mut Vec<u8>, offset: u64, data: &[u8]) -> io::Result<()> {
    let start = usize::try_from(offset).map_err(|_| {
        error(
            io::ErrorKind::StorageFull,
            "a simulated file must fit in memory",
        )
    })?;
    let end = start + data.len();
    if image.len() < end {
        image.resize(end, 0);
    }
    image[start..end].copy_from_slice(data);
    Ok(())
}

fn resize(image: &mut Vec<u8>, len: u64) -> io::Result<()> {
    let len = usize::try_from(len).map_err(|_| {
        error(
            io::ErrorKind::StorageFull,
            "a simulated file must fit in memory",
        )
    })?;
    image.resize(len, 0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    use super::{CrashMode, DirSync, Disk, Syncs};
    use crate::sim::SimRng;

    #[test]
    fn a_closed_file_only_the_journal_names_is_kept_for_a_crash_that_undoes_its_removal() {
        // Neither its creation nor its removal was synced, its bytes were: a crash keeps
        // none, the creation alone, or both. Closed and removed, the file is named by the
        // journal alone, which must keep it.
        let mut outcomes = BTreeSet::new();
        for seed in 0..40 {
            let syncs = Syncs {
                dir: DirSync::Journal,
                file_system: true,
            };
            let mut disk = Disk::new(SystemTime::UNIX_EPOCH, Duration::ZERO, true, 1, true, syncs);
            disk.begin();
            disk.create_dir_all(Path::new("/d")).unwrap();
            let synced = disk.sync_dir(Path::new("/")).unwrap();
            disk.commit(synced);
            disk.begin();
            let id = disk.open(Path::new("/d/gone"), true, true, false).unwrap();
            disk.begin();
            disk.write_at(id, b"data", 0, None).unwrap();
            let synced = disk.sync_data(id).unwrap();
            disk.commit(synced);
            disk.close(id);
            disk.begin();
            disk.remove(Path::new("/d/gone"), false).unwrap();
            let (mut rng, mut times) = (SimRng::derive(seed, "crash"), SimRng::derive(seed, "t"));
            disk.crash(&[], &mut rng, &mut times, CrashMode::Prefix);
            let kept = disk.read_file(Path::new("/d/gone"));
            assert!(
                matches!(kept.as_deref(), None | Some(b"data")),
                "seed {seed}: {kept:?}"
            );
            outcomes.insert(kept);
        }
        assert_eq!(outcomes.len(), 2, "it sometimes comes back: {outcomes:?}");
    }
}
