//! The status: which files of a working copy differ from the base.
//!
//! The scan walks the base and the disk together, one directory at a time: the base's
//! entries, sorted by name, against the disk's, listed with the metadata of each in one
//! call. A file the stat cache vouches for is not read; any other is read and hashed (see
//! [`crate::read`]), and the cache gets a new entry for it.
//!
//! **A directory level with the base** is not listed in the base at all. The block of the
//! stat cache that a status wrote for a directory records the base's token for it when the
//! directory was level then: every file of the base there and equal, every directory of the
//! base a directory, every other name left out. When the scan reaches the directory again
//! with the same token, and finds the same names, every file vouched for by its entry, with
//! the kind it had in the base, and every subdirectory still one, it is level again: its
//! block is copied as it is, and its subdirectories are scanned with the tokens the block
//! recorded. Otherwise the base is listed and the directory judged entry by entry, and its
//! new block written. Why that is sound is in "The rule of trust" of the [crate
//! documentation](crate).
//!
//! What waits on the disk is done several at a time, in the task of the status: the
//! directories still to scan are independent of each other, so up to [`LIST_AT_ONCE`] of
//! them are listed, on the disk, in the base where they are not level, with their ignore
//! files read, at the same time, and then judged one after the other; the files of a
//! directory that must be read are read up to [`READ_AT_ONCE`] at the same time, as many as
//! fit in the budget of bytes ([`Options::read_budget`](crate::Options::read_budget)), once
//! every entry of the directory is judged, and their readings judged in the order of names.
//! The answer is sorted at the end, so the order of the work does not show in it.
//!
//! The ignore file of a directory is read as soon as the directory is listed, before any of
//! its entries is judged, and its patterns join those of the directories above: a list from
//! the deepest up, which the jobs of the directories below share rather than copy.
//!
//! With a clock file, the file system's clock is taken before the first batch of readings
//! that holds a file younger than `settle`, as its listing shows it, and never again in the
//! status. A batch's readings are judged before the next batch is read, so a reading judged
//! while the clock is taken was made after it: only such a reading may record it. A file that
//! turns out younger than its listing showed, read before the clock, records none, and is
//! read again next time. The sync comes once every file is read.

use std::cmp::Ordering;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use urd_env::{EntryKind, Env, File, FileId, FileSystemId, Fs, Metadata, OpenOptions};
use urd_types::changeset::FileKind;
use urd_types::frame::MAX_PAYLOAD_LEN;
use urd_types::path::{Name, PathError, RepoPath};

use crate::base::{BaseEntry, BaseTree, Token};
use crate::cache::{self, Block, Entry, Item, Record, Stat, StatCache, Writer};
use crate::filter::Filter;
use crate::ignore::{self, Patterns};
use crate::join::join_all;
use crate::local::{child, name_of};
use crate::read::{Found, read};
use crate::state::{FileState, kind_of};
use crate::{GitRules, Options, Planted};

/// What a status found: the changes against the base, and the problems.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// The files that differ from the base, in the order of their paths.
    pub changes: Vec<Change>,
    /// What could not be tracked, or applied as an ignore file, in the order of its paths. A
    /// path with a problem has no change, except an ignore file that can't be applied: see
    /// [`Problem`].
    pub problems: Vec<Problem>,
    /// What the scan did.
    pub stats: Stats,
}

/// How a file differs from the base.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// The base has no file at the path.
    Added {
        /// Where.
        path: RepoPath,
        /// What the file holds.
        now: FileState,
    },
    /// The working copy has no file at the path.
    Removed {
        /// Where.
        path: RepoPath,
        /// What the base holds.
        was: FileState,
    },
    /// Both have a file at the path, with other content, another kind, or both.
    Modified {
        /// Where.
        path: RepoPath,
        /// What the base holds.
        was: FileState,
        /// What the file holds.
        now: FileState,
    },
}

impl Change {
    /// The path of the file.
    pub fn path(&self) -> &RepoPath {
        match self {
            Self::Added { path, .. } | Self::Removed { path, .. } | Self::Modified { path, .. } => {
                path
            }
        }
    }

    /// What the working copy holds at the path, if anything.
    pub fn now(&self) -> Option<&FileState> {
        match self {
            Self::Added { now, .. } | Self::Modified { now, .. } => Some(now),
            Self::Removed { .. } => None,
        }
    }

    /// What the base holds at the path, if anything.
    pub fn was(&self) -> Option<&FileState> {
        match self {
            Self::Removed { was, .. } | Self::Modified { was, .. } => Some(was),
            Self::Added { .. } => None,
        }
    }
}

/// An entry of the working copy that can't be tracked, or an ignore file that can't be
/// applied.
///
/// A path with a problem has no change: it is neither removed nor unchanged. The one
/// exception is an ignore file that can't be applied ([`ProblemKind::IgnoreNotUtf8`],
/// [`ProblemKind::IgnoreTooLarge`]): it is still tracked as the file it is, so it may have a
/// change too, or, if it is too large to be tracked, the problem
/// [`ProblemKind::TooLarge`] as well.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// The directory it is in (`None`: the root).
    pub dir: Option<RepoPath>,
    /// Its name, as the system gave it: it need not be a valid [`Name`].
    pub name: OsString,
    /// What is wrong.
    pub kind: ProblemKind,
}

impl Problem {
    fn at(path: &RepoPath, kind: ProblemKind) -> Self {
        Self {
            dir: path.parent(),
            name: OsString::from(path.name()),
            kind,
        }
    }

    /// Its path, if its name makes one.
    pub fn path(&self) -> Option<RepoPath> {
        let name = Name::new(self.name.to_str()?).ok()?;
        child(self.dir.as_ref(), &name).ok()
    }

    /// The names from the root, as bytes, for the order of paths.
    fn key(&self) -> Vec<&[u8]> {
        let mut key: Vec<&[u8]> = self
            .dir
            .iter()
            .flat_map(|dir| dir.components().map(str::as_bytes))
            .collect();
        key.push(self.name.as_encoded_bytes());
        key
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(dir) = &self.dir {
            write!(f, "{dir}/")?;
        }
        write!(f, "{}: {}", self.name.to_string_lossy(), self.kind)
    }
}

/// Why an entry can't be tracked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProblemKind {
    /// Its name is not UTF-8.
    NotUtf8,
    /// Its name, or the path it makes, is one a repository can't hold.
    InvalidName(PathError),
    /// It is neither a regular file, a directory nor a symbolic link: a socket, a device,
    /// a named pipe.
    Special,
    /// A symbolic link whose target is not UTF-8.
    LinkTargetNotUtf8,
    /// A regular file larger than the largest content a repository holds for now
    /// ([`MAX_PAYLOAD_LEN`]).
    TooLarge {
        /// Its size, in bytes.
        size: u64,
    },
    /// It changed each time it was read.
    Busy,
    /// An ignore file whose bytes are not UTF-8: none of its lines apply. It is still tracked
    /// as the file it is.
    IgnoreNotUtf8,
    /// An ignore file larger than [`ignore::MAX_LEN`]: none of its lines apply. It is still
    /// tracked as the file it is.
    IgnoreTooLarge {
        /// Its size, in bytes.
        size: u64,
    },
    /// A directory that holds a repository of its own, and that nothing leaves out: nothing
    /// in it is looked at, and none of the base's files below it is reported removed.
    NestedRepository,
}

impl fmt::Display for ProblemKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotUtf8 => f.write_str("the name is not UTF-8"),
            Self::InvalidName(error) => write!(f, "the name can't be in a repository: {error}"),
            Self::Special => f.write_str("neither a file, a directory nor a symbolic link"),
            Self::LinkTargetNotUtf8 => f.write_str("the target of the link is not UTF-8"),
            Self::TooLarge { size } => {
                write!(f, "{size} bytes, more than the limit of {MAX_PAYLOAD_LEN}")
            }
            Self::Busy => f.write_str("it changed each time it was read"),
            Self::IgnoreNotUtf8 => {
                f.write_str("an ignore file that is not UTF-8: none of its lines apply")
            }
            Self::IgnoreTooLarge { size } => write!(
                f,
                "an ignore file of {size} bytes, more than the limit of {}: none of its lines \
                 apply",
                ignore::MAX_LEN
            ),
            Self::NestedRepository => f.write_str(
                "a repository of its own, which is not looked into: an ignore line leaves it out",
            ),
        }
    }
}

/// What a scan did. Tests use it to see that the cache works.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Directories listed.
    pub dirs: u64,
    /// Entries seen in them.
    pub entries: u64,
    /// Files and links read, and hashed.
    pub read: u64,
    /// Files and links taken from the cache without reading them.
    pub trusted: u64,
    /// Readings done again because the file moved while it was read.
    pub retries: u64,
    /// Entries left out: by the filter, by the ignore files, or for being below a directory
    /// that the ignore files leave out.
    pub excluded: u64,
    /// Ignore files read: each once, for its lines and for its own status.
    pub ignore_files: u64,
    /// Directories of the base listed.
    pub base_dirs: u64,
    /// Directories found level with the base again, as the cache recorded them: nothing of
    /// the base was listed for them.
    pub level: u64,
}

/// Why a status failed.
#[derive(Debug)]
pub enum StatusError<B> {
    /// A directory could not be listed, or a file or a link read. A file that could not be
    /// read is never reported as removed or unchanged: the whole status fails.
    Io {
        /// The path on the system.
        path: PathBuf,
        /// What the system said.
        error: io::Error,
    },
    /// The base could not be listed.
    Base(B),
}

impl<B: fmt::Display> fmt::Display for StatusError<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, error } => write!(f, "can't read {}: {error}", path.display()),
            Self::Base(error) => write!(f, "can't list the base: {error}"),
        }
    }
}

impl<B: std::error::Error + 'static> std::error::Error for StatusError<B> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { error, .. } => Some(error),
            Self::Base(error) => Some(error),
        }
    }
}

/// Which files of the working copy at `root` differ from `base`, and what can't be
/// tracked. Paths that the base lacks and that `filter` or the ignore files exclude are left
/// out (see "Ignored files" in the [crate documentation](crate)), and so is the
/// administrative directory that `options` names.
///
/// `cache` saves reading the files it vouches for, and listing the directories of the base
/// that it found level with it (see the rule of trust in the [crate documentation](crate)):
/// none, if it was read in another boot of the machine or if the system can't tell its boot
/// ([`Env::boot`]). It is brought up to date: a file read gets a new entry, the entries of
/// paths that are gone are dropped, it records the boot it was read in, and, if `options`
/// say that `base` is the head of the working copy
/// ([`Options::against_head`](crate::Options::against_head)), which directories are level
/// with it. Whether that is worth a save, it says itself ([`StatCache::worth_saving`]). It
/// is left as it was if the status fails.
///
/// With a clock file ([`Options::with_clock_file`](crate::Options::with_clock_file)), a
/// status about to read a file younger than `settle` writes that file once, and syncs the
/// file system it is on once before it returns, so that the next status may trust what it
/// read (see "The file system's clock" in the [crate documentation](crate)).
///
/// # Errors
///
/// If a directory can't be listed, a file or a link can't be read, or the base can't be
/// listed. A file that was listed and is gone when it is read was removed meanwhile, and is
/// treated as absent. Neither the clock file nor the sync fails a status.
pub async fn status<E: Env, B: BaseTree, F: Filter>(
    env: &E,
    root: &Path,
    base: &B,
    filter: &F,
    cache: &mut StatCache,
    options: &Options,
) -> Result<Status, StatusError<B::Error>> {
    // Any failure to tell the boot is another boot.
    let boot = env.boot().ok();
    let root_token = base.root_token().await.map_err(StatusError::Base)?;
    let before: &StatCache = cache;
    let mut scan = Scan {
        env,
        base,
        filter,
        options,
        old: before.read_in(boot, options.bug).then_some(before),
        writer: Writer::with_capacity(before.size()),
        status: Status::default(),
        began: options.clock_file().map(|_| env.now()),
        clock: Clock::NotYet,
        clocked: false,
        synced_early: None,
    };
    let mut jobs = vec![Job::Dir(DirJob {
        dir: None,
        sys: root.to_path_buf(),
        in_base: true,
        token: root_token,
        ignoring: Ignoring::Rules(outside_rules(options)),
    })];
    while !jobs.is_empty() {
        // The jobs on the stack are independent of each other: up to `LIST_AT_ONCE` of
        // them have their directories listed at the same time, then each is judged in turn.
        let batch: Vec<Job> = std::iter::from_fn(|| jobs.pop())
            .take(LIST_AT_ONCE)
            .collect();
        let fetched = join_all(batch.into_iter().map(|job| scan.fetch(job))).await;
        for fetched in fetched {
            let mut next = Vec::new();
            match fetched {
                Fetched::Dir(fetched) => scan.dir(*fetched, &mut next).await?,
                Fetched::Removed { dir, listed } => scan.removed(&dir, listed, &mut next)?,
                Fetched::Nested(job) => scan.nested(&job),
            }
            jobs.extend(next.into_iter().rev());
        }
    }
    let Scan {
        writer,
        mut status,
        clock,
        clocked,
        synced_early,
        ..
    } = scan;
    let mut made = writer.finish(boot);
    // What the clock vouches for must be durable before an entry may say so.
    if let (Clock::Taken { time, .. }, true) = (clock, clocked) {
        let synced = match synced_early {
            Some(synced) => synced,
            None => sync_clock(env, options).await,
        };
        if !synced && !planted!(options.bug, TrustUnsynced) {
            // Some entries trusted from the cache may have the same clock, from a status in
            // the same tick: they lose it too, which only costs a reading.
            made.drop_clock(time);
        }
    }
    let worth = cache::gains_over(&made, before, options.settle());
    made.set_worth_saving(worth);
    *cache = made;
    status.changes.sort_by(|a, b| a.path().cmp(b.path()));
    status.problems.sort_by(|a, b| a.key().cmp(&b.key()));
    Ok(status)
}

/// A directory still to scan.
enum Job {
    /// A directory on the disk.
    Dir(DirJob),
    /// A directory of the base that is not one on the disk, and its token: every file under
    /// it is removed.
    Removed { dir: RepoPath, token: Option<Token> },
}

/// A directory on the disk, still to scan.
struct DirJob {
    dir: Option<RepoPath>,
    /// Its path on the system.
    sys: PathBuf,
    /// Whether the base has a directory there.
    in_base: bool,
    /// The token of the base's directory, if it gives one.
    token: Option<Token>,
    /// What leaves out its entries, but its own ignore file.
    ignoring: Ignoring,
}

/// The patterns of an ignore file, and those that decide after them.
struct Rules {
    /// The directory of the ignore file (`None`: the root).
    dir: Option<RepoPath>,
    patterns: Patterns,
    /// Whether they come from a file outside the tree, with git's rules: they apply from
    /// the root, after every ignore file of the tree.
    outside: bool,
    /// The rules that decide after these, if any applies: the directory's other ignore
    /// files, those of the directories above, then those from outside the tree.
    up: Option<Arc<Rules>>,
}

/// What leaves out the entries of a directory that the base lacks, besides the filter.
#[derive(Clone)]
enum Ignoring {
    /// The ignore files of the directory and of those above, the deepest first, then the
    /// patterns from outside the tree (`None`: nothing applies).
    Rules(Option<Arc<Rules>>),
    /// Everything: the directory is held by the base, and the ignore files leave it out.
    Everything,
}

/// The rules of the files outside the tree that `options` give, with git's rules: the first
/// decides first. They are the last of every chain of rules.
fn outside_rules(options: &Options) -> Option<Arc<Rules>> {
    let outside = options.git_rules().map_or(&[][..], GitRules::outside);
    outside
        .iter()
        .rev()
        .filter(|patterns| !patterns.is_empty())
        .fold(None, |up, patterns| {
            Some(Arc::new(Rules {
                dir: None,
                patterns: patterns.clone(),
                outside: true,
                up,
            }))
        })
}

/// Whether `rules` leave out `path`: the deepest ignore file that says something of it
/// decides, a directory's in the order of its names, then the files outside the tree.
fn ignores(rules: Option<&Rules>, path: &RepoPath, is_dir: bool, bug: Planted) -> bool {
    if planted!(bug, OutsideFirst) {
        return decide(rules, path, is_dir, bug, |rules| rules.outside)
            .or_else(|| decide(rules, path, is_dir, bug, |rules| !rules.outside))
            .unwrap_or(false);
    }
    decide(rules, path, is_dir, bug, |_| true).unwrap_or(false)
}

/// What the first of `rules` that `taken` takes and that says something of `path` says.
fn decide(
    mut rules: Option<&Rules>,
    path: &RepoPath,
    is_dir: bool,
    bug: Planted,
    taken: impl Fn(&Rules) -> bool,
) -> Option<bool> {
    while let Some(here) = rules {
        if taken(here) {
            let decision = if here.outside && planted!(bug, OutsideInEveryDirectory) {
                in_every_directory(&here.patterns, path, is_dir)
            } else {
                below(here.dir.as_ref(), path).and_then(|below| here.patterns.decide(below, is_dir))
            };
            if decision.is_some() {
                return decision;
            }
        }
        rules = here.up.as_deref();
    }
    None
}

/// `path` from the directory `dir` (`None`: the root), if it is below it.
fn below<'p>(dir: Option<&RepoPath>, path: &'p RepoPath) -> Option<&'p str> {
    match dir {
        None => Some(path.as_str()),
        Some(dir) => path
            .as_str()
            .strip_prefix(dir.as_str())
            .and_then(|rest| rest.strip_prefix('/')),
    }
}

/// What `patterns` say of `path` from each directory above it, the deepest first: the
/// deliberate bug that applies the patterns from outside the tree as if every directory held
/// them.
fn in_every_directory(patterns: &Patterns, path: &RepoPath, is_dir: bool) -> Option<bool> {
    let path = path.as_str();
    let starts = path
        .match_indices('/')
        .map(|(at, _)| at + 1)
        .rev()
        .chain([0]);
    starts
        .filter_map(|start| path.get(start..))
        .find_map(|below| patterns.decide(below, is_dir))
}

/// What leaves out the entries of the subdirectory `path`, which the base holds if
/// `in_base`, of a directory whose entries `ignoring` leaves out: a path that the base holds
/// is never left out, but if the ignore files leave out the directory, they leave out
/// everything below it that the base lacks.
fn ignoring_below(ignoring: &Ignoring, path: &RepoPath, in_base: bool, bug: Planted) -> Ignoring {
    match ignoring {
        Ignoring::Rules(rules) if !in_base || !ignores(rules.as_deref(), path, true, bug) => {
            Ignoring::Rules(rules.clone())
        }
        _ => Ignoring::Everything,
    }
}

/// A directory as the disk lists it.
struct Listing {
    /// When its entries last changed; `None` if that can't be told.
    modified: Option<SystemTime>,
    /// Its entries, sorted by name, with what they are.
    entries: Vec<(OsString, Metadata)>,
}

/// Lists the directory at `sys` with the metadata of its entries, in one piece of blocking
/// work. `None` if it is no longer a directory: it was removed or replaced since its own
/// directory was listed. The root must be one, or a link to one (whose own time is then
/// unknown). Only the root is followed if it is a link, unless `follow` says otherwise.
async fn list<E: Env>(
    env: &E,
    sys: &Path,
    is_root: bool,
    follow: bool,
) -> io::Result<Option<Listing>> {
    let (fs, sys) = (env.fs().clone(), sys.to_path_buf());
    env.blocking(move || {
        let vanished = |error: &io::Error| {
            !is_root
                && matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                )
        };
        let here = match fs.metadata(&sys) {
            Ok(here) => here,
            Err(error) if vanished(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let modified = match here.kind {
            EntryKind::Dir => Some(here.modified),
            _ if is_root || follow => None,
            _ => return Ok(None),
        };
        match fs.read_dir_with_metadata(&sys) {
            Ok(entries) => Ok(Some(Listing { modified, entries })),
            Err(error) if vanished(&error) => Ok(None),
            Err(error) => Err(error),
        }
    })
    .await
}

/// A scan under way.
struct Scan<'a, E, B, F> {
    env: &'a E,
    base: &'a B,
    filter: &'a F,
    options: &'a Options,
    /// The cache, if it was read in the machine's current boot: none of it is trusted
    /// otherwise.
    old: Option<&'a StatCache>,
    /// The new cache, block by block.
    writer: Writer,
    status: Status,
    /// When the status began, read only where it has a clock file: what tells, from a
    /// listing, a file younger than `settle`.
    began: Option<SystemTime>,
    /// The file system's clock, once taken.
    clock: Clock,
    /// Whether an entry recorded the clock: then the status syncs the clock's file system
    /// before it returns.
    clocked: bool,
    /// Whether the sync went well, if it was made right after the clock: with the deliberate
    /// bug that does so.
    synced_early: Option<bool>,
}

/// The file system's clock, as a status takes it from the clock file: see "The file
/// system's clock" in the [crate documentation](crate).
#[derive(Clone, Copy, Debug)]
enum Clock {
    /// Not taken yet: no file younger than `settle` was about to be read.
    NotYet,
    /// The time the clock file was given, and the file system it is on.
    Taken {
        time: SystemTime,
        file_system: FileSystemId,
    },
    /// None to be had: there is no clock file, or it could not be written or read, or its
    /// file system can't be told. Files wait to settle.
    Missing,
}

/// Writes a byte to the clock file of `options` and reads back its time and its file
/// system, in one piece of blocking work: the file system's clock.
async fn take_clock<E: Env>(env: &E, options: &Options) -> Clock {
    let Some(path) = options.clock_file() else {
        return Clock::Missing;
    };
    let (fs, path) = (env.fs().clone(), path.to_path_buf());
    let taken = env
        .blocking(move || {
            let file = fs.open(&path, &OpenOptions::create())?;
            file.write_all_at(&[0], 0)?;
            file.metadata()
        })
        .await;
    match taken {
        Ok(Metadata {
            modified,
            file_system: Some(file_system),
            ..
        }) => Clock::Taken {
            time: modified,
            file_system,
        },
        // A failure only leaves the files to settle.
        _ => Clock::Missing,
    }
}

/// Syncs the file system of the clock file of `options`: whether it went well.
async fn sync_clock<E: Env>(env: &E, options: &Options) -> bool {
    let Some(path) = options.clock_file() else {
        return false;
    };
    let (fs, path) = (env.fs().clone(), path.to_path_buf());
    env.blocking(move || fs.sync_fs(&path)).await.is_ok()
}

/// The ignore file of a directory, read as soon as the directory was listed.
struct IgnoreRead {
    /// Where it is in the listing of its directory.
    index: usize,
    name: Name,
    path: RepoPath,
    /// What reading it found, which is also its status.
    found: Found,
    /// Why its lines apply nothing, if they can't be applied.
    problem: Option<ProblemKind>,
}

/// What a job read before it is judged.
enum Fetched<E> {
    /// A directory on the disk.
    Dir(Box<DirFetched<E>>),
    /// A directory of the base that is not one on the disk: its listing in the base.
    Removed {
        dir: RepoPath,
        listed: Result<Vec<(Name, BaseEntry)>, E>,
    },
    /// A directory below the root that holds a repository of its own: nothing in it is
    /// looked at.
    Nested(DirJob),
}

/// What the job of a directory on the disk read.
struct DirFetched<E> {
    job: DirJob,
    /// The directory, as the disk lists it.
    disk: io::Result<Option<Listing>>,
    /// Its ignore files that apply, the first deciding first, or why one could not be read.
    ignores: Result<Vec<IgnoreRead>, (PathBuf, io::Error)>,
    /// What leaves out its entries, its ignore files included.
    ignoring: Ignoring,
    /// Whether it is level with the base again, as the cache recorded it.
    level: Option<Level>,
    /// The base's directory, if it was listed: empty if the base has none there.
    base: Result<Vec<(Name, BaseEntry)>, E>,
    /// Whether the base was listed.
    listed: bool,
}

/// A directory found level with the base again.
struct Level {
    /// Its block in the old cache.
    block: Block,
    /// Its entries, left out or not.
    entries: u64,
    /// Its files vouched for by the cache.
    trusted: u64,
    /// Its entries left out.
    excluded: u64,
}

/// What the judging of one directory gathers for its new block.
#[derive(Default)]
struct DirWork {
    /// Its files and links: each name, its new entry, and its kind in the base.
    entries: Vec<(Name, Entry, Option<FileKind>)>,
    /// The directories of the base in it, with their tokens.
    subdirs: Vec<(Name, Option<Token>)>,
}

impl<E: Env, B: BaseTree, F: Filter> Scan<'_, E, B, F> {
    /// Whether `name`, in the directory `dir`, is left out on both sides: the administrative
    /// directory at the root, and with git's rules git's directory there.
    fn left_out_at_root(&self, dir: Option<&RepoPath>, name: &OsStr) -> bool {
        dir.is_none()
            && (name == OsStr::new(self.options.admin_dir())
                || self.options.git_rules().is_some()
                    && name == OsStr::new(Options::GIT_DIR)
                    && !planted!(self.options.bug, GitDirNotLeftOut))
    }

    /// Whether a directory listed as `listing` holds a repository of its own: an entry named
    /// as the administrative directory, a directory or a link; with git's rules, an entry
    /// `.git`, a directory, a link, or a file as in git's worktrees and submodules.
    fn holds_repository(&self, listing: &Listing) -> bool {
        let bug = self.options.bug;
        if planted!(bug, EnterNestedRepositories) {
            return false;
        }
        let kind = |name: &str| {
            let index = listing
                .entries
                .binary_search_by(|(at, _)| at.as_os_str().cmp(OsStr::new(name)))
                .ok()?;
            listing.entries.get(index).map(|(_, found)| found.kind)
        };
        match kind(self.options.admin_dir()) {
            Some(EntryKind::Dir | EntryKind::Symlink) => return true,
            _ if self.options.git_rules().is_none() => return false,
            _ => {}
        }
        match kind(Options::GIT_DIR) {
            Some(EntryKind::Dir | EntryKind::Symlink) => true,
            Some(EntryKind::File) => !planted!(bug, GitFileNotABoundary),
            _ => false,
        }
    }

    fn problem(&mut self, problem: Problem) {
        self.status.problems.push(problem);
    }

    /// Reads what `job` needs before it is judged: the directory on the disk, its ignore
    /// files, and the base's directory unless the directory is level with it again. A
    /// directory below the root that holds a repository needs nothing more.
    async fn fetch(&self, job: Job) -> Fetched<B::Error> {
        let job = match job {
            Job::Dir(job) => job,
            Job::Removed { dir, token } => {
                let listed = self.base.list(Some(&dir), token.as_ref()).await;
                return Fetched::Removed { dir, listed };
            }
        };
        let follow = planted!(self.options.bug, FollowDirLinks);
        let disk = list(self.env, &job.sys, job.dir.is_none(), follow).await;
        if let Ok(Some(listing)) = &disk
            && job.dir.is_some()
            && self.holds_repository(listing)
        {
            return Fetched::Nested(job);
        }
        let mut ignoring = job.ignoring.clone();
        let mut ignores = Ok(Vec::new());
        let mut level = None;
        if let (Ok(Some(listing)), Ignoring::Rules(up)) = (&disk, &job.ignoring) {
            ignores = self.read_ignore_files(&job, listing).await.map(|found| {
                // The first file decides first: the last is the first pushed on the chain.
                let mut rules = up.clone();
                let mut reads = Vec::with_capacity(found.len());
                for (read, patterns) in found.into_iter().rev() {
                    if !patterns.is_empty() {
                        rules = Some(Arc::new(Rules {
                            dir: job.dir.clone(),
                            patterns,
                            outside: false,
                            up: rules,
                        }));
                    }
                    reads.push(read);
                }
                reads.reverse();
                ignoring = Ignoring::Rules(rules);
                reads
            });
        }
        if let (Ok(Some(listing)), Ok(reads)) = (&disk, &ignores) {
            level = self.level_again(&job, listing, &ignoring, reads);
        }
        let listed = job.in_base && level.is_none() && disk.is_ok() && ignores.is_ok();
        let base = if listed {
            self.base.list(job.dir.as_ref(), job.token.as_ref()).await
        } else {
            Ok(Vec::new())
        };
        Fetched::Dir(Box::new(DirFetched {
            job,
            disk,
            ignores,
            ignoring,
            level,
            base,
            listed,
        }))
    }

    /// Reads the ignore files of the directory of `job` that `listing` lists as regular
    /// files, in the order of the options' names: what reading each found, and its patterns,
    /// none if it can't be applied.
    async fn read_ignore_files(
        &self,
        job: &DirJob,
        listing: &Listing,
    ) -> Result<Vec<(IgnoreRead, Patterns)>, (PathBuf, io::Error)> {
        let own = self.options.ignore_file();
        let git = self
            .options
            .git_rules()
            .map(|_| Options::GIT_IGNORE_FILE)
            .filter(|git| Some(*git) != own);
        let names = if planted!(self.options.bug, GitIgnoreFirst) {
            [git, own]
        } else {
            [own, git]
        };
        let mut found = Vec::new();
        for wanted in names.into_iter().flatten() {
            if let Some(read) = self.read_ignore_file(job, listing, wanted).await? {
                found.push(read);
            }
        }
        Ok(found)
    }

    /// Reads the ignore file `wanted` of the directory of `job`, if `listing` lists one that
    /// is a regular file: what reading it found, and its patterns, none if it can't be
    /// applied.
    async fn read_ignore_file(
        &self,
        job: &DirJob,
        listing: &Listing,
        wanted: &str,
    ) -> Result<Option<(IgnoreRead, Patterns)>, (PathBuf, io::Error)> {
        let Ok(index) = listing
            .entries
            .binary_search_by(|(name, _)| name.as_os_str().cmp(OsStr::new(wanted)))
        else {
            return Ok(None);
        };
        let Some((os_name, found)) = listing.entries.get(index) else {
            return Ok(None);
        };
        // A link or a directory of that name applies nothing.
        if found.kind != EntryKind::File || self.left_out_at_root(job.dir.as_ref(), os_name) {
            return Ok(None);
        }
        let Ok(name) = Name::new(wanted) else {
            return Ok(None);
        };
        let Ok(path) = child(job.dir.as_ref(), &name) else {
            return Ok(None);
        };
        let at = job.sys.join(os_name);
        let found = read(self.env, &at, EntryKind::File)
            .await
            .map_err(|error| (at, error))?;
        let (patterns, problem) = patterns(&found);
        let read = IgnoreRead {
            index,
            name,
            path,
            found,
            problem,
        };
        Ok(Some((read, patterns)))
    }

    /// Whether the directory of `job`, as `listing` lists it, is level with the base again,
    /// as the old cache recorded it, so that nothing of the base need be listed for it:
    /// the block's token is the job's, the names on the disk that `ignoring` does not leave
    /// out are the block's, the cache vouches for every file of the block and its kind is
    /// the one the base gives, every subdirectory of the block is a directory, and the
    /// ignore files, read as `ignores`, can be applied and hold what the block recorded.
    fn level_again(
        &self,
        job: &DirJob,
        listing: &Listing,
        ignoring: &Ignoring,
        ignores: &[IgnoreRead],
    ) -> Option<Level> {
        let (old, token) = (self.old?, job.token?);
        // An ignore file that can't be applied is a problem, which only a directory judged
        // entry by entry reports, whether the file is left out or not.
        if !job.in_base || ignores.iter().any(|read| read.problem.is_some()) {
            return None;
        }
        let block = old.block(job.dir.as_ref())?;
        if StatCache::token(&block) != Some(token) {
            return None;
        }
        let (settle, bug) = (self.options.settle(), self.options.bug);
        let links = self.options.makes_links();
        let mut recorded = old.entries(&block).peekable();
        let mut level = Level {
            block,
            entries: 0,
            trusted: 0,
            excluded: 0,
        };
        for (index, (os_name, found)) in listing.entries.iter().enumerate() {
            if self.left_out_at_root(job.dir.as_ref(), os_name) {
                continue;
            }
            level.entries += 1;
            let name = os_name.as_encoded_bytes();
            // A name of the base before this one is gone from the disk.
            if recorded.peek().is_some_and(|(at, _)| *at < name) {
                return None;
            }
            match recorded.next_if(|(at, _)| *at == name) {
                Some((_, Record::Dir(_))) => {
                    if found.kind != EntryKind::Dir {
                        return None;
                    }
                }
                // A time this system can't hold: the file must be read.
                Some((_, Record::Unreadable)) => return None,
                Some((_, Record::File { entry, base })) => {
                    let base = base?;
                    if let Some(read) = ignores.iter().find(|read| read.index == index) {
                        if !holds(read, &entry, base) {
                            return None;
                        }
                    } else {
                        let stat = Stat::from(found);
                        if !entry.vouches_for(&stat, listing.modified, settle, bug)
                            || kind_of(entry.link, found.executable, Some(base), links) != base
                        {
                            return None;
                        }
                        level.trusted += 1;
                    }
                }
                // A name the base lacks: left out, or the directory is not level.
                None => {
                    let path = name_of(os_name)
                        .ok()
                        .and_then(|name| child(job.dir.as_ref(), &name).ok())?;
                    let is_dir = found.kind == EntryKind::Dir;
                    if !self.leaves_out(&path, is_dir, ignoring) {
                        return None;
                    }
                    level.excluded += 1;
                }
            }
        }
        // Names of the base gone from the disk.
        if recorded.next().is_some() {
            return None;
        }
        Some(level)
    }

    /// The directory of `job`, below the root, holds a repository of its own: a problem,
    /// since nothing left it out. Nothing in it is looked at, the base's files below it are
    /// not reported removed, and the cache records nothing of it.
    fn nested(&mut self, job: &DirJob) {
        self.status.stats.dirs += 1;
        if planted!(self.options.bug, SkipNestedRepositories) {
            return;
        }
        if let Some(dir) = &job.dir {
            self.problem(Problem::at(dir, ProblemKind::NestedRepository));
        }
    }

    /// Every file of the base under `dir`, which `listed` lists, is removed.
    fn removed(
        &mut self,
        dir: &RepoPath,
        listed: Result<Vec<(Name, BaseEntry)>, B::Error>,
        next: &mut Vec<Job>,
    ) -> Result<(), StatusError<B::Error>> {
        let listed = listed.map_err(StatusError::Base)?;
        self.status.stats.base_dirs += 1;
        for (name, entry) in listed {
            let path = match child(Some(dir), &name) {
                Ok(path) => path,
                Err(error) => {
                    self.problem(Problem {
                        dir: Some(dir.clone()),
                        name: name.into_string().into(),
                        kind: ProblemKind::InvalidName(error),
                    });
                    continue;
                }
            };
            match entry {
                BaseEntry::File(was) => self.status.changes.push(Change::Removed { path, was }),
                BaseEntry::Dir(token) => next.push(Job::Removed { dir: path, token }),
            }
        }
        Ok(())
    }

    /// Scans a directory on the disk, as `fetched` read it: level again, or judged entry by
    /// entry against the base's.
    async fn dir(
        &mut self,
        fetched: DirFetched<B::Error>,
        next: &mut Vec<Job>,
    ) -> Result<(), StatusError<B::Error>> {
        let DirFetched {
            job,
            disk,
            ignores,
            ignoring,
            level,
            base,
            listed,
        } = fetched;
        let in_base = base.map_err(StatusError::Base)?;
        let listing = disk.map_err(|error| StatusError::Io {
            path: job.sys.clone(),
            error,
        })?;
        let ignores = ignores.map_err(|(path, error)| StatusError::Io { path, error })?;
        self.status.stats.base_dirs += u64::from(listed);
        for read in &ignores {
            self.status.stats.ignore_files += 1;
            if let Found::Read(reading) = &read.found {
                self.status.stats.retries += reading.retries;
            }
        }
        match (level, listing) {
            (Some(level), Some(_)) => {
                // Its ignore files were read, as they are in a directory judged entry by
                // entry.
                for read in &ignores {
                    if let Found::Read(_) = read.found {
                        self.status.stats.read += 1;
                    }
                }
                self.level(&job, &level, &ignoring, next);
                Ok(())
            }
            (_, listing) => {
                self.judge_dir(job, listing, in_base, ignores, ignoring, next)
                    .await
            }
        }
    }

    /// The directory of `job` is level with the base again, as `level` found it: its block
    /// is copied, and its subdirectories scanned with the tokens it records.
    fn level(&mut self, job: &DirJob, level: &Level, ignoring: &Ignoring, next: &mut Vec<Job>) {
        let stats = &mut self.status.stats;
        stats.dirs += 1;
        stats.entries += level.entries;
        stats.trusted += level.trusted;
        stats.excluded += level.excluded;
        stats.level += 1;
        let Some(old) = self.old else {
            return;
        };
        self.writer.copy(old, &level.block);
        for (name, record) in old.entries(&level.block) {
            let Record::Dir(token) = record else {
                continue;
            };
            let Some(name) = std::str::from_utf8(name)
                .ok()
                .and_then(|name| Name::new(name).ok())
            else {
                continue;
            };
            let Ok(path) = child(job.dir.as_ref(), &name) else {
                continue;
            };
            next.push(Job::Dir(DirJob {
                sys: job.sys.join(name.as_str()),
                in_base: true,
                token: Some(token),
                ignoring: ignoring_below(ignoring, &path, true, self.options.bug),
                dir: Some(path),
            }));
        }
    }

    /// Judges the directory of `job` entry by entry: on the disk as `listing` lists it,
    /// against the base's as `in_base` lists it, with its ignore files read as `ignores`, and
    /// `ignoring` leaving out what it leaves out. Then writes its new block.
    async fn judge_dir(
        &mut self,
        job: DirJob,
        listing: Option<Listing>,
        in_base: Vec<(Name, BaseEntry)>,
        ignores: Vec<IgnoreRead>,
        ignoring: Ignoring,
        next: &mut Vec<Job>,
    ) -> Result<(), StatusError<B::Error>> {
        let DirJob {
            dir, sys, token, ..
        } = job;
        let (changes, problems) = (self.status.changes.len(), self.status.problems.len());
        let present = listing.is_some();
        let (dir_modified, on_disk) = match listing {
            Some(listing) => {
                self.status.stats.dirs += 1;
                (listing.modified, listing.entries)
            }
            None => (None, Vec::new()),
        };
        let disk = self.disk_names(dir.as_ref(), on_disk);
        let base: Vec<(Name, BaseEntry)> = in_base
            .into_iter()
            .filter(|(name, _)| !self.left_out_at_root(dir.as_ref(), OsStr::new(name.as_str())))
            .collect();
        // The ignore files first, before any entry is judged.
        let mut own: Vec<(Name, Found)> = ignores
            .into_iter()
            .map(|read| {
                if let Some(problem) = read.problem {
                    self.problem(Problem::at(&read.path, problem));
                }
                (read.name, read.found)
            })
            .collect();

        let old = self.old;
        let old_block = old.and_then(|old| old.block(dir.as_ref()));
        let mut recorded = old.zip(old_block).map(|(old, block)| old.entries(&block));
        let mut work = DirWork::default();
        // The files to read, read at the same time once every entry is judged.
        let mut pending = Vec::new();
        for (name, was, found) in merged(base, disk) {
            let record = recorded
                .as_mut()
                .and_then(|recorded| recorded.seek(name.as_str().as_bytes()));
            if let Some(BaseEntry::Dir(token)) = was {
                work.subdirs.push((name.clone(), token));
            }
            let path = match child(dir.as_ref(), &name) {
                Ok(path) => path,
                Err(error) => {
                    self.problem(Problem {
                        dir: dir.clone(),
                        name: found.map_or_else(|| name.into_string().into(), |(os, _)| os),
                        kind: ProblemKind::InvalidName(error),
                    });
                    continue;
                }
            };
            match found {
                None => self.only_in_base(path, was, next),
                Some((os_name, found)) => {
                    let at = Here {
                        path,
                        sys: sys.join(os_name),
                        dir_modified,
                    };
                    let ready = own
                        .iter()
                        .position(|(own, _)| *own == name)
                        .map(|at| own.swap_remove(at).1);
                    let judged = self
                        .entry(
                            at, name, was, &found, &ignoring, ready, record, next, &mut work,
                        )
                        .await;
                    pending.extend(judged?);
                }
            }
        }
        self.read_pending(pending, &ignoring, next, &mut work)
            .await?;
        // Level: no change and no problem among its own entries, every directory of the base
        // a directory, and every other name left out.
        let level = present
            && self.status.changes.len() == changes
            && self.status.problems.len() == problems
            && next
                .iter()
                .all(|job| matches!(job, Job::Dir(DirJob { in_base: true, .. })));
        self.write_block(dir.as_ref(), token, level, work, old_block);
        Ok(())
    }

    /// The entries of the directory `dir` that `on_disk` lists, the administrative directory
    /// apart, by name, sorted; a name that can't be one is a problem.
    fn disk_names(
        &mut self,
        dir: Option<&RepoPath>,
        on_disk: Vec<(OsString, Metadata)>,
    ) -> Vec<(Name, OsString, Metadata)> {
        let mut disk = Vec::with_capacity(on_disk.len());
        for (os_name, found) in on_disk {
            if self.left_out_at_root(dir, &os_name) {
                continue;
            }
            self.status.stats.entries += 1;
            match name_of(&os_name) {
                Ok(name) => disk.push((name, os_name, found)),
                Err(kind) => self.problem(Problem {
                    dir: dir.cloned(),
                    name: os_name,
                    kind,
                }),
            }
        }
        disk
    }

    /// Writes the new block of the directory `dir`, judged entry by entry into `work`,
    /// found `level` with the base whose token for it is `token`; `old_block` was its block.
    fn write_block(
        &mut self,
        dir: Option<&RepoPath>,
        token: Option<Token>,
        level: bool,
        mut work: DirWork,
        old_block: Option<Block>,
    ) {
        if !work.entries.is_sorted_by(|a, b| a.0 < b.0) {
            work.entries.sort_by(|a, b| a.0.cmp(&b.0));
        }
        let complete = work.subdirs.iter().all(|(_, token)| token.is_some());
        let head = self.options.is_against_head();
        let token = token.filter(|_| head && level && complete);
        // Its entries all the old ones, and its token the old one (the same token, the same
        // subdirectories): the old block, as its bytes. Not against the head, the block
        // keeps what it recorded of the head, token and all, if its entries are the same.
        if let (Some(old), Some(block)) = (self.old, old_block)
            && (!head || StatCache::token(&block) == token)
            && same_entries(old, &block, &work.entries)
        {
            self.writer.copy(old, &block);
            return;
        }
        let mut items = Vec::with_capacity(work.entries.len() + work.subdirs.len());
        let mut subdirs = work
            .subdirs
            .iter()
            .filter(|_| token.is_some())
            .filter_map(|(name, token)| Some((name, (*token)?)))
            .peekable();
        for (name, entry, base) in &work.entries {
            while let Some((dir, token)) = subdirs.next_if(|(dir, _)| *dir < name) {
                items.push(Item::Dir {
                    name: dir.as_str(),
                    token,
                });
            }
            items.push(Item::File {
                name: name.as_str(),
                entry: *entry,
                base: *base,
            });
        }
        items.extend(subdirs.map(|(dir, token)| Item::Dir {
            name: dir.as_str(),
            token,
        }));
        self.writer.write(dir, token, &items);
    }

    /// Reads the files of `pending`, up to [`READ_AT_ONCE`] at the same time and as many as
    /// fit in the budget of bytes, and judges each in order; `ignoring` applies in their
    /// directory.
    async fn read_pending(
        &mut self,
        pending: Vec<Pending>,
        ignoring: &Ignoring,
        next: &mut Vec<Job>,
        work: &mut DirWork,
    ) -> Result<(), StatusError<B::Error>> {
        let (env, budget) = (self.env, self.options.read_budget());
        let mut pending = pending.into_iter().peekable();
        while pending.peek().is_some() {
            // At least one file, whatever its length.
            let (mut batch, mut bytes) = (Vec::new(), 0_u64);
            while let Some(file) = pending.next_if(|file: &Pending| {
                batch.is_empty()
                    || (batch.len() < READ_AT_ONCE && bytes.saturating_add(file.len) <= budget)
            }) {
                bytes = bytes.saturating_add(file.len);
                batch.push(file);
            }
            // The clock before the metadata of any file it may vouch for.
            let after = planted!(self.options.bug, ClockAfterReads);
            let young = batch.iter().any(|file| self.young(file));
            if !after && young {
                self.clock_once().await;
            }
            let readings =
                join_all(batch.iter().map(|file| read(env, &file.at.sys, file.kind))).await;
            if after && young {
                self.clock_once().await;
            }
            for (file, reading) in batch.into_iter().zip(readings) {
                let reading = reading.map_err(|error| StatusError::Io {
                    path: file.at.sys.clone(),
                    error,
                })?;
                if let Found::Read(reading) = &reading {
                    self.status.stats.retries += reading.retries;
                }
                let judged = Judged {
                    at: file.at,
                    name: file.name,
                    was: file.was,
                };
                self.judge(judged, reading, ignoring, next, Source::Batch, work);
            }
        }
        Ok(())
    }

    /// Whether the file of `pending` looks younger than `settle` from its listing, or, where
    /// it has no id, its directory does, so that the clock may vouch for it once it is read.
    /// Never without a clock file.
    fn young(&self, pending: &Pending) -> bool {
        let Some(began) = self.began else {
            return false;
        };
        let settle = self.options.settle();
        let unsettled = |time: SystemTime| time.checked_add(settle).is_none_or(|at| at > began);
        unsettled(pending.modified)
            || pending.id.is_none() && pending.at.dir_modified.is_some_and(unsettled)
    }

    /// Takes the file system's clock, if it was not taken yet: once per status.
    async fn clock_once(&mut self) {
        if !matches!(self.clock, Clock::NotYet) {
            return;
        }
        self.clock = take_clock(self.env, self.options).await;
        if matches!(self.clock, Clock::Taken { .. }) && planted!(self.options.bug, SyncBeforeReads)
        {
            self.synced_early = Some(sync_clock(self.env, self.options).await);
        }
    }

    /// The time of the clock for the entry that a reading on `file_system` made, in a
    /// directory whose entries last changed at `dir_modified`: if the clock was taken before
    /// the reading, on that file system, and it lets the next status trust the entry where
    /// nothing else does. The reading happened after the clock if the clock is taken now:
    /// it is only taken before the files of a batch are read, and their readings are judged
    /// before the next.
    fn clock_for(
        &self,
        entry: &Entry,
        file_system: Option<FileSystemId>,
        dir_modified: Option<SystemTime>,
    ) -> Option<SystemTime> {
        let Clock::Taken {
            time,
            file_system: clock_fs,
        } = self.clock
        else {
            return None;
        };
        if file_system != Some(clock_fs) && !planted!(self.options.bug, IgnoreFileSystem) {
            return None;
        }
        let (stat, settle, bug) = (entry.stat(), self.options.settle(), self.options.bug);
        if entry.vouches_for(&stat, dir_modified, settle, bug) {
            // Settled already: the clock adds nothing, and costs a sync.
            return None;
        }
        let with = Entry {
            clock: Some(time),
            ..*entry
        };
        with.vouches_for(&stat, dir_modified, settle, bug)
            .then_some(time)
    }

    /// Whether the entry at `path`, which the base lacks, is left out, by the ignore files or
    /// by the filter.
    fn leaves_out(&self, path: &RepoPath, is_dir: bool, ignoring: &Ignoring) -> bool {
        match ignoring {
            Ignoring::Everything => true,
            Ignoring::Rules(rules) => {
                ignores(rules.as_deref(), path, is_dir, self.options.bug)
                    || self.filter.excludes(path, is_dir)
            }
        }
    }

    /// The base has `was` at `path`, and the disk nothing.
    fn only_in_base(&mut self, path: RepoPath, was: Option<BaseEntry>, next: &mut Vec<Job>) {
        match was {
            Some(BaseEntry::File(was)) => self.status.changes.push(Change::Removed { path, was }),
            Some(BaseEntry::Dir(token)) => next.push(Job::Removed { dir: path, token }),
            None => {}
        }
    }

    /// The disk has what `found` describes at `at`, named `name`, and the base `was`;
    /// `ignoring` applies in its directory. `ready` is what reading it found already, for an
    /// ignore file; `record` is what the old cache recorded of it. A file that must be read
    /// is given back, to read with the others of its directory.
    #[expect(
        clippy::too_many_arguments,
        reason = "the entry, what the base, the disk and the cache say of it, and where it goes"
    )]
    async fn entry(
        &mut self,
        at: Here,
        name: Name,
        was: Option<BaseEntry>,
        found: &Metadata,
        ignoring: &Ignoring,
        ready: Option<Found>,
        record: Option<Record>,
        next: &mut Vec<Job>,
        work: &mut DirWork,
    ) -> Result<Option<Pending>, StatusError<B::Error>> {
        let is_dir = found.kind == EntryKind::Dir;
        let left_out = if was.is_none() {
            self.leaves_out(&at.path, is_dir, ignoring)
        } else {
            // A path that the base holds is never left out.
            planted!(self.options.bug, FilterBasePaths) && self.filter.excludes(&at.path, is_dir)
        };
        if left_out {
            self.status.stats.excluded += 1;
            return Ok(None);
        }
        let mut kind = found.kind;
        if planted!(self.options.bug, FollowDirLinks) && kind == EntryKind::Symlink {
            let (fs, sys) = (self.env.fs().clone(), at.sys.clone());
            if self.env.blocking(move || fs.read_dir(&sys).is_ok()).await {
                kind = EntryKind::Dir;
            }
        }
        let old = match record {
            Some(Record::File { entry, .. }) => Some(entry),
            Some(Record::Dir(_) | Record::Unreadable) | None => None,
        };
        match kind {
            EntryKind::Dir => self.disk_dir(at, was, ignoring, next),
            EntryKind::File | EntryKind::Symlink => {
                let judged = Judged { at, name, was };
                return Ok(self.file(judged, found, ignoring, ready, old, next, work));
            }
            EntryKind::Other => self.special(&at.path, was, next),
        }
        Ok(None)
    }

    /// The disk has a directory at `at`, and the base `was`; `ignoring` applies in the
    /// directory that holds it.
    fn disk_dir(
        &mut self,
        at: Here,
        was: Option<BaseEntry>,
        ignoring: &Ignoring,
        next: &mut Vec<Job>,
    ) {
        if let Some(BaseEntry::File(was)) = was {
            self.status.changes.push(Change::Removed {
                path: at.path.clone(),
                was,
            });
        }
        let (in_base, token) = match was {
            Some(BaseEntry::Dir(token)) => (true, token),
            _ => (false, None),
        };
        // A path that the base holds is never left out; but if the ignore files leave out
        // the directory, they leave out everything below it that the base lacks.
        let below = match was {
            None => ignoring_below(ignoring, &at.path, false, self.options.bug),
            Some(_) => ignoring_below(ignoring, &at.path, true, self.options.bug),
        };
        if !in_base && matches!(below, Ignoring::Everything) {
            // Nothing of the base is below it: it would all be left out.
            self.status.stats.excluded += 1;
            return;
        }
        next.push(Job::Dir(DirJob {
            dir: Some(at.path),
            sys: at.sys,
            in_base,
            token,
            ignoring: below,
        }));
    }

    /// The disk has something at `path` that can't be tracked, and the base `was`.
    fn special(&mut self, path: &RepoPath, was: Option<BaseEntry>, next: &mut Vec<Job>) {
        self.problem(Problem::at(path, ProblemKind::Special));
        if let Some(BaseEntry::Dir(token)) = was {
            next.push(Job::Removed {
                dir: path.clone(),
                token,
            });
        }
    }

    /// The disk has a file or a link where `judged` says, which `found` describes;
    /// `ignoring` applies in its directory. `ready` is what reading it found already, for an
    /// ignore file: then it is neither taken from the cache nor read again. `old` is its
    /// entry in the old cache. A file that the cache does not vouch for is given back, to be
    /// read.
    #[expect(
        clippy::too_many_arguments,
        reason = "the file, what the disk and the cache say of it, and where it goes"
    )]
    fn file(
        &mut self,
        judged: Judged,
        found: &Metadata,
        ignoring: &Ignoring,
        ready: Option<Found>,
        old: Option<Entry>,
        next: &mut Vec<Job>,
        work: &mut DirWork,
    ) -> Option<Pending> {
        if let Some(reading) = ready {
            // Read before its directory's other files, and never trusted: no clock for it.
            self.judge(
                judged,
                reading,
                ignoring,
                next,
                Source::IgnoreFile(old),
                work,
            );
            return None;
        }
        let Judged { at, name, was } = judged;
        let is_link = found.kind == EntryKind::Symlink;
        if !is_link && found.len > u64::from(MAX_PAYLOAD_LEN) {
            let kind = ProblemKind::TooLarge { size: found.len };
            self.problem(Problem::at(&at.path, kind));
            if let Some(BaseEntry::Dir(token)) = was {
                next.push(Job::Removed {
                    dir: at.path,
                    token,
                });
            }
            return None;
        }
        let settle = self.options.settle();
        if let Some(entry) = old
            && entry.vouches_for(
                &Stat::from(found),
                at.dir_modified,
                settle,
                self.options.bug,
            )
        {
            self.status.stats.trusted += 1;
            let now = FileState {
                content: entry.content,
                size: entry.size,
                kind: kind_of(
                    entry.link,
                    found.executable,
                    base_kind(was),
                    self.options.makes_links(),
                ),
            };
            work.entries.push((name, entry, base_kind(was)));
            self.compare(at.path, was, Some(now), next);
            return None;
        }
        Some(Pending {
            at,
            name,
            was,
            kind: found.kind,
            len: found.len,
            modified: found.modified,
            id: found.id,
        })
    }

    /// The disk has a file or a link where `judged` says, which reading found as `reading`;
    /// `ignoring` applies in its directory. `source` says why it was read: see [`Source`].
    fn judge(
        &mut self,
        judged: Judged,
        reading: Found,
        ignoring: &Ignoring,
        next: &mut Vec<Job>,
        source: Source,
        work: &mut DirWork,
    ) {
        let Judged { at, name, was } = judged;
        let base_kind = base_kind(was);
        match reading {
            Found::Read(reading) => {
                self.status.stats.read += 1;
                let links = self.options.makes_links();
                let kind = kind_of(reading.link, reading.executable, base_kind, links);
                let now = FileState::of(&reading.bytes, kind);
                let mut entry = Entry {
                    link: reading.link,
                    len: reading.stat.len,
                    modified: reading.stat.modified,
                    id: reading.stat.id,
                    content: now.content,
                    size: now.size,
                    checked: reading.checked,
                    clock: None,
                };
                match source {
                    // An ignore file read again, the same as before.
                    Source::IgnoreFile(Some(old))
                        if old.stat() == entry.stat()
                            && (old.content, old.size) == (entry.content, entry.size) =>
                    {
                        entry = old;
                    }
                    Source::IgnoreFile(_) => {}
                    Source::Batch => {
                        entry.clock = self.clock_for(&entry, reading.file_system, at.dir_modified);
                        self.clocked |= entry.clock.is_some();
                    }
                }
                work.entries.push((name, entry, base_kind));
                self.compare(at.path, was, Some(now), next);
            }
            Found::Gone => self.compare(at.path, was, None, next),
            Found::Problem(kind) => {
                self.problem(Problem::at(&at.path, kind));
                if let Some(BaseEntry::Dir(token)) = was {
                    next.push(Job::Removed {
                        dir: at.path,
                        token,
                    });
                }
            }
            // Judged again, as the directory it is now.
            Found::Became(EntryKind::Dir) => {
                if was.is_none() && self.leaves_out(&at.path, true, ignoring) {
                    self.status.stats.excluded += 1;
                } else {
                    self.disk_dir(at, was, ignoring, next);
                }
            }
            Found::Became(_) => self.special(&at.path, was, next),
        }
    }

    /// The base has `was` at `path`, and the disk a file holding `now`, or nothing.
    fn compare(
        &mut self,
        path: RepoPath,
        was: Option<BaseEntry>,
        now: Option<FileState>,
        next: &mut Vec<Job>,
    ) {
        let change = match (was, now) {
            (Some(BaseEntry::File(was)), Some(now)) if was != now => {
                Some(Change::Modified { path, was, now })
            }
            (Some(BaseEntry::File(was)), None) => Some(Change::Removed { path, was }),
            (Some(BaseEntry::Dir(token)), now) => {
                next.push(Job::Removed {
                    dir: path.clone(),
                    token,
                });
                now.map(|now| Change::Added { path, now })
            }
            (None, Some(now)) => Some(Change::Added { path, now }),
            (Some(BaseEntry::File(_)), Some(_)) | (None, None) => None,
        };
        self.status.changes.extend(change);
    }
}

/// A name of a directory, with what the base holds there, and what the disk does: its name
/// as the system gave it, and its metadata.
type Named = (Name, Option<BaseEntry>, Option<(OsString, Metadata)>);

/// The names of `base` and of `disk`, together, in the order of names: each with what the
/// base holds there and what the disk does.
fn merged(
    mut base: Vec<(Name, BaseEntry)>,
    mut disk: Vec<(Name, OsString, Metadata)>,
) -> Vec<Named> {
    // Both sorted already, but for a base that breaks its word.
    if !base.is_sorted_by(|a, b| a.0 < b.0) {
        base.sort_by(|a, b| a.0.cmp(&b.0));
    }
    if !disk.is_sorted_by(|a, b| a.0 < b.0) {
        disk.sort_by(|a, b| a.0.cmp(&b.0));
    }
    let mut merged = Vec::with_capacity(base.len().max(disk.len()));
    let (mut base, mut disk) = (base.into_iter().peekable(), disk.into_iter().peekable());
    loop {
        let order = match (base.peek(), disk.peek()) {
            (None, None) => return merged,
            (Some((in_base, _)), Some((on_disk, _, _))) => in_base.cmp(on_disk),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
        };
        let (was, found) = match order {
            Ordering::Less => (base.next(), None),
            Ordering::Greater => (None, disk.next()),
            Ordering::Equal => (base.next(), disk.next()),
        };
        let name = match (&was, &found) {
            (Some((name, _)), _) | (None, Some((name, _, _))) => name.clone(),
            (None, None) => return merged,
        };
        merged.push((
            name,
            was.map(|(_, was)| was),
            found.map(|(_, os_name, found)| (os_name, found)),
        ));
    }
}

/// The patterns of an ignore file, from what reading it `found`, and why they apply
/// nothing if they can't be applied.
fn patterns(found: &Found) -> (Patterns, Option<ProblemKind>) {
    let kind = match found {
        Found::Read(reading) if !reading.link => {
            let size = reading.bytes.len() as u64;
            if size > ignore::MAX_LEN {
                ProblemKind::IgnoreTooLarge { size }
            } else if let Ok(text) = std::str::from_utf8(&reading.bytes) {
                return (Patterns::parse(text), None);
            } else {
                ProblemKind::IgnoreNotUtf8
            }
        }
        // Too large to be read at all.
        Found::Problem(ProblemKind::TooLarge { size }) => {
            ProblemKind::IgnoreTooLarge { size: *size }
        }
        // Gone, no longer a regular file, or never holding still: no file to apply.
        _ => return (Patterns::default(), None),
    };
    (Patterns::default(), Some(kind))
}

/// Whether the ignore file `read`, read again, holds what `entry` recorded, as a file of
/// the base of kind `base`, and looks as it did.
fn holds(read: &IgnoreRead, entry: &Entry, base: FileKind) -> bool {
    let Found::Read(reading) = &read.found else {
        return false;
    };
    if reading.link || reading.stat != entry.stat() {
        return false;
    }
    // As if links were made, whatever the options: an ignore file applies as a regular
    // file, and where the base has a link at its path, its directory is judged entry by
    // entry, never found level.
    let kind = kind_of(false, reading.executable, Some(base), true);
    FileState::of(&reading.bytes, kind)
        == FileState {
            content: entry.content,
            size: entry.size,
            kind: base,
        }
}

/// Whether the entries of `block` in `old` are the files and links of `entries`, and no
/// other.
fn same_entries(
    old: &StatCache,
    block: &Block,
    entries: &[(Name, Entry, Option<FileKind>)],
) -> bool {
    let mut files = old
        .entries(block)
        .filter_map(|(name, record)| match record {
            Record::File { entry, .. } => Some((name, entry)),
            Record::Dir(_) | Record::Unreadable => None,
        });
    entries.iter().all(|(name, entry, _)| {
        files
            .next()
            .is_some_and(|(at, old)| at == name.as_str().as_bytes() && old == *entry)
    }) && files.next().is_none()
}

/// Where an entry is.
struct Here {
    path: RepoPath,
    /// Its path on the system.
    sys: PathBuf,
    /// When the entries of its directory last changed, if that can be told.
    dir_modified: Option<SystemTime>,
}

/// Why a file or a link was read.
#[derive(Clone, Copy)]
enum Source {
    /// The cache did not vouch for it: it was read with the others of its directory, and
    /// its entry may record the file system's clock, if one was taken before it.
    Batch,
    /// It is the ignore file of its directory, read whatever the cache said, and never with
    /// the clock: its entry in the old cache, if any, which stays if the file still looks
    /// the same and holds the same.
    IgnoreFile(Option<Entry>),
}

/// A file or a link being judged: where it is, its name, and what the base holds there.
struct Judged {
    at: Here,
    name: Name,
    was: Option<BaseEntry>,
}

/// How many directories are listed at the same time, at most.
const LIST_AT_ONCE: usize = 16;

/// How many files of a directory are read at the same time, at most: enough to keep the
/// disk and the cores busy, few enough to bound the threads of blocking work. The memory is
/// bounded by the budget of bytes.
const READ_AT_ONCE: usize = 32;

/// A file or a link that the cache does not vouch for, to read.
struct Pending {
    at: Here,
    /// Its name.
    name: Name,
    /// What the base holds at its path.
    was: Option<BaseEntry>,
    /// What the listing found: a file or a link.
    kind: EntryKind,
    /// Its length, as the listing found it.
    len: u64,
    /// Its modification time, as the listing found it.
    modified: SystemTime,
    /// Its id, as the listing found it.
    id: Option<FileId>,
}

/// The kind of the file of the base `was`, if it is one.
fn base_kind(was: Option<BaseEntry>) -> Option<FileKind> {
    match was {
        Some(BaseEntry::File(was)) => Some(was.kind),
        _ => None,
    }
}
