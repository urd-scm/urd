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
//! Paths inside the core are paths of the repository ([`RepoPath`](urd_types::path::RepoPath))
//! and names; files are reached only through the environment of `urd-env`.

mod cache;
mod error;
mod journal;
mod overlay;
mod request;
mod source;
mod status;
mod store;
mod vfs;

pub use cache::FileCache;
pub use error::{Errno, VfsError};
pub use journal::{JournalEntry, JournalKind, JournalToken, ParseTokenError, Since};
pub use overlay::{NodeRecord, NodeWhat, Overlay, Snapshot, StateOp, WorkspaceRecord};
pub use request::{
    Attr, DirEntry, Entry, Kind, OpenFlags, Opened, ROOT, RenameFlags, RequestFs, SetAttr, StatFs,
    TimeSet,
};
pub use source::{MemSource, Source};
pub use status::{Change, FileInfo, Status, StatusSince};
pub use store::{FILES_DIR, STATE_DIR, StateStore, StoreOverlay};
pub use vfs::{Invalidation, Options, Vfs};
