//! The status: which files of a working copy differ from the base.
//!
//! The scan walks the base and the disk together, one directory at a time: the base's
//! entries, sorted by name, against the disk's, read in one piece of blocking work with
//! the metadata of each. A file the stat cache vouches for is not read; any other is read
//! and hashed (see [`crate::read`]), and the cache gets a new entry for it.
//!
//! What waits on the disk is done several at a time, in the task of the status: the
//! directories still to scan are independent of each other, so up to [`LIST_AT_ONCE`] of
//! them are listed, on the disk and in the base, at the same time, and then judged one
//! after the other; the files of a directory that must be read are read up to
//! [`READ_AT_ONCE`] at the same time, as many as fit in the budget of bytes
//! ([`Options::read_budget`](crate::Options::read_budget)), once every entry of the
//! directory is judged, and their readings judged in the order of names. The answer is sorted at the end, so the
//! order of the work does not show in it.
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

use std::collections::{BTreeMap, BTreeSet};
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

use crate::Options;
use crate::base::{BaseEntry, BaseTree};
use crate::cache::{Entry, Stat, StatCache};
use crate::filter::Filter;
use crate::ignore::{self, Patterns};
use crate::join::join_all;
use crate::local::{child, name_of};
use crate::read::{Found, read};
use crate::state::{FileState, kind_of};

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
/// `cache` saves reading the files it vouches for (see the rule of trust in the [crate
/// documentation](crate)): none, if it was read in another boot of the machine or if the
/// system can't tell its boot ([`Env::boot`]). It is brought up to date: a file read gets a
/// new entry, the entries of paths that are gone are dropped, and it records the boot it
/// was read in. It is left as it was if the status fails.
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
    let mut scan = Scan {
        env,
        base,
        filter,
        options,
        cache: cache.read_in(boot, options.bug).then_some(&*cache),
        entries: BTreeMap::new(),
        status: Status::default(),
        began: options.clock_file().map(|_| env.now()),
        clock: Clock::NotYet,
        clocked: false,
        synced_early: None,
    };
    let mut jobs = vec![Job::Dir {
        dir: None,
        sys: root.to_path_buf(),
        in_base: true,
        ignoring: Ignoring::Rules(None),
    }];
    let follow = planted!(options.bug, FollowDirLinks);
    while !jobs.is_empty() {
        // The jobs on the stack are independent of each other: up to `LIST_AT_ONCE` of
        // them have their directories listed at the same time, then each is judged in turn.
        let batch: Vec<Job> = std::iter::from_fn(|| jobs.pop())
            .take(LIST_AT_ONCE)
            .collect();
        let fetched = join_all(batch.iter().map(|job| fetch(env, scan.base, follow, job))).await;
        for (job, fetched) in batch.into_iter().zip(fetched) {
            let mut next = Vec::new();
            match job {
                Job::Dir {
                    dir, sys, ignoring, ..
                } => scan.dir(dir, &sys, ignoring, fetched, &mut next).await?,
                Job::Removed(dir) => scan.removed(&dir, fetched, &mut next)?,
            }
            jobs.extend(next.into_iter().rev());
        }
    }
    let Scan {
        mut entries,
        mut status,
        clock,
        clocked,
        synced_early,
        ..
    } = scan;
    // What the clock vouches for must be durable before an entry may say so.
    if let (Clock::Taken { time, .. }, true) = (clock, clocked) {
        let synced = match synced_early {
            Some(synced) => synced,
            None => sync_clock(env, options).await,
        };
        if !synced && !planted!(options.bug, TrustUnsynced) {
            // Some entries trusted from the cache may have the same clock, from a status in
            // the same tick: they lose it too, which only costs a reading.
            for entry in entries.values_mut() {
                entry.clock = entry.clock.filter(|clock| *clock != time);
            }
        }
    }
    cache.replace(entries, boot);
    status.changes.sort_by(|a, b| a.path().cmp(b.path()));
    status.problems.sort_by(|a, b| a.key().cmp(&b.key()));
    Ok(status)
}

/// A directory still to scan.
enum Job {
    /// A directory on the disk at `sys`, and in the base if `in_base`; `ignoring` leaves out
    /// its entries.
    Dir {
        dir: Option<RepoPath>,
        sys: PathBuf,
        in_base: bool,
        ignoring: Ignoring,
    },
    /// A directory of the base that is not one on the disk: every file under it is removed.
    Removed(RepoPath),
}

/// The patterns of an ignore file, and those of the directories above.
struct Rules {
    /// The directory of the ignore file (`None`: the root).
    dir: Option<RepoPath>,
    patterns: Patterns,
    /// The rules of the directories above, if any applies.
    up: Option<Arc<Rules>>,
}

/// What leaves out the entries of a directory that the base lacks, besides the filter.
#[derive(Clone)]
enum Ignoring {
    /// The ignore files of the directory and of those above, the deepest first (`None`: no
    /// file applies).
    Rules(Option<Arc<Rules>>),
    /// Everything: the directory is held by the base, and the ignore files leave it out.
    Everything,
}

/// Whether `rules` leave out `path`: the deepest ignore file that says something of it
/// decides.
fn ignores(mut rules: Option<&Rules>, path: &RepoPath, is_dir: bool) -> bool {
    while let Some(here) = rules {
        let below = match &here.dir {
            None => Some(path.as_str()),
            Some(dir) => path
                .as_str()
                .strip_prefix(dir.as_str())
                .and_then(|rest| rest.strip_prefix('/')),
        };
        if let Some(decision) = below.and_then(|below| here.patterns.decide(below, is_dir)) {
            return decision;
        }
        rules = here.up.as_deref();
    }
    false
}

/// A directory as the disk lists it.
struct Listing {
    /// When its entries last changed; `None` if that can't be told.
    modified: Option<SystemTime>,
    /// Its entries, with what they are.
    entries: Vec<(OsString, Metadata)>,
}

/// Lists the directory at `sys`, in one piece of blocking work. `None` if it is no longer
/// a directory: it was removed or replaced since its own directory was listed. The root
/// must be one, or a link to one (whose own time is then unknown). Only the root is
/// followed if it is a link, unless `follow` says otherwise.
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
        let listed = match fs.read_dir(&sys) {
            Ok(listed) => listed,
            Err(error) if vanished(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut entries = Vec::with_capacity(listed.len());
        for entry in listed {
            match fs.metadata(&sys.join(&entry.name)) {
                Ok(found) => entries.push((entry.name, found)),
                // Removed since the listing.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) if vanished(&error) => return Ok(None),
                Err(error) => return Err(error),
            }
        }
        Ok(Some(Listing { modified, entries }))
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
    cache: Option<&'a StatCache>,
    /// The new entries of the cache.
    entries: BTreeMap<RepoPath, Entry>,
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

impl<E: Env, B: BaseTree, F: Filter> Scan<'_, E, B, F> {
    fn is_admin(&self, dir: Option<&RepoPath>, name: &OsStr) -> bool {
        dir.is_none() && name == OsStr::new(self.options.admin_dir())
    }

    fn problem(&mut self, problem: Problem) {
        self.status.problems.push(problem);
    }

    /// Every file of the base under `dir`, which `fetched` lists, is removed.
    fn removed(
        &mut self,
        dir: &RepoPath,
        fetched: Fetched<B::Error>,
        next: &mut Vec<Job>,
    ) -> Result<(), StatusError<B::Error>> {
        let listed = fetched.base.map_err(StatusError::Base)?;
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
                BaseEntry::Dir => next.push(Job::Removed(path)),
            }
        }
        Ok(())
    }

    /// Scans the directory `dir`, at `sys` on the disk, against the base's, as `fetched`
    /// lists both, leaving out what `ignoring` and the filter leave out.
    async fn dir(
        &mut self,
        dir: Option<RepoPath>,
        sys: &Path,
        ignoring: Ignoring,
        fetched: Fetched<B::Error>,
        next: &mut Vec<Job>,
    ) -> Result<(), StatusError<B::Error>> {
        let in_base = fetched.base.map_err(StatusError::Base)?;
        let listing = fetched.disk.map_err(|error| StatusError::Io {
            path: sys.to_path_buf(),
            error,
        })?;
        let (dir_modified, on_disk) = match listing {
            Some(listing) => {
                self.status.stats.dirs += 1;
                (listing.modified, listing.entries)
            }
            None => (None, Vec::new()),
        };

        let mut disk: BTreeMap<Name, (OsString, Metadata)> = BTreeMap::new();
        for (os_name, found) in on_disk {
            if self.is_admin(dir.as_ref(), &os_name) {
                continue;
            }
            self.status.stats.entries += 1;
            match name_of(&os_name) {
                Ok(name) => {
                    disk.insert(name, (os_name, found));
                }
                Err(kind) => self.problem(Problem {
                    dir: dir.clone(),
                    name: os_name,
                    kind,
                }),
            }
        }
        let mut base: BTreeMap<Name, BaseEntry> = in_base
            .into_iter()
            .filter(|(name, _)| !self.is_admin(dir.as_ref(), OsStr::new(name.as_str())))
            .collect();
        let names: BTreeSet<Name> = disk.keys().chain(base.keys()).cloned().collect();
        // The ignore file first, before any entry is judged.
        let (ignoring, mut own) = match ignoring {
            Ignoring::Rules(up) => self.ignore_file(dir.as_ref(), sys, &disk, up).await?,
            Ignoring::Everything => (Ignoring::Everything, None),
        };

        // The files to read, read at the same time once every entry is judged.
        let mut pending = Vec::new();
        for name in names {
            let was = base.remove(&name);
            let found = disk.remove(&name);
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
                    let ready = own.take_if(|(own, _)| *own == name).map(|(_, read)| read);
                    pending.extend(self.entry(at, was, &found, &ignoring, ready, next).await?);
                }
            }
        }
        self.read_pending(pending, &ignoring, next).await
    }

    /// Reads the files of `pending`, up to [`READ_AT_ONCE`] at the same time and as many as
    /// fit in the budget of bytes, and judges each in order; `ignoring` applies in their
    /// directory.
    async fn read_pending(
        &mut self,
        pending: Vec<Pending>,
        ignoring: &Ignoring,
        next: &mut Vec<Job>,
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
                self.judge(file.at, file.was, reading, ignoring, next, true);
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

    /// Reads the ignore file of the directory `dir`, at `sys`, if `disk` lists one that is a
    /// regular file: what leaves out the entries of the directory, the rules `up` of the
    /// directories above with its own, and what reading it found, which is also its status.
    async fn ignore_file(
        &mut self,
        dir: Option<&RepoPath>,
        sys: &Path,
        disk: &BTreeMap<Name, (OsString, Metadata)>,
        up: Option<Arc<Rules>>,
    ) -> Result<(Ignoring, Option<(Name, Found)>), StatusError<B::Error>> {
        let listed = self
            .options
            .ignore_file()
            .and_then(|name| disk.get_key_value(name));
        let Some((name, (os_name, found))) = listed else {
            return Ok((Ignoring::Rules(up), None));
        };
        // A link or a directory of that name applies nothing.
        let path = match child(dir, name) {
            Ok(path) if found.kind == EntryKind::File => path,
            _ => return Ok((Ignoring::Rules(up), None)),
        };
        let at = sys.join(os_name);
        let reading = read(self.env, &at, EntryKind::File)
            .await
            .map_err(|error| StatusError::Io { path: at, error })?;
        self.status.stats.ignore_files += 1;
        if let Found::Read(reading) = &reading {
            self.status.stats.retries += reading.retries;
        }
        let patterns = self.patterns(&path, &reading);
        let rules = if patterns.is_empty() {
            up
        } else {
            Some(Arc::new(Rules {
                dir: dir.cloned(),
                patterns,
                up,
            }))
        };
        Ok((Ignoring::Rules(rules), Some((name.clone(), reading))))
    }

    /// The patterns of the ignore file at `path`, from what reading it `found`. One that
    /// can't be applied is a problem, and applies nothing.
    fn patterns(&mut self, path: &RepoPath, found: &Found) -> Patterns {
        let kind = match found {
            Found::Read(reading) if !reading.link => {
                let size = reading.bytes.len() as u64;
                if size > ignore::MAX_LEN {
                    ProblemKind::IgnoreTooLarge { size }
                } else if let Ok(text) = std::str::from_utf8(&reading.bytes) {
                    return Patterns::parse(text);
                } else {
                    ProblemKind::IgnoreNotUtf8
                }
            }
            // Too large to be read at all.
            Found::Problem(ProblemKind::TooLarge { size }) => {
                ProblemKind::IgnoreTooLarge { size: *size }
            }
            // Gone, no longer a regular file, or never holding still: no file to apply.
            _ => return Patterns::default(),
        };
        self.problem(Problem::at(path, kind));
        Patterns::default()
    }

    /// Whether the entry at `path`, which the base lacks, is left out, by the ignore files or
    /// by the filter.
    fn leaves_out(&self, path: &RepoPath, is_dir: bool, ignoring: &Ignoring) -> bool {
        match ignoring {
            Ignoring::Everything => true,
            Ignoring::Rules(rules) => {
                ignores(rules.as_deref(), path, is_dir) || self.filter.excludes(path, is_dir)
            }
        }
    }

    /// The base has `was` at `path`, and the disk nothing.
    fn only_in_base(&mut self, path: RepoPath, was: Option<BaseEntry>, next: &mut Vec<Job>) {
        match was {
            Some(BaseEntry::File(was)) => self.status.changes.push(Change::Removed { path, was }),
            Some(BaseEntry::Dir) => next.push(Job::Removed(path)),
            None => {}
        }
    }

    /// The disk has what `found` describes at `at`, and the base `was`; `ignoring` applies
    /// in its directory. `ready` is what reading it found already, for an ignore file. A file
    /// that must be read is given back, to read with the others of its directory.
    async fn entry(
        &mut self,
        at: Here,
        was: Option<BaseEntry>,
        found: &Metadata,
        ignoring: &Ignoring,
        ready: Option<Found>,
        next: &mut Vec<Job>,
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
        match kind {
            EntryKind::Dir => self.disk_dir(at, was, ignoring, next),
            EntryKind::File | EntryKind::Symlink => {
                return Ok(self.file(at, was, found, ignoring, ready, next));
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
        let in_base = was == Some(BaseEntry::Dir);
        // A path that the base holds is never left out; but if the ignore files leave out
        // the directory, they leave out everything below it that the base lacks.
        let below = match ignoring {
            Ignoring::Rules(rules)
                if was.is_none() || !ignores(rules.as_deref(), &at.path, true) =>
            {
                Ignoring::Rules(rules.clone())
            }
            _ => Ignoring::Everything,
        };
        if !in_base && matches!(below, Ignoring::Everything) {
            // Nothing of the base is below it: it would all be left out.
            self.status.stats.excluded += 1;
            return;
        }
        next.push(Job::Dir {
            dir: Some(at.path),
            sys: at.sys,
            in_base,
            ignoring: below,
        });
    }

    /// The disk has something at `path` that can't be tracked, and the base `was`.
    fn special(&mut self, path: &RepoPath, was: Option<BaseEntry>, next: &mut Vec<Job>) {
        self.problem(Problem::at(path, ProblemKind::Special));
        if was == Some(BaseEntry::Dir) {
            next.push(Job::Removed(path.clone()));
        }
    }

    /// The disk has a file or a link at `at`, which `found` describes, and the base `was`;
    /// `ignoring` applies in its directory. `ready` is what reading it found already, for an
    /// ignore file: then it is neither taken from the cache nor read again. A file that the
    /// cache does not vouch for is given back, to be read.
    fn file(
        &mut self,
        at: Here,
        was: Option<BaseEntry>,
        found: &Metadata,
        ignoring: &Ignoring,
        ready: Option<Found>,
        next: &mut Vec<Job>,
    ) -> Option<Pending> {
        if let Some(reading) = ready {
            // Read before its directory's other files, and never trusted: no clock for it.
            self.judge(at, was, reading, ignoring, next, false);
            return None;
        }
        let is_link = found.kind == EntryKind::Symlink;
        if !is_link && found.len > u64::from(MAX_PAYLOAD_LEN) {
            let kind = ProblemKind::TooLarge { size: found.len };
            self.problem(Problem::at(&at.path, kind));
            if was == Some(BaseEntry::Dir) {
                next.push(Job::Removed(at.path));
            }
            return None;
        }
        let settle = self.options.settle();
        if let Some(entry) = self.cache.and_then(|cache| cache.get(&at.path))
            && entry.vouches_for(
                &Stat::from(found),
                at.dir_modified,
                settle,
                self.options.bug,
            )
        {
            let entry = *entry;
            self.status.stats.trusted += 1;
            let now = FileState {
                content: entry.content,
                size: entry.size,
                kind: kind_of(entry.link, found.executable, base_kind(was)),
            };
            self.entries.insert(at.path.clone(), entry);
            self.compare(at.path, was, Some(now), next);
            return None;
        }
        Some(Pending {
            at,
            was,
            kind: found.kind,
            len: found.len,
            modified: found.modified,
            id: found.id,
        })
    }

    /// The disk has a file or a link at `at`, which reading found as `reading`, and the base
    /// `was`; `ignoring` applies in its directory. `may_clock` says whether the reading may
    /// record the file system's clock, if one was taken before it.
    fn judge(
        &mut self,
        at: Here,
        was: Option<BaseEntry>,
        reading: Found,
        ignoring: &Ignoring,
        next: &mut Vec<Job>,
        may_clock: bool,
    ) {
        let base_kind = base_kind(was);
        match reading {
            Found::Read(reading) => {
                self.status.stats.read += 1;
                let kind = kind_of(reading.link, reading.executable, base_kind);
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
                if may_clock {
                    entry.clock = self.clock_for(&entry, reading.file_system, at.dir_modified);
                    self.clocked |= entry.clock.is_some();
                }
                self.entries.insert(at.path.clone(), entry);
                self.compare(at.path, was, Some(now), next);
            }
            Found::Gone => self.compare(at.path, was, None, next),
            Found::Problem(kind) => {
                self.problem(Problem::at(&at.path, kind));
                if was == Some(BaseEntry::Dir) {
                    next.push(Job::Removed(at.path));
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
            (Some(BaseEntry::Dir), now) => {
                next.push(Job::Removed(path.clone()));
                now.map(|now| Change::Added { path, now })
            }
            (None, Some(now)) => Some(Change::Added { path, now }),
            (Some(BaseEntry::File(_)), Some(_)) | (None, None) => None,
        };
        self.status.changes.extend(change);
    }
}

/// Where an entry is.
struct Here {
    path: RepoPath,
    /// Its path on the system.
    sys: PathBuf,
    /// When the entries of its directory last changed, if that can be told.
    dir_modified: Option<SystemTime>,
}

/// How many directories are listed at the same time, at most.
const LIST_AT_ONCE: usize = 16;

/// What a job reads before it is judged: the base's listing of its directory (empty if the
/// base has none there), and the disk's, for a directory on the disk.
struct Fetched<E> {
    base: Result<Vec<(Name, BaseEntry)>, E>,
    disk: io::Result<Option<Listing>>,
}

/// Reads what `job` needs, from `base` and from the disk of `env`; `follow` is the
/// deliberate bug that follows links to directories.
async fn fetch<E: Env, B: BaseTree>(
    env: &E,
    base: &B,
    follow: bool,
    job: &Job,
) -> Fetched<B::Error> {
    match job {
        Job::Dir {
            dir, sys, in_base, ..
        } => {
            let base = if *in_base {
                base.list(dir.as_ref()).await
            } else {
                Ok(Vec::new())
            };
            let disk = list(env, sys, dir.is_none(), follow).await;
            Fetched { base, disk }
        }
        Job::Removed(dir) => Fetched {
            base: base.list(Some(dir)).await,
            disk: Ok(None),
        },
    }
}

/// How many files of a directory are read at the same time, at most: enough to keep the
/// disk and the cores busy, few enough to bound the threads of blocking work. The memory is
/// bounded by the budget of bytes.
const READ_AT_ONCE: usize = 32;

/// A file or a link that the cache does not vouch for, to read.
struct Pending {
    at: Here,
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
