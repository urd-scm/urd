//! The working copy: which of its files differ from a base tree.
//!
//! A working copy is a directory where a person's files live. Status and commit ask one
//! question of it: **which files differ from the tree of the base changeset?** The honest
//! answer reads every file and hashes it. That is too slow to do each time, so a **stat
//! cache** keeps, for each file, what it looked like when it was last read (its size and
//! modification time) and what it held. A file that still looks the same is taken as
//! unchanged, without reading it. That shortcut is where version control systems go wrong,
//! and this crate is about taking it only when it is safe.
//!
//! Nothing here writes to the working copy.
//!
//! # The model
//!
//! - A working copy is a directory, `root`. A file in it is named by its
//!   [`RepoPath`](urd_types::path::RepoPath): its path from `root`, with `/` between names
//!   whatever the system.
//! - What is tracked: **regular files** and **symbolic links**. Directories are only the way
//!   to them: an empty directory is nothing.
//! - A file's **state** is its content id, size and kind ([`FileState`]):
//!   - a regular file: the id of its bytes; executable or regular by its executable bit.
//!     Where the system keeps no such bit (Windows), the kind is the one the base has for
//!     the path, and regular for a new file;
//!   - a link: kind `Symlink`; its content is its **target as text**: UTF-8, with `/`
//!     between names (on Windows, a `\` in the target becomes `/`), and its size the length
//!     of that text. Links are never followed: a link to a directory is a link.
//! - What can't be tracked is a **problem** ([`Problem`]), reported and never silently
//!   skipped: a name that can't be part of a `RepoPath` (not UTF-8, refused by `urd-types`,
//!   too long), anything but a file, a directory or a link (a socket, a device, a named
//!   pipe), a link whose target is not UTF-8, a regular file larger than
//!   [`MAX_PAYLOAD_LEN`](urd_types::frame::MAX_PAYLOAD_LEN), and a file that never held
//!   still while it was read. A path with a problem has no change: it is neither removed
//!   nor unchanged.
//! - The **base** is reached through [`BaseTree`], one directory at a time, so that this
//!   crate needs no store. [`MemBase`] holds one in memory.
//! - The **filter** ([`Filter`]) says which paths that the base lacks are left out
//!   (ignored files); a directory left out is not entered. A path that the base holds is
//!   never left out: the filter is only asked about what the base lacks. One directory is
//!   always left out, on both sides: the one at the root that [`Options::admin_dir`] names
//!   (`.urd` by default), where Urd keeps its own files.
//!
//! [`status`] answers the question; [`read_verified`] reads a file for a commit, and checks
//! that it still holds what the status said.
//!
//! # Reading a file
//!
//! Files change while the scan runs. A file is read like this: the metadata of the open
//! file, its bytes, then the metadata of the open file and of its path again. If its size,
//! time or kind moved, it is read again, a few times; if it never holds still, it is a
//! problem. A file that was listed and is gone when it is read was removed meanwhile, and
//! is absent. Any other failure to list a directory or to read a file fails the whole
//! status: a file that could not be read is never reported as removed or unchanged.
//!
//! # The rule of trust
//!
//! The cache records the machine's **boot** in which its entries were read
//! ([`Env::boot`](urd_env::Env::boot)), and keeps, for each file and link: its kind (file
//! or link), size, modification time, **id** ([`Metadata::id`](urd_env::Metadata::id), if
//! the system gives one), content id, and `checked`, the reading of
//! [`Env::now`](urd_env::Env::now) taken **before** its metadata was read for the reading
//! that made the entry. A file is taken from the cache, and not read, only if all of these
//! hold:
//!
//! 1. the cache was read in the machine's current **boot**. When the system can't tell its
//!    boot, or fails to, no entry is trusted;
//! 2. the file has the entry's kind, size and modification time;
//! 3. it is **the same file**: it has the entry's id. A file whose id can't be told now is
//!    not the one an entry with an id describes, nor the reverse; an entry and a file that
//!    both have none pass this rule, and rule 5 applies;
//! 4. the entry is **settled**: `checked ≥ modified + settle`, where `settle` is an option
//!    ([`Options::settle`]), two minutes by default;
//! 5. **only where the entry or the file has no id**, the entry is settled after its
//!    **directory** too: `checked ≥ D + settle`, where `D` is the modification time that the
//!    directory holding the file has now (the time its entries last changed). If that time
//!    can't be told, as for files directly in a root given as a link, the file is read.
//!
//! Otherwise the file is read and hashed, and its entry replaced, with a new `checked`.
//! Entries of paths that are gone are dropped, and the cache records the boot of this
//! status: after a boot that changed, every file is read once, and the next statuses trust
//! what it read. Why this is enough:
//!
//! - **Two changes within one tick of the file system's clock** give the file one time.
//!   If it was read long after its time, a later change gives it a later time: the clock
//!   moved on by more than a tick. If it was read soon after its time, the entry is not
//!   settled (rule 4), and the file is read again next time.
//! - **A power cut, or a crash of the system,** can leave a file with the size and time
//!   that were recorded and other bytes: zeros, or an older content. It can also do the
//!   reverse: keep bytes written after the entry was read, and give the file back the time
//!   it had at its last sync, the recorded one (see
//!   [`Metadata::modified`](urd_env::Metadata::modified)). Nothing in the file tells either
//!   from a file that never changed. But either changes the boot, and rule 1 then trusts
//!   no entry read before.
//! - **A system that can't tell its boot** (`Env::boot` fails) never trusts its cache:
//!   every status reads every file. Nothing else tells whether a power cut came between two
//!   statuses.
//! - **A file renamed over another** keeps its own time: a file of the same size and time
//!   as the one it replaced passes rule 2. Where files have ids, it fails rule 3: the two
//!   files existed at the same time, so their ids differ. So does a whole directory moved
//!   over or swapped with another: each of its files has another id than the one recorded
//!   at its path. Where they have none, a rename changes the entries of the directory, and
//!   so its time, which rule 5 sees: a file is only trusted when its directory's entries
//!   have not changed since `settle` before it was read.
//! - **An id taken again**: once a file is removed, a later file may get its id. The later
//!   file was made after the entry was checked, which was at least `settle` after the
//!   recorded time: its time is later, unless set on purpose (see below), and rule 2 sees
//!   it.
//! - **A time in the future** of [`Env::now`](urd_env::Env::now) is never settled. The file
//!   system's clock and the machine's may disagree: every rule here only ever errs towards
//!   reading the file.
//!
//! **The known limits.** The boot is the machine's, and only the machine's
//! ([`Env::boot`](urd_env::Env::boot) says so): a working copy on a disk that can lose its
//! power on its own, as a removable drive pulled out or a file server that crashes, can
//! lose writes while the machine runs on, and then a trusted entry can be wrong. The rule
//! also can't see a file whose time was set back on purpose to the recorded one with the
//! same size (as `cp -p`, `rsync -t` and archive tools do): over the same file, or, where
//! files have ids, in place of one that was removed if the new file took its id. Where
//! files have no ids, it can't see a whole directory moved over or swapped with another
//! whose files have the same sizes and times (only the directory that holds a file is
//! looked at, not the ones above it). Nor can it see a clock set back so far that a change
//! lands on a recorded time. The file systems' times have a coarse resolution (up to two
//! seconds), and the file system's clock may lag the machine's (on a file server): `settle`
//! must exceed both together.
//!
//! Rule 5 has a cost where files have no ids: when a directory's entries change (a file
//! created, removed or renamed in it), every file in it is read at each status during
//! `settle`, and once more after. Where they have ids, only the files that changed are
//! read.
//!
//! # The cache file
//!
//! [`StatCache::load`] and [`StatCache::save`] keep the cache in a file. It is a shortcut,
//! never a source of truth: a file that is missing, cut short, damaged or of another
//! version loads as an empty cache, never as a partly trusted one, and only a disk error is
//! an error. A save replaces the file atomically and durably. Its layout is private to this
//! crate.
//!
//! # Not handled
//!
//! - Writing to the working copy: checkout, restoring a file.
//! - Ignore files and their syntax; sparse working copies.
//! - Names that differ from the base's only by case or by Unicode normalization: on macOS
//!   and Windows, a file renamed that way shows as removed and added.
//! - Files larger than [`MAX_PAYLOAD_LEN`](urd_types::frame::MAX_PAYLOAD_LEN): they are
//!   problems until contents in chunks exist.
//! - Watching the file system, hashing in parallel, and the lock that keeps two commands
//!   apart.

/// Whether the deliberate bug `$bug` is on: always `false` without the feature `bugs`.
#[cfg(feature = "bugs")]
macro_rules! planted {
    ($planted:expr, $bug:ident) => {
        $planted == $crate::Bug::$bug
    };
}

/// Whether the deliberate bug `$bug` is on: always `false` without the feature `bugs`.
#[cfg(not(feature = "bugs"))]
macro_rules! planted {
    ($planted:expr, $bug:ident) => {{
        let _ = &$planted;
        false
    }};
}

mod base;
mod cache;
mod filter;
pub mod ignore;
mod local;
mod read;
mod state;
mod status;

use std::time::Duration;

pub use base::{BaseConflict, BaseEntry, BaseTree, MemBase};
pub use cache::StatCache;
pub use filter::{ExcludeNothing, Filter};
pub use read::{VerifyError, read_verified};
pub use state::FileState;
pub use status::{Change, Problem, ProblemKind, Stats, Status, StatusError, status};

/// The options of a status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    admin_dir: String,
    settle: Duration,
    bug: Planted,
}

impl Options {
    /// How long after its last change a file must have been read for the cache to vouch
    /// for it, by default: two minutes.
    pub const DEFAULT_SETTLE: Duration = Duration::from_secs(120);

    /// The name of the administrative directory at the root, by default.
    pub const DEFAULT_ADMIN_DIR: &str = ".urd";

    /// The administrative directory: the one at the root named `name`, which a status
    /// leaves out, on the disk and in the base.
    #[must_use]
    pub fn with_admin_dir(mut self, name: &urd_types::path::Name) -> Self {
        name.as_str().clone_into(&mut self.admin_dir);
        self
    }

    /// How long after its last change, and its directory's where files have no id, a file
    /// must have been read for the cache to vouch for it. Longer than a tick of the file
    /// system's clock and its lag behind the machine's: see the rule of trust in the [crate
    /// documentation](crate).
    #[must_use]
    pub fn with_settle(mut self, settle: Duration) -> Self {
        self.settle = settle;
        self
    }

    /// The name of the administrative directory.
    pub fn admin_dir(&self) -> &str {
        &self.admin_dir
    }

    /// How long a file must have settled.
    pub fn settle(&self) -> Duration {
        self.settle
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
            admin_dir: Self::DEFAULT_ADMIN_DIR.to_owned(),
            settle: Self::DEFAULT_SETTLE,
            bug: Planted::default(),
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
    /// The cache vouches for a file on its kind, size and time alone: neither it nor its
    /// directory must have settled.
    TrustUnsettled,
    /// The cache vouches for a file without looking at its directory's time, so that where
    /// files have no id, a file renamed over another of the same size and time passes for
    /// it.
    IgnoreDirectoryTime,
    /// The cache vouches for entries read in another boot of the machine, or in a boot
    /// that the system could not tell, so that what a power cut did to a file can pass for
    /// what was read before it.
    TrustOtherBoot,
    /// The cache vouches for a file without comparing its id with the entry's, so that a
    /// file renamed over another of the same size and time passes for it.
    IgnoreFileId,
    /// A damaged cache file is partly trusted: its checksum is not checked, and what
    /// decodes before the damage is kept (with [`StatCache::load_with_bug`]).
    TrustDamagedCache,
    /// A save renames its new file over the old one without syncing it first (with
    /// [`StatCache::save_with_bug`]).
    SaveWithoutSync,
    /// The filter is asked about the paths of the base too.
    FilterBasePaths,
    /// A link to a directory is entered as the directory.
    FollowDirLinks,
}

/// The deliberate bug in force: a [`Bug`] with the feature `bugs`.
#[cfg(feature = "bugs")]
type Planted = Bug;

/// The deliberate bug in force: none, without the feature `bugs`.
#[cfg(not(feature = "bugs"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Planted;
