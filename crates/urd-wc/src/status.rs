//! The status: which files of a working copy differ from the base.
//!
//! The scan walks the base and the disk together, one directory at a time: the base's
//! entries, sorted by name, against the disk's, read in one piece of blocking work with
//! the metadata of each. A file the stat cache vouches for is not read; any other is read
//! and hashed (see [`crate::read`]), and the cache gets a new entry for it.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use urd_env::{EntryKind, Env, Fs, Metadata};
use urd_types::frame::MAX_PAYLOAD_LEN;
use urd_types::path::{Name, PathError, RepoPath};

use crate::Options;
use crate::base::{BaseEntry, BaseTree};
use crate::cache::{Entry, Stat, StatCache};
use crate::filter::Filter;
use crate::local::{child, name_of};
use crate::read::{Found, read};
use crate::state::{FileState, kind_of};

/// What a status found: the changes against the base, and the problems.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// The files that differ from the base, in the order of their paths.
    pub changes: Vec<Change>,
    /// What could not be tracked, in the order of its paths. A path with a problem has no
    /// change: it is neither removed nor unchanged.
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

/// An entry of the working copy that can't be tracked.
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
    /// Entries that the filter left out.
    pub excluded: u64,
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
/// tracked. Paths that the base lacks and `filter` excludes are left out, and so is the
/// administrative directory that `options` names.
///
/// `cache` saves reading the files it vouches for (see the rule of trust in the [crate
/// documentation](crate)): none, if it was read in another boot of the machine or if the
/// system can't tell its boot ([`Env::boot`]). It is brought up to date: a file read gets a
/// new entry, the entries of paths that are gone are dropped, and it records the boot it
/// was read in. It is left as it was if the status fails.
///
/// # Errors
///
/// If a directory can't be listed, a file or a link can't be read, or the base can't be
/// listed. A file that was listed and is gone when it is read was removed meanwhile, and is
/// treated as absent.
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
    };
    let mut jobs = vec![Job::Dir {
        dir: None,
        sys: root.to_path_buf(),
        in_base: true,
    }];
    while let Some(job) = jobs.pop() {
        let mut next = Vec::new();
        match job {
            Job::Dir { dir, sys, in_base } => scan.dir(dir, &sys, in_base, &mut next).await?,
            Job::Removed(dir) => scan.removed(&dir, &mut next).await?,
        }
        jobs.extend(next.into_iter().rev());
    }
    let Scan {
        entries,
        mut status,
        ..
    } = scan;
    cache.replace(entries, boot);
    status.changes.sort_by(|a, b| a.path().cmp(b.path()));
    status.problems.sort_by(|a, b| a.key().cmp(&b.key()));
    Ok(status)
}

/// A directory still to scan.
enum Job {
    /// A directory on the disk at `sys`, and in the base if `in_base`.
    Dir {
        dir: Option<RepoPath>,
        sys: PathBuf,
        in_base: bool,
    },
    /// A directory of the base that is not one on the disk: every file under it is removed.
    Removed(RepoPath),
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
}

impl<E: Env, B: BaseTree, F: Filter> Scan<'_, E, B, F> {
    fn is_admin(&self, dir: Option<&RepoPath>, name: &OsStr) -> bool {
        dir.is_none() && name == OsStr::new(self.options.admin_dir())
    }

    fn problem(&mut self, problem: Problem) {
        self.status.problems.push(problem);
    }

    /// Every file of the base under `dir` is removed.
    async fn removed(
        &mut self,
        dir: &RepoPath,
        next: &mut Vec<Job>,
    ) -> Result<(), StatusError<B::Error>> {
        let listed = self.base.list(Some(dir)).await.map_err(StatusError::Base)?;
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

    /// Scans the directory `dir`, at `sys` on the disk, against the base's if `in_base`.
    async fn dir(
        &mut self,
        dir: Option<RepoPath>,
        sys: &Path,
        in_base: bool,
        next: &mut Vec<Job>,
    ) -> Result<(), StatusError<B::Error>> {
        let in_base = if in_base {
            self.base
                .list(dir.as_ref())
                .await
                .map_err(StatusError::Base)?
        } else {
            Vec::new()
        };
        let follow = planted!(self.options.bug, FollowDirLinks);
        let listing = list(self.env, sys, dir.is_none(), follow)
            .await
            .map_err(|error| StatusError::Io {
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
                    self.entry(at, was, &found, next).await?;
                }
            }
        }
        Ok(())
    }

    /// The base has `was` at `path`, and the disk nothing.
    fn only_in_base(&mut self, path: RepoPath, was: Option<BaseEntry>, next: &mut Vec<Job>) {
        match was {
            Some(BaseEntry::File(was)) => self.status.changes.push(Change::Removed { path, was }),
            Some(BaseEntry::Dir) => next.push(Job::Removed(path)),
            None => {}
        }
    }

    /// The disk has what `found` describes at `at`, and the base `was`.
    async fn entry(
        &mut self,
        at: Here,
        was: Option<BaseEntry>,
        found: &Metadata,
        next: &mut Vec<Job>,
    ) -> Result<(), StatusError<B::Error>> {
        // The filter is only asked about what the base lacks.
        let asks = was.is_none() || planted!(self.options.bug, FilterBasePaths);
        if asks && self.filter.excludes(&at.path, found.kind == EntryKind::Dir) {
            self.status.stats.excluded += 1;
            return Ok(());
        }
        let mut kind = found.kind;
        if planted!(self.options.bug, FollowDirLinks) && kind == EntryKind::Symlink {
            let (fs, sys) = (self.env.fs().clone(), at.sys.clone());
            if self.env.blocking(move || fs.read_dir(&sys).is_ok()).await {
                kind = EntryKind::Dir;
            }
        }
        match kind {
            EntryKind::Dir => self.disk_dir(at, was, next),
            EntryKind::File | EntryKind::Symlink => self.file(at, was, found, next).await?,
            EntryKind::Other => self.special(&at.path, was, next),
        }
        Ok(())
    }

    /// The disk has a directory at `at`, and the base `was`.
    fn disk_dir(&mut self, at: Here, was: Option<BaseEntry>, next: &mut Vec<Job>) {
        if let Some(BaseEntry::File(was)) = was {
            self.status.changes.push(Change::Removed {
                path: at.path.clone(),
                was,
            });
        }
        next.push(Job::Dir {
            dir: Some(at.path),
            sys: at.sys,
            in_base: was == Some(BaseEntry::Dir),
        });
    }

    /// The disk has something at `path` that can't be tracked, and the base `was`.
    fn special(&mut self, path: &RepoPath, was: Option<BaseEntry>, next: &mut Vec<Job>) {
        self.problem(Problem::at(path, ProblemKind::Special));
        if was == Some(BaseEntry::Dir) {
            next.push(Job::Removed(path.clone()));
        }
    }

    /// The disk has a file or a link at `at`, which `found` describes, and the base `was`.
    async fn file(
        &mut self,
        at: Here,
        was: Option<BaseEntry>,
        found: &Metadata,
        next: &mut Vec<Job>,
    ) -> Result<(), StatusError<B::Error>> {
        let base_kind = match was {
            Some(BaseEntry::File(was)) => Some(was.kind),
            _ => None,
        };
        let is_link = found.kind == EntryKind::Symlink;
        if !is_link && found.len > u64::from(MAX_PAYLOAD_LEN) {
            let kind = ProblemKind::TooLarge { size: found.len };
            self.problem(Problem::at(&at.path, kind));
            if was == Some(BaseEntry::Dir) {
                next.push(Job::Removed(at.path));
            }
            return Ok(());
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
                kind: kind_of(entry.link, found.executable, base_kind),
            };
            self.entries.insert(at.path.clone(), entry);
            self.compare(at.path, was, Some(now), next);
            return Ok(());
        }
        let reading =
            read(self.env, &at.sys, found.kind)
                .await
                .map_err(|error| StatusError::Io {
                    path: at.sys.clone(),
                    error,
                })?;
        match reading {
            Found::Read(reading) => {
                self.status.stats.read += 1;
                self.status.stats.retries += reading.retries;
                let kind = kind_of(reading.link, reading.executable, base_kind);
                let now = FileState::of(&reading.bytes, kind);
                let entry = Entry {
                    link: reading.link,
                    len: reading.stat.len,
                    modified: reading.stat.modified,
                    id: reading.stat.id,
                    content: now.content,
                    size: now.size,
                    checked: reading.checked,
                };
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
            Found::Became(EntryKind::Dir) => {
                if was.is_some() || !self.filter.excludes(&at.path, true) {
                    self.disk_dir(at, was, next);
                }
            }
            Found::Became(_) => self.special(&at.path, was, next),
        }
        Ok(())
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
