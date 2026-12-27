//! The overlay: what the workspace changed, behind [`Overlay`].
//!
//! The core keeps its state in memory, and tells the overlay each change as a group of
//! [`StateOp`]s, in order, without waiting: a call that changes the tree answers at once.
//! The overlay makes them durable at [`Overlay::sync`], which the core calls for `fsync`,
//! and which a daemon calls now and then. After a crash, the overlay gives back the groups
//! up to some point, each whole or not at all: the state of the workspace at some moment
//! after its last sync.
//!
//! The state is made of these records:
//!
//! - the **workspace**: its base tree, and the time shown for the base's entries;
//! - a **node** for each inode that changed ([`NodeRecord`]): a file copied into the overlay,
//!   a file or a directory moved or with other attributes, a new file, link or directory;
//! - the **deltas** of each directory the overlay owns: for a name, the inode now there, or
//!   nothing where the directory's tree had an entry that was removed. A directory's entries
//!   are those of the tree it came from, changed by its deltas;
//! - the **blocks** of numbers: the first inode number of the entries of a directory of the
//!   base, numbered together, in the order of their names, when it was first listed, and
//!   the tree they were numbered in, once a move of the base gave the directory another;
//! - the **pins** of a directory whose tree a move of the base changed: for a name, the
//!   number of its entry where its block doesn't give it (a new entry, or one of another
//!   kind), or that the block's number is no longer valid; and when the move changed it;
//! - the **journal** ([`JournalEntry`]), the first number of each run, and the **high
//!   mark** of inode numbers: no number at or above it was given.
//!
//! A changed file's content is in a file of the overlay of its own, named by a number of its
//! own: its inode number, or, once a move of the base merged the file, the number of the
//! file holding the merge (numbers given as inode numbers are, so never twice).

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use urd_types::id::{ContentId, TreeId};
use urd_types::path::Name;

use crate::error::VfsError;
use crate::journal::JournalEntry;

/// The workspace: its base, and when it was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkspaceRecord {
    /// The tree the workspace shows, changed by its overlay.
    pub base: TreeId,
    /// The time shown for the entries of the base, which carry none.
    pub created: SystemTime,
}

/// What a changed inode is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeWhat {
    /// A file whose content is still the base's: it moved, or its attributes changed.
    BaseFile {
        /// Its content.
        content: ContentId,
        /// Its size.
        size: u64,
    },
    /// A link whose target is still the base's content: it moved, or its times changed.
    BaseSymlink {
        /// Its target, as a content.
        content: ContentId,
        /// The length of its target.
        size: u64,
    },
    /// A file whose content is in a file of the overlay.
    File {
        /// The number of that file: `None` for the inode's own number.
        file: Option<u64>,
    },
    /// A link.
    Symlink {
        /// Its target, as given.
        target: Vec<u8>,
    },
    /// A directory the overlay owns: the entries of `original`, changed by its deltas.
    Dir {
        /// The tree it came from; none for a directory made in the workspace.
        original: Option<TreeId>,
        /// The time a move of the base changed what is below it without going down into it:
        /// the entries of its tree show that time at least.
        stamp: Option<SystemTime>,
    },
}

/// What a move of the base set for an entry of the tree of a directory with a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinRecord {
    /// The number of the entry; `None` where the tree has no entry of that name any more,
    /// so the number the block gives the name is no longer valid.
    pub ino: Option<u64>,
    /// When the move changed the entry: the time it shows.
    pub time: SystemTime,
    /// For a directory: when a move changed what is below it without going down into it.
    /// Everything below shows that time at least.
    pub below: Option<SystemTime>,
}

/// The record of a changed inode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeRecord {
    /// What it is.
    pub what: NodeWhat,
    /// Its permission bits.
    pub perm: u16,
    /// The time of the last change to its content.
    pub mtime: SystemTime,
    /// The time of the last change to the inode.
    pub ctime: SystemTime,
}

/// A change to the overlay's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StateOp {
    /// Sets the workspace.
    Workspace(WorkspaceRecord),
    /// Sets the record of an inode.
    Node(u64, NodeRecord),
    /// Removes the record of an inode.
    RemoveNode(u64),
    /// Sets what a directory holds at a name: an inode, or nothing where its tree has an
    /// entry.
    Delta {
        /// The directory.
        dir: u64,
        /// The name.
        name: Name,
        /// The inode there, or `None` for an entry of the tree removed.
        ino: Option<u64>,
    },
    /// Removes a delta: the directory's tree says again what is at the name.
    RemoveDelta {
        /// The directory.
        dir: u64,
        /// The name.
        name: Name,
    },
    /// Sets the first number of the block of a directory's entries.
    Block {
        /// The directory.
        dir: u64,
        /// The number of its first entry.
        first: u64,
        /// The tree whose entries the block numbers, in the order of their names: `None` for
        /// the directory's own tree.
        tree: Option<TreeId>,
    },
    /// Removes the block of a directory that is gone.
    RemoveBlock(u64),
    /// Sets the pin of a name of a directory.
    Pin {
        /// The directory.
        dir: u64,
        /// The name.
        name: Name,
        /// The pin.
        pin: PinRecord,
    },
    /// Removes the pin of a name of a directory.
    RemovePin {
        /// The directory.
        dir: u64,
        /// The name.
        name: Name,
    },
    /// Adds an entry to the journal.
    Journal(JournalEntry),
    /// Removes the entry of the journal of this number.
    RemoveJournal(u64),
    /// Records the first number of a run.
    Run {
        /// The run.
        run: u64,
        /// Its first number.
        start: u64,
    },
    /// Raises the high mark of inode numbers.
    HighWater(u64),
}

/// What a change made durable outlives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Durability {
    /// A crash of the daemon: the change is in the operating system, which writes it to the
    /// disk in its own time. A power cut may lose it, with everything after it. For the
    /// replies of a mount whose kernel outlives the daemon but not the machine, as a client
    /// of NFS on the same machine.
    Process,
    /// A power cut: the change is on the disk. For a program's `fsync`.
    Disk,
}

/// The whole state of an overlay, as it was found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// The workspace, or `None` for a new one.
    pub workspace: Option<WorkspaceRecord>,
    /// The records of the changed inodes.
    pub nodes: BTreeMap<u64, NodeRecord>,
    /// The deltas, by directory.
    pub deltas: BTreeMap<u64, BTreeMap<Name, Option<u64>>>,
    /// The first number of each directory's block.
    pub blocks: BTreeMap<u64, u64>,
    /// The tree each block numbers, where it isn't the directory's own.
    pub numbering: BTreeMap<u64, TreeId>,
    /// The pins, by directory.
    pub pins: BTreeMap<u64, BTreeMap<Name, PinRecord>>,
    /// The journal.
    pub journal: Vec<JournalEntry>,
    /// The first number of each run.
    pub runs: BTreeMap<u64, u64>,
    /// The high mark of inode numbers.
    pub high_water: u64,
}

/// Where the changes of a workspace live: the core's own store ([`StoreOverlay`]) now; the
/// real disk, for a backend whose system owns the changed files, later.
///
/// [`StoreOverlay`]: crate::StoreOverlay
pub trait Overlay: Send + Sync + 'static {
    /// A file of the overlay, read and written at offsets.
    type File: urd_env::File;

    /// The state the overlay holds.
    ///
    /// # Errors
    ///
    /// If the store fails, or holds what this code can't read.
    fn load(&self) -> impl Future<Output = Result<Snapshot, VfsError>> + Send;

    /// Applies a group of changes to the state, whole and in order after the groups before,
    /// without waiting for it to be durable.
    ///
    /// # Errors
    ///
    /// If the store failed or refuses the group: then the overlay may have applied part of
    /// what came before, and a sync fails.
    fn apply(&self, ops: Vec<StateOp>) -> io::Result<()>;

    /// Makes every group applied before durable, with the files the overlay made: their
    /// names, not their contents, which [`urd_env::File::sync_data`] makes durable. Then
    /// removes the files whose removal was asked before.
    ///
    /// # Errors
    ///
    /// If the disk or the store fails.
    fn sync(&self) -> impl Future<Output = io::Result<()>> + Send;

    /// Makes every group applied before durable to `level`, with the files the overlay made,
    /// as [`sync`](Self::sync) does: by default, a sync, which is durable to both.
    ///
    /// # Errors
    ///
    /// If the disk or the store fails.
    fn persist(&self, level: Durability) -> impl Future<Output = io::Result<()>> + Send {
        let _ = level;
        self.sync()
    }

    /// Makes the empty file numbered `ino` (an inode's own number, or one given to a file),
    /// or empties the one there.
    ///
    /// # Errors
    ///
    /// If the disk fails.
    fn create_file(&self, ino: u64) -> io::Result<Self::File>;

    /// Makes the file numbered `ino` a copy of the file at `from`, a path of the same
    /// file system as the content cache: a clone where the file system can, a copy
    /// otherwise.
    ///
    /// # Errors
    ///
    /// If the disk fails.
    fn copy_file(&self, ino: u64, from: &Path) -> io::Result<Self::File>;

    /// Opens the file numbered `ino`, to read and write.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::NotFound`] if there is none, or the disk fails.
    fn open_file(&self, ino: u64) -> io::Result<Self::File>;

    /// Removes the file numbered `ino`, once the groups applied before are durable: a
    /// crash before that finds the file still there.
    ///
    /// # Errors
    ///
    /// If the disk fails.
    fn remove_file(&self, ino: u64) -> io::Result<()>;

    /// The numbers of the files the overlay holds, for a check at opening.
    ///
    /// # Errors
    ///
    /// If the disk fails.
    fn files(&self) -> io::Result<Vec<u64>>;

    /// The path of the file numbered `ino`, for a backend that passes reads through.
    fn file_path(&self, ino: u64) -> Option<PathBuf>;
}
