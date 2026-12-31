//! The portable core of the virtual working copy.
//!
//! A workspace shows a **base** tree, changed by what was written in it. Directories and
//! files appear at once, from the entries of the base's trees alone (names, kinds, sizes),
//! and a file's content is fetched the first time it is opened. This crate is that
//! workspace, with no code of any operating system: a mount backend (FUSE on Linux, NFS
//! and the projected file system of Windows later) translates its system's requests into the calls of [`RequestFs`], which
//! [`Vfs`] answers.
//!
//! # The parts
//!
//! - **The source** ([`Source`]): where the base's objects come from, the nodes of its trees
//!   and the contents of its files, by id, as the node daemon's cache gives them.
//! - **The content cache** ([`FileCache`]): the contents of unchanged files, one read-only
//!   file per content, shared by every workspace of a machine. A file is fetched into it
//!   when it is first opened; a backend can pass these files through to the kernel.
//! - **The inodes**: each entry the system asks for gets an inode number. An inode is
//!   virtual (known from its directory's tree, nothing loaded), a loaded directory (its tree
//!   read, its entries numbered), or changed (owned by the overlay). A directory's entries
//!   are numbered together when it is first read, a block of consecutive numbers in the
//!   order of their names, which the overlay records once: so numbers stay the same across
//!   restarts, and an inode that holds no change can be dropped from memory at any time and
//!   made again from its number. The core never relies on `FORGET` (NFS has none): past a
//!   bound, it drops unchanged inodes that no handle holds.
//! - **The overlay** ([`Overlay`], [`StoreOverlay`]): what the workspace changed. The first
//!   write, cut or open to write of a file copies it into the overlay; a changed inode and
//!   every directory above it are owned by the overlay from then on, so that what may have
//!   changed is always the overlay's directories, and nothing else. The state is kept in
//!   memory and handed to the overlay in groups, without waiting; `fsync` makes it durable.
//! - **The journal** ([`JournalEntry`], [`JournalToken`]): every change, in order, with
//!   tokens that say how far a reader has seen.
//! - **The status** ([`Status`]): the files that differ from the base, found by going down
//!   the overlay's directories only, with a file rewritten with the bytes it had found
//!   unchanged by its hash. A status is kept until the journal moves.
//!
//! # The rules of the core
//!
//! - It never assumes it saw every write: [`Vfs::notify_changed`] takes word that a path
//!   changed behind it, as a backend that passes writes through to the kernel must give.
//! - The overlay is a trait: the core's own store, or the real disk for a system that owns
//!   the changed files.
//! - It relies on no FUSE-only feature: no `FORGET`, no passthrough, no takeover needed.
//! - Lookup may ignore case ([`Options::case_insensitive`]), for the systems whose file
//!   systems do.
//! - It tells a backend what the kernel may hold that a change made stale
//!   ([`Invalidation`]), so that it sends the notifications of its protocol.
//!
//! # Moving the base
//!
//! [`Vfs::move_base`] moves a workspace from its base to another tree, keeping what the
//! workspace changed. Its cost follows what differs between the two trees and what the
//! workspace loaded or changed there, never the size of the trees: it compares the trees
//! going down only where they differ, and goes into a directory only if the core numbered
//! its entries or the overlay changed it. Below any other, the workspace shows the new tree
//! as it is, without reading it. A directory it goes into lists the new tree's entries from
//! the old ones and what differs, made when they are next needed.
//!
//! An entry the workspace didn't change takes the new tree's. It keeps its inode number if
//! it stays of its kind (file, directory, link); otherwise its number goes and the new entry
//! gets another. A path the workspace changed is merged, with the old base as the base of
//! the merge, the workspace as one side and the new tree as the other:
//!
//! - A side that didn't change takes the other's; two sides that changed alike stay so, and
//!   a path whose change in the workspace is the new tree's is no longer a change.
//! - A file both sides changed is merged by kind (regular or executable) and by content.
//!   Contents are merged line by line if all three are text and none is larger than
//!   [`Options::max_merge_bytes`], by the ladder of `urd-text`, which settles what conflicts
//!   it can (see below): a clean merge becomes the file ([`MoveReport::merged`]); otherwise
//!   the file holds the merge with conflict markers, the lines of each clash left between
//!   them, named by [`MoveLabels`]. A file made on both sides is merged so too, from an
//!   empty base.
//! - Where the sides can't be combined, the workspace keeps what it has, and the move
//!   reports a [`Conflict`] with the three sides: a content that is not text or too large, a
//!   kind changed both ways, a link changed on one side, a file removed in the workspace and
//!   changed in the new tree (it stays removed; for a directory, one conflict for each file
//!   the new tree made or changed in it), a file changed in the workspace and removed in the
//!   new tree (it stays), a file in the workspace where the new tree has a directory, or a
//!   directory where it has a file (the workspace's stays, and the new tree's is not there).
//! - A directory the new tree removed goes, unless the workspace has changes in it.
//!
//! The ladder takes the rules of the attributes file (`.urdattributes`) at the root of the
//! new tree, if it holds one, and what the caller gives in [`Merging`] to
//! [`Vfs::move_base_with`] ([`Vfs::move_base`] gives nothing): the commands the client may
//! run (a formatter runs during the move, outside its lock; the command of a file the
//! rule `regenerate` names is only named, in [`MoveReport::regenerate`], the file holding
//! the new tree's, for the caller to run after: [`ConflictKind::Regenerate`]), a
//! syntax-tree merge, and the known resolutions ([`Resolutions`]). Each file whose
//! conflicts the ladder settled, in part or all, is in [`MoveReport::resolved`], with
//! what each step settled; a command the attributes declare for a file whose conflicts
//! reached its step, which the caller's commands do not allow, is skipped, and named in
//! [`MoveReport::refused`]. Given known resolutions, the workspace keeps, in memory, the
//! conflicts each move left in files ([`MAX_RECORDS`] files at most); a later move to a
//! tree that holds such a file as the workspace does, as after its commit, learns what
//! took each conflict's place, and keeps it ([`MoveReport::learned`]).
//!
//! Every entry the move changed shows the time of the move, and so does every directory
//! with a change below it. The move gives the kernel an [`Invalidation`] for each entry
//! whose number changed or went, and for each inode whose attributes, content or entries
//! changed. A name the kernel looked up and found absent is an entry too: the move names
//! those of the directories it goes into; a backend that keeps negative entries elsewhere
//! raises its kernel's epoch after a move. A handle open on a file whose content the move
//! changed reads the new content, except one that passes reads through to the kernel,
//! which reads the content it opened until it is opened again.
//!
//! The move is durable as one step, when it returns: the overlay takes it as one group,
//! and its merges are in files of their own, synced before. After a crash, the workspace
//! is on the old base or the new one, never between; its base is the overlay's
//! [`Snapshot::workspace`], and moving again to the new one finishes a move cut short.
//!
//! A token of the journal taken before a move stays complete after it: the move adds a
//! [`JournalKind::Notified`] entry for each path whose file or whose change it changed, or
//! for a directory it didn't go into, which stands for every path below it. A status
//! after the move compares with the new base.
//!
//! Lookups that ignore case are not looked at by a move: a name of the new tree that
//! differs from one of the workspace only by case shows as a second entry.
//!
//! A conflict a tree holds shows as every working copy shows it ([`urd_wc::conflict`]):
//! one file of markers at its path, or its sides beside it, taken for the base's entries.
//! A move compares the trees as they show: onto a conflict, its files appear; off it, they
//! go, a file the workspace made at its path merged with the new tree's.
//! [`Vfs::render_conflict`] gives what a conflict shows as, for a daemon that records it.
//!
//! Paths inside the core are paths of the repository ([`RepoPath`](urd_types::path::RepoPath))
//! and names; files are reached only through the environment of `urd-env`.

mod cache;
mod conflict;
mod error;
mod journal;
mod log;
mod merging;
mod overlay;
mod request;
mod source;
mod status;
mod store;
mod vfs;

pub use cache::FileCache;
pub use conflict::{Conflict, ConflictKind, MoveLabels, MoveReport, Refused, Regenerate, Resolved};
pub use error::{Errno, VfsError};
pub use journal::{JournalEntry, JournalKind, JournalToken, ParseTokenError, Since};
pub use log::LOG_FILES;
pub use merging::{
    MAX_RECORDS, MAX_RESOLUTION_BYTES, MAX_RESOLUTIONS, MAX_STORE_BYTES, Merging, RESOLUTIONS_FILE,
    ResolutionStore, Resolutions,
};
pub use overlay::{
    Durability, NodeRecord, NodeWhat, Overlay, PinRecord, Snapshot, StateOp, WorkspaceRecord,
};
pub use request::{
    Attr, DirEntry, Entry, Kind, OpenFlags, Opened, ROOT, RenameFlags, RequestFs, SetAttr, StatFs,
    TimeSet,
};
pub use source::{MemSource, Source};
pub use status::{Change, FileInfo, Status, StatusSince};
pub use store::{FILES_DIR, STATE_DIR, StateStore, StoreOverlay};
pub use vfs::{
    Access, COOKIE_DOT, COOKIE_DOTDOT, Caller, Invalidation, Lookups, Options, Owner, Vfs, access,
    cookie_of,
};
