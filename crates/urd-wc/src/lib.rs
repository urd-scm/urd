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
//! Nothing here writes to the working copy, but for the clock file that a caller may name
//! (see "The rule of trust").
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
//!
//!   Where the system makes no links ([`Options::without_links`], as Windows for a user
//!   without the privilege to make them), a checkout writes each link as a regular file
//!   that holds its target. Then a regular file at a path where the base has a link **is
//!   that link**, whatever its executable bit: its content is the file's bytes, so that
//!   holding the target it is unchanged, and holding another text the link changed its
//!   target; a commit stores it as a link ([`read_verified`] reads it back so). A new file
//!   is a regular file, and a link on the disk still a link. This is never guessed from the
//!   system: by default links are made, and a regular file where the base has a link is a
//!   change of kind, as a file that replaced a link on purpose must be.
//! - What can't be tracked is a **problem** ([`Problem`]), reported and never silently
//!   skipped: a name that can't be part of a `RepoPath` (not UTF-8, refused by `urd-types`,
//!   too long), anything but a file, a directory or a link (a socket, a device, a named
//!   pipe), a link whose target is not UTF-8, a regular file larger than
//!   [`MAX_PAYLOAD_LEN`](urd_types::frame::MAX_PAYLOAD_LEN), and a file that never held
//!   still while it was read. A path with a problem has no change: it is neither removed
//!   nor unchanged. The one exception is an ignore file that can't be applied (see
//!   "Ignored files"): a problem, and still a file with its change.
//! - The **base** is reached through [`BaseTree`], one directory at a time, so that this
//!   crate needs no store. [`MemBase`] holds one in memory. A base may give a [`Token`] for
//!   each directory, which names what it lists to any depth, as the id of a stored
//!   directory does: then a status lists nothing of the base where the working copy is
//!   level with it (see "The rule of trust").
//! - The **ignore files** of the working copy (see "Ignored files") and the **filter**
//!   ([`Filter`]), which a caller gives, say which paths that the base lacks are left out; a
//!   directory left out is not entered. A path that the base holds is never left out: the
//!   filter is only asked about what the base lacks. One directory is always left out, on
//!   both sides: the one at the root that [`Options::admin_dir`] names (`.urd` by default),
//!   where Urd keeps its own files; with git's rules, `.git` at the root too (see "Git's
//!   rules").
//! - A directory below the root that holds a **repository of its own** is never entered:
//!   nothing if it is left out, a problem otherwise (see "Repositories inside").
//!
//! [`status`] answers the question; [`read_verified`] reads a file for a commit, and checks
//! that it still holds what the status said; [`commit`] builds the changeset that records
//! the changes; [`conflict`] says what a working copy shows for a conflict its head holds,
//! materialized or virtual alike, and how a conflicted path stands once its files changed.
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
//! # Ignored files
//!
//! A status leaves out the paths that the base lacks and that **ignore files** name. An
//! ignore file is a file named `.urdignore` ([`Options::DEFAULT_IGNORE_FILE`]; another name,
//! or none, with [`Options::with_ignore_file`] and [`Options::without_ignore_files`]) in any
//! directory of the working copy. Its patterns apply to that directory and everything below.
//!
//! Their syntax and their meaning are those of git's `.gitignore`: a file that git reads one
//! way is read the same way here, with two differences, on purpose:
//!
//! 1. patterns match repository paths byte for byte, with case counting, on every system
//!    (as git does with `core.ignorecase=false`; git folds case where that is set, as on
//!    macOS and Windows by default): one tree gives one status everywhere;
//! 2. only the files in the tree count: no file of the user's, none in the administrative
//!    directory; but with git's rules, git's own files outside the tree, which the caller
//!    reads (see "Git's rules").
//!
//! Besides, an ignore file that is not UTF-8, or larger than 1 MiB, applies nothing and is a
//! problem (see below), where git applies what it can read of it.
//!
//! **The lines.** A blank line is nothing; a line that starts with `#` is a comment (`\#` for
//! a name that starts with `#`). A CR at the end of a line is dropped, and so is a byte order
//! mark at the start of the file. Spaces at the end of a line are dropped, unless escaped with
//! `\`; other spaces and tabs stay. A NUL byte ends the line's pattern. Then:
//!
//! - `!` at the start: the line includes again what an earlier one left out (`\!` for a name
//!   that starts with `!`);
//! - a `/` at the end: the line matches directories only, not files nor links to
//!   directories;
//! - a `/` at the start or in the middle: the pattern is matched against the path from the
//!   ignore file's directory (`/build` is `build` there and not deeper; `doc/*.html` is
//!   `doc/a.html`, not `x/doc/a.html`). Otherwise against the name alone, at any depth below
//!   (`*.o`, `build/`). Only one `/` at the start is dropped: `//a` matches nothing;
//! - `*` matches any run of bytes but `/`, the empty one included; `?` one byte but `/`;
//!   `[...]` one byte of a set, never `/`. A set holds bytes, ranges (`a-z`) and classes
//!   (`[:alnum:]`, `[:alpha:]`, `[:blank:]`, `[:cntrl:]`, `[:digit:]`, `[:graph:]`,
//!   `[:lower:]`, `[:print:]`, `[:punct:]`, `[:space:]`, `[:upper:]`, `[:xdigit:]`: ASCII
//!   only, and `[:space:]` is the space, the tab, the line feed and the CR); `!` or `^` first
//!   negates it; a `]` first is a byte of it, and so is a `-` first, last, or right after a
//!   range or a class. These count bytes, not characters: `é` is two bytes;
//! - `\` escapes the next byte, in a set too;
//! - `**` is special at the start of a pattern or after a `/`: before a `/`, it matches any
//!   number of directories, none included (`**/a` is `a` in any directory; `a/**/b` is
//!   `a/b`, `a/x/b`, `a/x/y/b`), and at the end everything (`a/**` is everything inside `a`).
//!   Any other `**` is a `*` (`a**/b` is `a*/b`). Before `\/`, a special `**` is any run of
//!   bytes, `/` included, which the `/` must then follow: `a/**\/b` is not `a/b`, as in git;
//! - a line that can match nothing matches nothing: a set that never closes, a class that
//!   does not exist, a `\` at the end.
//!
//! **Which line decides.** In one file, the **last** line that matches a path decides. A file
//! in a **deeper** directory decides before a shallower one: a `!` line of `a/.urdignore`
//! includes again what the root's file leaves out, and the reverse. What is inside a
//! directory that is left out is left out, and **can't be included again**: the scan does
//! not enter the directory.
//!
//! **The base.** A path that the base holds is never left out. A directory that the base
//! holds and that the ignore files leave out is still entered, for the base's files; but every
//! path below it that the base lacks is left out, and the ignore files below it don't apply
//! (as git does with tracked files in an ignored directory). A directory left out where the
//! base has a file is not entered: the file is removed, and nothing of the base is below.
//!
//! **An ignore file is a file like any other**: tracked, and reported as added or modified.
//! Its lines apply whether the base holds it or not, and even if a shallower ignore file, or
//! the filter, leaves it out. It applies only if it is a regular file: a link or a directory
//! of its name applies nothing. It is read when its directory is listed, before any entry of
//! the directory is judged, as any file is read (see "Reading a file"), and never taken from
//! the stat cache: that one reading also gives its status. An ignore file that **can't be
//! applied** is a problem, and then none of its lines apply, so that files show up rather than
//! hide: one whose bytes are not UTF-8 ([`ProblemKind::IgnoreNotUtf8`]), or that is larger
//! than [`ignore::MAX_LEN`], 1 MiB ([`ProblemKind::IgnoreTooLarge`]). One that never holds
//! still while it is read is [`ProblemKind::Busy`], as any file, and applies nothing.
//!
//! The filter applies too: a path that the base lacks is left out if the filter or the ignore
//! files leave it out.
//!
//! # Git's rules
//!
//! In a git checkout, a status may follow git's rules too ([`Options::with_git_rules`]), so
//! that what git leaves out, Urd leaves out, with git's own precedence (the deepest rule that
//! says something decides):
//!
//! 1. in each directory, its own ignore file (`.urdignore`), then `.gitignore`
//!    ([`Options::GIT_IGNORE_FILE`]): Urd's file decides first, so that it can include again
//!    what git leaves out, or leave out more. Both are read as the directory is listed, with
//!    the same rules: tracked as files, a problem if they can't be applied;
//! 2. then the patterns of the files git reads outside the tree, which the caller reads once
//!    per status and gives in [`GitRules`]: git's own exclusions (`info/exclude`), then the
//!    user's global file. They apply from the root: a pattern with a `/` is matched against
//!    the path from the root, as if it were in an ignore file at the root, deciding after
//!    every file of the tree;
//! 3. `.git` at the root ([`Options::GIT_DIR`]) is always left out, on both sides, as the
//!    administrative directory is.
//!
//! A `.gitignore` costs what a `.urdignore` does: it is read only where the listing of its
//! directory shows one. Without git's rules, a `.gitignore` and `.git` are a file and a
//! directory like the others.
//!
//! # Repositories inside
//!
//! A directory below the root that holds an entry named as the administrative directory (a
//! directory or a link, whole or not), or with git's rules an entry `.git` (a directory, a
//! link, or a file as in git's worktrees and submodules), holds a **repository of its own**:
//! another working copy, whose files are not this one's. A status never enters it:
//!
//! - left out, by the ignore files or the filter, it is nothing, as any directory left out:
//!   never even listed;
//! - otherwise it is a problem ([`ProblemKind::NestedRepository`]), so that a commit, which
//!   records everything a status shows, can't silently leave it out: an ignore line is the
//!   remedy. A directory that the base holds is never left out, so there it stays a problem.
//!   Its top is listed once, which is how it is known to hold a repository, and nothing
//!   below it; the base's files below it are not reported removed, since the problem says
//!   why they are not looked at.
//!
//! The cache records nothing of such a directory, which is never level with the base: each
//! status that reaches it looks at its top again. One that the base lacks also keeps the
//! directory above it from being level, unless it is left out.
//!
//! # The rule of trust
//!
//! The cache records the machine's **boot** in which its entries were read
//! ([`Env::boot`](urd_env::Env::boot)), and keeps, for each file and link: its kind (file
//! or link), size, modification time, **id** ([`Metadata::id`](urd_env::Metadata::id), if
//! the system gives one), content id, `checked`, the reading of
//! [`Env::now`](urd_env::Env::now) taken **before** its metadata was read for the reading
//! that made the entry, and for some entries read before they settled, `clock`: the time of
//! the **file system's clock**, read before that metadata too, kept only once a sync made
//! what was read durable (see "The file system's clock" below). A file is taken from the
//! cache, and not read, only if all of these hold:
//!
//! 1. the cache was read in the machine's current **boot**. When the system can't tell its
//!    boot, or fails to, no entry is trusted;
//! 2. the file has the entry's kind, size and modification time;
//! 3. it is **the same file**: it has the entry's id. A file whose id can't be told now is
//!    not the one an entry with an id describes, nor the reverse; an entry and a file that
//!    both have none pass this rule, and rule 5 applies;
//! 4. the entry is **settled**: `checked ≥ modified + settle`, where `settle` is an option
//!    ([`Options::settle`]), two minutes by default; or it has a `clock`, and
//!    `modified < clock`, strictly;
//! 5. **only where the entry or the file has no id**, the entry is settled after its
//!    **directory** too: `checked ≥ D + settle`, or it has a `clock` and `D < clock`,
//!    strictly, where `D` is the modification time that the directory holding the file has
//!    now (the time its entries last changed). If that time can't be told, as for files
//!    directly in a root given as a link, the file is read.
//!
//! Otherwise the file is read and hashed, and its entry replaced, with a new `checked`.
//! Entries of paths that are gone are dropped, and the cache records the boot of this
//! status: after a boot that changed, every file is read once, and the next statuses trust
//! what it read.
//!
//! **The file system's clock.** Where the options name a clock file
//! ([`Options::with_clock_file`]), a status that is about to read a file younger than
//! `settle` (as the listing of its directory shows it, or the directory itself where files
//! have no id) first writes a byte to that file and reads back its modification time: the
//! time that the file system's own clock had reached, at the file system's resolution. It
//! does so once, and before it reads the metadata of any file whose entry records that time.
//! A file read after it, on the clock file's file system
//! ([`Metadata::file_system`](urd_env::Metadata::file_system)), gets the time as its entry's
//! `clock` if that lets the next status trust it. Once every file is read, and before it
//! returns, the status syncs that file system once
//! ([`Fs::sync_fs`](urd_env::Fs::sync_fs)); if that fails, or the system can't (macOS,
//! Windows), the entries keep no `clock`. Nothing of this fails a status: a clock file that
//! can't be written or read only leaves the files to settle. A status that reads no file
//! younger than `settle` writes no clock and syncs nothing; neither does one that only
//! trusts entries: the sync is paid once, by the status that read the files.
//!
//! Why this is enough:
//!
//! - **Two changes within one tick of the file system's clock** give the file one time.
//!   If it was read long after its time, a later change gives it a later time: the clock
//!   moved on by more than a tick. If it was read soon after its time, the entry is not
//!   settled (rule 4), and the file is read again next time. With a `clock`: the clock file
//!   got its time from the file system's clock before the file's metadata was read, so any
//!   change to the file after the reading gets that time or a later one, never the recorded
//!   one, which is strictly earlier. An equal time may be the clock's own tick, in which the
//!   file could change again after the reading: it is not enough.
//! - **A power cut, or a crash of the system,** can leave a file with the size and time
//!   that were recorded and other bytes: zeros, or an older content. It can also do the
//!   reverse: keep bytes written after the entry was read, and give the file back the time
//!   it had at its last sync, the recorded one (see
//!   [`Metadata::modified`](urd_env::Metadata::modified)). Nothing in the file tells either
//!   from a file that never changed. But either changes the boot, and rule 1 then trusts
//!   no entry read before.
//! - **A disk that loses its power alone** (a removable drive pulled out, a file server
//!   that crashes) can lose what was not written back while the machine runs on, with the
//!   same boot. An entry with a `clock` was read before a sync of its file system that
//!   succeeded: what it describes was durable before the entry could be trusted. An entry
//!   that settled relies on the system writing content back within `settle`.
//! - **A system that can't tell its boot** (`Env::boot` fails) never trusts its cache:
//!   every status reads every file. Nothing else tells whether a power cut came between two
//!   statuses.
//! - **A file renamed over another** keeps its own time: a file of the same size and time
//!   as the one it replaced passes rule 2. Where files have ids, it fails rule 3: the two
//!   files existed at the same time, so their ids differ. So does a whole directory moved
//!   over or swapped with another: each of its files has another id than the one recorded
//!   at its path. Where they have none, a rename changes the entries of the directory, and
//!   so its time, which rule 5 sees: a file is only trusted when its directory's entries
//!   have not changed since `settle` before it was read, or since the file system's clock
//!   was read before it was.
//! - **An id taken again**: once a file is removed, a later file may get its id. The later
//!   file was made after the entry was checked, which was at least `settle` after the
//!   recorded time, or after the clock had passed it: its time is later, unless set on
//!   purpose (see below), and rule 2 sees it.
//! - **A time in the future** of [`Env::now`](urd_env::Env::now) is never settled, nor one
//!   at or after the `clock`. The file system's clock and the machine's may disagree: every
//!   rule here only ever errs towards reading the file.
//! - **Several statuses at once** may write the clock file at the same time. Each reads the
//!   time back after its own write and before its own reads of metadata, so any time it
//!   reads, its own or another's, was the file system's before those reads: what the
//!   argument above needs.
//!
//! **The known limits.** The boot is the machine's, and only the machine's
//! ([`Env::boot`](urd_env::Env::boot) says so): a working copy on a disk that can lose its
//! power on its own, as a removable drive pulled out or a file server that crashes, can
//! lose writes while the machine runs on, and then an entry that settled can be wrong. The
//! rule also can't see a file whose time was set back on purpose to the recorded one with
//! the same size (as `cp -p`, `rsync -t` and archive tools do): over the same file, or,
//! where files have ids, in place of one that was removed if the new file took its id.
//! Where files have no ids, it can't see a whole directory moved over or swapped with
//! another whose files have the same sizes and times (only the directory that holds a file
//! is looked at, not the ones above it). Nor can it see a clock set back so far that a
//! change lands on a recorded time, the file system's clock included. The file systems'
//! times have a coarse resolution (up to two seconds), and the file system's clock may lag
//! the machine's (on a file server): `settle` must exceed both together.
//!
//! **Where files still wait for `settle`**: without a clock file; on macOS and Windows,
//! which have no call that syncs a whole file system; for a file on another file system
//! than the clock file's (a mount inside the working copy), as neither the clock nor the
//! sync is its own; where the clock file can't be written, or a file system can't be told;
//! and where the sync fails. And the sync writes back all that waits on the file system,
//! the working copy's or not: a status that reads files written just before pays, once,
//! for whatever else was written there.
//!
//! Rule 5 has a cost where files have no ids: when a directory's entries change (a file
//! created, removed or renamed in it), every file in it is read at each status during
//! `settle`, and once more after, unless the file system's clock vouches for them. Where
//! they have ids, only the files that changed are read.
//!
//! **A directory level with the base.** The cache keeps its entries by directory, and a
//! status against the head of the working copy ([`Options::against_head`]) records, for a
//! directory that it found **level** with the base, the base's [`Token`] for it: level is
//! no change and no problem among the directory's own entries (every file of the base there
//! and equal to it, every directory of the base a directory, every other name left out),
//! whatever its subdirectories hold. With the token, the cache records the token of each
//! subdirectory of the base, and the kind each file has in the base. The next status that
//! reaches the directory with the same token from the base (the root's from the base, a
//! subdirectory's from its parent's listing of the base, or from its parent's record if the
//! parent was level again), and finds on the disk exactly the recorded names but names left
//! out, every file vouched for by its entry under the rules above, with today the kind it
//! has in the base, every recorded subdirectory a directory, and the ignore file, read as
//! always, holding what was recorded: finds it level again, lists nothing of the base for
//! it, and reaches its subdirectories with the tokens recorded. Anything else (a file to
//! read, a name more or less, another kind, another token) lists the base, and judges the
//! directory entry by entry.
//!
//! Why this is sound: a token names one listing, to any depth, so what the cache recorded
//! of the base under that token is what the base lists now; each entry was equal to the
//! base's file when the directory was found level; an entry that vouches says that its file
//! holds what it held when it was read. So each file equals the base's, without asking the
//! base. A status against another base uses the tokens it finds where they match, and
//! leaves what the cache recorded of the head as it was.
//!
//! # The cache file
//!
//! [`StatCache::load`] and [`StatCache::save`] keep the cache in a file. It is a shortcut,
//! never a source of truth: a file that is missing, cut short, damaged or of another
//! version loads as an empty cache, never as a partly trusted one, and only a disk error is
//! an error. Its layout is private to this crate. A save rewrites the whole file:
//! [`StatCache::worth_saving`] says whether the status that brought it up to date gained
//! enough by it to be worth one.
//!
//! **A save syncs nothing**: the new file is written beside the old one and renamed over
//! it. That is enough, as nothing in the file must outlive a crash:
//!
//! - after a crash of the process alone, the system still holds what was written, and the
//!   rename left the old file or the new one;
//! - after a power cut, or a crash of the system, the boot differs (rule 1), and no entry
//!   of the file vouches for anything, whatever it holds; a file cut short, or with parts
//!   of two saves, fails its checksum and is an empty cache;
//! - an older file that comes back, as a rename lost, is safe: each of its entries was true
//!   when it was read, and vouches only for a file that still looks the same, and each of
//!   its tokens for a directory whose files all still vouch.
//!
//! What a lost save costs is the files read again, once.
//!
//! # Not handled
//!
//! - Writing to the working copy: checkout, restoring a file.
//! - Sparse working copies.
//! - Ignore files outside the tree but git's, which the caller reads, and saying which line
//!   leaves a path out.
//! - Patterns that match without regard to case, as git's do where `core.ignorecase` is set.
//! - Names that differ from the base's only by case or by Unicode normalization: on macOS
//!   and Windows, a file renamed that way shows as removed and added.
//! - Files larger than [`MAX_PAYLOAD_LEN`](urd_types::frame::MAX_PAYLOAD_LEN): they are
//!   problems until contents in chunks exist.
//! - Watching the file system, and the lock that keeps two commands apart. Files are read,
//!   and directories listed, several at the same time, but hashed one after the other.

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
pub mod commit;
pub mod conflict;
mod filter;
pub mod ignore;
mod join;
mod local;
mod read;
mod state;
mod status;

use std::path::{Path, PathBuf};
use std::time::Duration;

pub use base::{BaseConflict, BaseEntry, BaseTree, MemBase, Token};
pub use cache::StatCache;
pub use filter::{ExcludeNothing, Filter};
pub use ignore::GitRules;
pub use read::{VerifyError, read_verified};
pub use state::FileState;
pub use status::{Change, Problem, ProblemKind, Stats, Status, StatusError, status};

/// The options of a status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    admin_dir: String,
    ignore_file: Option<String>,
    git: Option<GitRules>,
    settle: Duration,
    read_budget: u64,
    clock_file: Option<PathBuf>,
    against_head: bool,
    links: bool,
    bug: Planted,
}

impl Options {
    /// How long after its last change a file must have been read for the cache to vouch
    /// for it, by default: two minutes.
    pub const DEFAULT_SETTLE: Duration = Duration::from_secs(120);

    /// The name of the administrative directory at the root, by default.
    pub const DEFAULT_ADMIN_DIR: &str = ".urd";

    /// The name of the ignore files, by default.
    pub const DEFAULT_IGNORE_FILE: &str = ".urdignore";

    /// The name of git's ignore files, which a status reads in each directory with git's
    /// rules ([`Options::with_git_rules`]).
    pub const GIT_IGNORE_FILE: &str = ".gitignore";

    /// The name of git's directory: with git's rules, the one at the root is left out, and a
    /// directory below that holds one is a repository of its own.
    pub const GIT_DIR: &str = ".git";

    /// How many bytes of the files it reads a status holds at most, by default: the largest
    /// file it takes, [`MAX_PAYLOAD_LEN`](urd_types::frame::MAX_PAYLOAD_LEN), so that it
    /// holds no more than reading the files one at a time would.
    pub const DEFAULT_READ_BUDGET: u64 = urd_types::frame::MAX_PAYLOAD_LEN as u64;

    /// The administrative directory: the one at the root named `name`, which a status
    /// leaves out, on the disk and in the base.
    #[must_use]
    pub fn with_admin_dir(mut self, name: &urd_types::path::Name) -> Self {
        name.as_str().clone_into(&mut self.admin_dir);
        self
    }

    /// The ignore files: the files named `name`, in any directory (see "Ignored files" in the
    /// [crate documentation](crate)).
    #[must_use]
    pub fn with_ignore_file(mut self, name: &urd_types::path::Name) -> Self {
        self.ignore_file = Some(name.as_str().to_owned());
        self
    }

    /// No ignore files: a file of any name is a file like the others, and only the filter
    /// leaves out what the base lacks. Git's rules, if they are followed, still read
    /// `.gitignore` files.
    #[must_use]
    pub fn without_ignore_files(mut self) -> Self {
        self.ignore_file = None;
        self
    }

    /// Git's rules, as in a git checkout: `.gitignore` files after the ignore file in each
    /// directory, then the patterns `rules` hold, from the root; git's directory left out at
    /// the root, and a directory that holds one is a repository of its own (see "Git's
    /// rules" in the [crate documentation](crate)).
    #[must_use]
    pub fn with_git_rules(mut self, rules: GitRules) -> Self {
        self.git = Some(rules);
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

    /// How many bytes of the files it reads a status holds at most: the files of a
    /// directory that it must read are read several at a time, as many as their lengths, as
    /// the listing gave them, fit in `bytes`, and at least one, whatever its length.
    #[must_use]
    pub fn with_read_budget(mut self, bytes: u64) -> Self {
        self.read_budget = bytes;
        self
    }

    /// The clock file: a file at `path` that a status writes, to read back the time of the
    /// file system's clock, before it reads a file younger than `settle`. Then such a file
    /// need not wait for `settle` to be trusted, where the system can sync a whole file
    /// system (see the rule of trust in the [crate documentation](crate)).
    ///
    /// None by default: every file waits for `settle`. The file is written and never read:
    /// put it where the status leaves it out, as in the administrative directory, in a
    /// directory that exists. A status that reads no file younger than `settle` never
    /// writes it. Where it can't be written, files wait for `settle`, silently.
    #[must_use]
    pub fn with_clock_file(mut self, path: &Path) -> Self {
        self.clock_file = Some(path.to_path_buf());
        self
    }

    /// The base is the head of the working copy, the tree it was last brought to: the
    /// status records in the cache which directories it found level with it, so that the
    /// next status lists nothing of the base there (see the rule of trust in the [crate
    /// documentation](crate)).
    ///
    /// Not by default: a status against another base, as a diff against an older changeset,
    /// uses what the cache recorded where its directories match, and leaves it as it was,
    /// so that the next status against the head lists no more than before.
    #[must_use]
    pub fn against_head(mut self) -> Self {
        self.against_head = true;
        self
    }

    /// The system makes no links in this working copy, as Windows for a user without the
    /// privilege to make them: a checkout wrote each link of the tree as a regular file
    /// holding its target. Then a regular file at a path where the base has a link is that
    /// link, its content the file's bytes (see "What is tracked" in the [crate
    /// documentation](crate)).
    ///
    /// Not by default: links are made, and a regular file where the base has a link is a
    /// change of kind. Never guessed from the system: where links are made, a regular file
    /// may have replaced a link on purpose, and that change must show.
    #[must_use]
    pub fn without_links(mut self) -> Self {
        self.links = false;
        self
    }

    /// The name of the administrative directory.
    pub fn admin_dir(&self) -> &str {
        &self.admin_dir
    }

    /// The name of the ignore files, if a status reads them.
    pub fn ignore_file(&self) -> Option<&str> {
        self.ignore_file.as_deref()
    }

    /// Git's rules, if a status follows them.
    pub fn git_rules(&self) -> Option<&GitRules> {
        self.git.as_ref()
    }

    /// How long a file must have settled.
    pub fn settle(&self) -> Duration {
        self.settle
    }

    /// How many bytes of the files it reads a status holds at most.
    pub fn read_budget(&self) -> u64 {
        self.read_budget
    }

    /// The clock file, if a status takes the file system's clock.
    pub fn clock_file(&self) -> Option<&Path> {
        self.clock_file.as_deref()
    }

    /// Whether the base is the head of the working copy: see [`Options::against_head`].
    pub fn is_against_head(&self) -> bool {
        self.against_head
    }

    /// Whether the system makes links in the working copy: see [`Options::without_links`].
    pub fn makes_links(&self) -> bool {
        self.links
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
            ignore_file: Some(Self::DEFAULT_IGNORE_FILE.to_owned()),
            git: None,
            settle: Self::DEFAULT_SETTLE,
            read_budget: Self::DEFAULT_READ_BUDGET,
            clock_file: None,
            against_head: false,
            links: true,
            bug: NO_BUG,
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
    /// A damaged cache file is partly trusted: its checksum is not checked, and the blocks
    /// that decode before the damage are kept (with [`StatCache::load_with_bug`]).
    TrustDamagedCache,
    /// The filter is asked about the paths of the base too.
    FilterBasePaths,
    /// A link to a directory is entered as the directory.
    FollowDirLinks,
    /// The file system's clock vouches for a file, or a directory, whose time equals it,
    /// where a change in the same tick after the reading gives that time again.
    TrustClockTie,
    /// Where files have no id, the file system's clock vouches for a file without looking
    /// at its directory's time, so that a file renamed over it after the clock passes for it.
    IgnoreDirectoryClock,
    /// The file system's clock is read after the files it vouches for, so that a change
    /// between the reading and the clock passes unseen.
    ClockAfterReads,
    /// The file system is synced right after the clock is read, before the files are: what
    /// was read after the sync is trusted without being durable.
    SyncBeforeReads,
    /// Entries keep the file system's clock when the sync failed or is unsupported.
    TrustUnsynced,
    /// The clock vouches for a file on another file system than the clock file's.
    IgnoreFileSystem,
    /// With git's rules, a directory's `.gitignore` decides before its own ignore file.
    GitIgnoreFirst,
    /// With git's rules, the patterns from outside the tree decide before the ignore files
    /// of the tree.
    OutsideFirst,
    /// With git's rules, the patterns from outside the tree apply from every directory, as
    /// if each held them, rather than from the root alone.
    OutsideInEveryDirectory,
    /// A directory that holds a repository is entered, as any other.
    EnterNestedRepositories,
    /// A directory that holds a repository, and that nothing leaves out, is left out
    /// without a word.
    SkipNestedRepositories,
    /// With git's rules, a file named `.git`, as in git's worktrees and submodules, does not
    /// make its directory a repository.
    GitFileNotABoundary,
    /// With git's rules, git's directory at the root is not left out.
    GitDirNotLeftOut,
}

/// The deliberate bug in force: a [`Bug`] with the feature `bugs`.
#[cfg(feature = "bugs")]
type Planted = Bug;

/// The deliberate bug in force: none, without the feature `bugs`.
#[cfg(not(feature = "bugs"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Planted;

/// No deliberate bug: what every build runs with, unless a test plants one.
#[cfg(feature = "bugs")]
const NO_BUG: Planted = Bug::None;

/// No deliberate bug: what every build runs with, unless a test plants one.
#[cfg(not(feature = "bugs"))]
const NO_BUG: Planted = Planted;
