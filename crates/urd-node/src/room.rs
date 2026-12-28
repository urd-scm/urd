//! The room the caches take on the disk: measured, bounded ([`NodeOptions::with_cache_limit`]),
//! and kept under the bound by evicting what was used least lately first: caches of
//! repositories, whole, and the files virtual working copies read.
//!
//! # What is evicted
//!
//! A cache of a repository, whole: its folder, with its store of objects and its records.
//! A store of objects keeps them in segments, each shared by many objects, and an index
//! that names them all: dropping objects one by one would leave segments partly dead and
//! entries naming what is gone. A whole cache goes at once, and leaves nothing behind that
//! names it. What a cache held is fetched again, by the next call that asks for it.
//!
//! A file that virtual working copies read, in the daemon's folder [`FILES_DIR`]: each is
//! the content of a file of a base, written once, whole, and never changed, so each goes
//! alone. A working copy that reads it anew fetches it again. One that read it keeps it
//! open until the kernel forgets the file: its name goes at once, its bytes only then.
//!
//! Never evicted: a file a working copy holds open now, and one read a moment ago
//! ([`PASS_AFTER`]), which a working copy may be opening; the changes of a working copy,
//! which it keeps in its own folder, never in [`FILES_DIR`], even those that began as a
//! file read there; and a file being written. A change on an open file of the base copies
//! the file read first: one evicted in that moment fails the change, which a try again
//! makes.
//!
//! # When
//!
//! A pass measures every cache in the folder after each write to a cache, a moment later
//! ([`PASS_AFTER`]), and at the daemon's start. The files read it measures at the start,
//! and again when they may take the caches past the bound: as each is fetched, what it
//! adds is counted. While all take more than the bound, it evicts what was used least
//! lately, then the next. A cache under a call — a fetch in flight, an answer still being
//! read from it, an opening — is never evicted: it is passed over, as a file read open or
//! read a moment ago is, and the pass comes back once the call ended, or the file was
//! closed. So a cache alone past the bound is evicted after its calls, not under them.
//!
//! The time a cache was last used is kept in memory as calls come, and written in its
//! folder ([`USED_FILE`]) at each pass and at the daemon's stop, so that the order outlives
//! the daemon. A cache whose time is lost, or never written, is the first to go. A file read
//! was last used when it was last opened since the daemon started, which is kept in memory
//! only, or else when it was fetched, as its time on the disk says.
//!
//! # A crash
//!
//! An eviction closes the cache, then renames its folder out of the way, to a name of the
//! folder of its server that starts with [`TRASH_PREFIX`], which no cache's name does, and
//! makes the rename durable; then it removes it. A crash before the rename leaves the cache
//! whole, a crash after leaves a folder the daemon removes when it next opens. Neither
//! leaves a cache half removed under its own name.
//!
//! [`NodeOptions::with_cache_limit`]: crate::NodeOptions::with_cache_limit

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use tokio::sync::Notify;
use urd_env::{EntryKind, Env, File as _, Fs, OpenOptions};

use crate::Shared;
use crate::origin::{Origins, Taken};
use crate::place::{CACHE_DIR, FILES_DIR, REDIRECTIONS_DIR, remove_tree};

/// How long after a write to a cache the next pass measures them: the writes of a fetch
/// come many at a time, and are measured together.
pub(crate) const PASS_AFTER: Duration = Duration::from_secs(1);

/// The file of a cache's folder that says when the cache was last used: milliseconds since
/// the Unix epoch, in decimal, then a new line.
pub const USED_FILE: &str = "used";

/// How the name of a cache's folder that is being removed starts, in the folder of its
/// server.
pub const TRASH_PREFIX: &str = "_evicted-";

/// What the caches of a daemon take on the disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// The bytes of their files: of the caches of repositories, and of the files virtual
    /// working copies read.
    pub bytes: u64,
    /// How many caches there are: one per repository of a server.
    pub caches: usize,
    /// How many files virtual working copies read are kept.
    pub files: usize,
}

/// What the caches in the daemon's folder `dir` take on the disk, measured now: whether a
/// daemon runs or not.
///
/// # Errors
///
/// If the disk fails. A folder without caches takes nothing.
pub async fn usage<E: Env>(env: &E, dir: &Path) -> io::Result<Usage> {
    let (fs, cache, files) = (env.fs().clone(), dir.join(CACHE_DIR), dir.join(FILES_DIR));
    let (caches, files) = env
        .blocking(move || Ok::<_, io::Error>((measure(&fs, &cache)?, contents(&fs, &files)?)))
        .await?;
    Ok(Usage {
        bytes: caches
            .iter()
            .map(|kept| kept.bytes)
            .sum::<u64>()
            .saturating_add(files.bytes),
        caches: caches.len(),
        files: files.kept.len(),
    })
}

/// What the folders of the paths virtual working copies redirect take on the disk, in the
/// daemon's folder `dir` ([`REDIRECTIONS_DIR`]), measured now: those being removed too. They
/// never count toward the bound of the caches.
///
/// # Errors
///
/// If the disk fails. A daemon without redirections takes nothing.
pub async fn redirected_bytes<E: Env>(env: &E, dir: &Path) -> io::Result<u64> {
    let (fs, folder) = (env.fs().clone(), dir.join(REDIRECTIONS_DIR));
    env.blocking(move || bytes_of(&fs, &folder)).await
}

/// The files virtual working copies read that are open now, and when each was last opened
/// since the daemon started: what a pass needs to evict them, the one used least lately
/// first, and never one open.
// Shown by the mounts, which are on Linux alone.
#[cfg_attr(not(target_os = "linux"), allow(unreachable_pub))]
pub struct Held {
    /// The time now, in milliseconds since the Unix epoch.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    clock: Box<dyn Fn() -> u64 + Send + Sync>,
    state: Mutex<HeldState>,
    /// Told when a file is closed while the caches are over the bound: a pass follows.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    wake: std::sync::Arc<Notify>,
    /// Whether the last pass left the caches over the bound.
    over: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct HeldState {
    /// How many handles hold each file open.
    open: BTreeMap<PathBuf, usize>,
    /// When each was last opened or closed.
    used: BTreeMap<PathBuf, u64>,
}

impl fmt::Debug for Held {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Held")
    }
}

impl Held {
    /// None held, the time read from `env`; `wake` told of a file closed while the caches
    /// are over the bound.
    pub(crate) fn new<E: Env>(env: E, wake: std::sync::Arc<Notify>) -> Self {
        Self {
            clock: Box::new(move || millis(env.now())),
            state: Mutex::default(),
            wake,
            over: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, HeldState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The file `path` is opened once more.
    #[cfg(target_os = "linux")]
    pub(crate) fn open(&self, path: &Path) {
        let now = (self.clock)();
        let mut state = self.state();
        *state.open.entry(path.to_path_buf()).or_default() += 1;
        state.used.insert(path.to_path_buf(), now);
    }

    /// A handle on the file `path` is closed.
    #[cfg(target_os = "linux")]
    pub(crate) fn close(&self, path: &Path) {
        let now = (self.clock)();
        let mut state = self.state();
        let mut closed = false;
        if let Some(count) = state.open.get_mut(path) {
            *count -= 1;
            if *count == 0 {
                state.open.remove(path);
                closed = true;
            }
        }
        state.used.insert(path.to_path_buf(), now);
        drop(state);
        // Kept as it was open, it may go now.
        if closed && self.over.load(std::sync::atomic::Ordering::Relaxed) {
            self.wake.notify_one();
        }
    }

    /// Whether the file `path` is open, and when it was last opened or closed, if it was
    /// since the daemon started.
    pub(crate) fn seen(&self, path: &Path) -> (bool, Option<u64>) {
        let state = self.state();
        (state.open.contains_key(path), state.used.get(path).copied())
    }

    /// Forgets the times of the files that are not open and not in `kept`: they are gone.
    fn keep_only(&self, kept: &[Content]) {
        let mut state = self.state();
        let HeldState { open, used } = &mut *state;
        let found: BTreeSet<&Path> = kept.iter().map(|content| content.path.as_path()).collect();
        used.retain(|path, _| open.contains_key(path) || found.contains(path.as_path()));
    }
}

/// The bound of a daemon's caches, and what keeps them under it.
pub(crate) struct Room {
    /// The bound, in bytes.
    pub(crate) limit: u64,
    /// Told of each write to a cache: a pass follows.
    pub(crate) wrote: std::sync::Arc<Notify>,
    /// Held by each opening of a cache, and by an eviction from the moment it picks its
    /// cache until the folder is out of the way: so no cache is opened in a folder that is
    /// being evicted.
    pub(crate) openings: tokio::sync::Mutex<()>,
    /// What the caches took at the end of the last pass.
    usage: Mutex<Usage>,
    /// The files read that virtual working copies hold open, and when each was used.
    pub(crate) held: std::sync::Arc<Held>,
    /// What the files read take, in bytes and in files: as last measured, with what each
    /// fetch since added; `None` until a pass measures them.
    files: Mutex<Option<(u64, usize)>>,
}

impl Room {
    /// The room of caches bounded by `limit` bytes, the time read from `env`.
    pub(crate) fn new<E: Env>(limit: u64, env: E) -> Self {
        let wrote = std::sync::Arc::new(Notify::new());
        Self {
            limit,
            held: std::sync::Arc::new(Held::new(env, std::sync::Arc::clone(&wrote))),
            wrote,
            openings: tokio::sync::Mutex::new(()),
            usage: Mutex::default(),
            files: Mutex::default(),
        }
    }

    /// What the caches took at the end of the last pass.
    pub(crate) fn usage(&self) -> Usage {
        *self.usage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A virtual working copy fetched a content of `bytes`, which it keeps in a file read:
    /// a pass follows.
    #[cfg(target_os = "linux")]
    pub(crate) fn fetched(&self, bytes: u64) {
        if let Some((total, count)) = self
            .files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            *total = total.saturating_add(bytes);
            *count += 1;
        }
        self.wrote.notify_one();
    }

    fn files(&self) -> Option<(u64, usize)> {
        *self.files.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_files(&self, files: (u64, usize)) {
        *self.files.lock().unwrap_or_else(PoisonError::into_inner) = Some(files);
    }
}

/// A cache found on the disk.
#[derive(Debug)]
struct Kept {
    /// Its folder.
    path: PathBuf,
    /// The bytes of its files.
    bytes: u64,
    /// When it was last used, as its folder says.
    used: Option<u64>,
}

/// Measures the caches of the daemon's folder of caches `cache`: each folder in the folder
/// of a server, but the ones being removed. What vanishes as it is measured is not counted.
fn measure<F: Fs>(fs: &F, cache: &Path) -> io::Result<Vec<Kept>> {
    let mut kept = Vec::new();
    for (server, found) in listed(fs, cache)? {
        if found.kind != EntryKind::Dir {
            continue;
        }
        let server = cache.join(server);
        for (name, found) in listed(fs, &server)? {
            if found.kind != EntryKind::Dir || is_trash(&name) {
                continue;
            }
            let path = server.join(name);
            kept.push(Kept {
                bytes: bytes_of(fs, &path)?,
                used: read_used(fs, &path),
                path,
            });
        }
    }
    Ok(kept)
}

/// The entries of the folder `dir`, with their metadata: none if it is gone.
fn listed<F: Fs>(fs: &F, dir: &Path) -> io::Result<Vec<(std::ffi::OsString, urd_env::Metadata)>> {
    match fs.read_dir_with_metadata(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        listed => listed,
    }
}

/// The bytes of the files in the folder `dir`, and in its folders.
fn bytes_of<F: Fs>(fs: &F, dir: &Path) -> io::Result<u64> {
    let mut bytes = 0_u64;
    for (name, found) in listed(fs, dir)? {
        bytes = bytes.saturating_add(match found.kind {
            EntryKind::File => found.len,
            EntryKind::Dir => bytes_of(fs, &dir.join(name))?,
            EntryKind::Symlink | EntryKind::Other => 0,
        });
    }
    Ok(bytes)
}

/// A file read, kept in the daemon's folder of the files read.
#[derive(Debug)]
struct Content {
    path: PathBuf,
    bytes: u64,
    /// When it was written, in milliseconds since the Unix epoch.
    written: u64,
}

/// The files read in the folder `files`, and the bytes of everything in it.
#[derive(Debug, Default)]
struct Contents {
    kept: Vec<Content>,
    bytes: u64,
}

/// Measures the files read in the daemon's folder `files`: in the folder of each set of
/// them, each file in a folder named by two hexadecimal digits. Anything else there — a
/// file being written — is counted, but never evicted. What vanishes as it is measured is
/// not counted.
fn contents<F: Fs>(fs: &F, files: &Path) -> io::Result<Contents> {
    let mut found = Contents::default();
    for (set, entry) in listed(fs, files)? {
        if entry.kind != EntryKind::Dir {
            found.bytes = found.bytes.saturating_add(len_of(&entry));
            continue;
        }
        let set = files.join(set);
        for (name, entry) in listed(fs, &set)? {
            let path = set.join(&name);
            if entry.kind != EntryKind::Dir {
                found.bytes = found.bytes.saturating_add(len_of(&entry));
                continue;
            }
            if !is_prefix(&name) {
                found.bytes = found.bytes.saturating_add(bytes_of(fs, &path)?);
                continue;
            }
            for (name, entry) in listed(fs, &path)? {
                match entry.kind {
                    EntryKind::File => {
                        found.bytes = found.bytes.saturating_add(entry.len);
                        found.kept.push(Content {
                            path: path.join(name),
                            bytes: entry.len,
                            written: millis(entry.modified),
                        });
                    }
                    EntryKind::Dir => {
                        let bytes = bytes_of(fs, &path.join(name))?;
                        found.bytes = found.bytes.saturating_add(bytes);
                    }
                    EntryKind::Symlink | EntryKind::Other => {}
                }
            }
        }
    }
    Ok(found)
}

/// The bytes of the entry, if it is a file.
fn len_of(entry: &urd_env::Metadata) -> u64 {
    if entry.kind == EntryKind::File {
        entry.len
    } else {
        0
    }
}

/// Whether `name` is that of a folder of files read: two lowercase hexadecimal digits.
fn is_prefix(name: &std::ffi::OsStr) -> bool {
    let name = name.as_encoded_bytes();
    name.len() == 2
        && name
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}

/// Removes the files read `paths`: the bytes of those removed, and how many. One already
/// gone counts as none; one that does not go is said.
fn remove_contents<F: Fs>(fs: &F, paths: &[(PathBuf, u64)]) -> (u64, usize) {
    let (mut bytes, mut count) = (0_u64, 0);
    for (path, len) in paths {
        match fs.remove_file(path) {
            Ok(()) => {
                bytes = bytes.saturating_add(*len);
                count += 1;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(file = %path.display(), %error, "a file read was not evicted");
            }
        }
    }
    (bytes, count)
}

/// Whether `name`, in the folder of a server, is that of a cache being removed.
pub(crate) fn is_trash(name: &std::ffi::OsStr) -> bool {
    name.to_string_lossy().starts_with(TRASH_PREFIX)
}

/// When the cache in `dir` was last used, as its [`USED_FILE`] says, if it says.
pub(crate) fn read_used<F: Fs>(fs: &F, dir: &Path) -> Option<u64> {
    let file = fs
        .open(&dir.join(USED_FILE), &OpenOptions::read_only())
        .ok()?;
    let mut bytes = [0; 24];
    let read = file.read_at(&mut bytes, 0).ok()?;
    std::str::from_utf8(&bytes[..read])
        .ok()?
        .strip_suffix('\n')?
        .parse()
        .ok()
}

/// Writes in the cache's folder `dir` that it was last used at `used`. Not made durable: a
/// crash may lose it, and the cache is then the first to go.
pub(crate) fn write_used<F: Fs>(fs: &F, dir: &Path, used: u64) -> io::Result<()> {
    let file = fs.open(
        &dir.join(USED_FILE),
        &OpenOptions {
            truncate: true,
            ..OpenOptions::create()
        },
    )?;
    file.write_all_at(format!("{used}\n").as_bytes(), 0)
}

/// `time` as milliseconds since the Unix epoch.
pub(crate) fn millis(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Keeps the caches of the daemon under its bound, from its start to its stop: a pass now,
/// then a moment after each write to a cache.
pub(crate) async fn janitor<E: Env>(shared: std::sync::Arc<Shared<E>>) {
    let origins = &shared.origins;
    let room = &origins.room;
    loop {
        if pass(origins).await {
            // Over the bound, with a cache under a call: once it ends, another pass.
            room.wrote.notify_one();
        }
        for wait in [None, Some(PASS_AFTER)] {
            tokio::select! {
                biased;
                _ = origins.stopping.acquire() => return,
                () = async {
                    match wait {
                        None => room.wrote.notified().await,
                        Some(wait) => tokio::time::sleep(wait).await,
                    }
                } => {}
            }
        }
    }
}

/// What a pass may evict, the one used least lately first.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Candidate {
    /// A cache of a repository, in its folder.
    Cache { path: PathBuf, bytes: u64 },
    /// A file read.
    File { path: PathBuf, bytes: u64 },
}

/// The order a pass evicts in: by the time each was last used, then the caches first.
fn in_order(mut candidates: Vec<(u64, Candidate)>) -> Vec<(u64, Candidate)> {
    candidates.sort();
    candidates
}

/// Measures the caches, and the files read when they may take all past the bound; evicts
/// what was used least lately while all take more than the bound; saves when each opened
/// cache was last used. Whether they are still over the bound, with a cache or a file
/// passed over as it was in use.
async fn pass<E: Env>(origins: &Origins<E>) -> bool {
    let (env, room) = (&origins.env, &origins.room);
    let (fs, cache) = (env.fs().clone(), origins.dir.join(CACHE_DIR));
    let measured = match env.blocking(move || measure(&fs, &cache)).await {
        Ok(measured) => measured,
        Err(error) => {
            tracing::warn!(%error, "the caches were not measured");
            return false;
        }
    };
    let used = origins.used();
    let mut candidates: Vec<(u64, Candidate)> = Vec::new();
    let mut usage = Usage {
        bytes: measured.iter().map(|kept| kept.bytes).sum(),
        caches: measured.len(),
        files: 0,
    };
    for kept in measured {
        let time = used.get(&kept.path).copied().max(kept.used).unwrap_or(0);
        let (path, bytes) = (kept.path, kept.bytes);
        candidates.push((time, Candidate::Cache { path, bytes }));
    }
    let files = files_read(origins, usage.bytes, &mut candidates).await;
    usage.bytes = usage.bytes.saturating_add(files.0);
    usage.files = files.1;
    let mut busy = false;
    if usage.bytes > room.limit {
        // A file read a moment ago may be being opened: it stays, until the next pass.
        let lately = millis(env.now()).saturating_sub(millis_of(PASS_AFTER));
        let mut doomed: Vec<(PathBuf, u64)> = Vec::new();
        let mut doomed_bytes = 0_u64;
        for (time, candidate) in in_order(candidates) {
            if usage.bytes.saturating_sub(doomed_bytes) <= room.limit
                || origins.stopping.is_closed()
            {
                break;
            }
            match candidate {
                Candidate::File { path, bytes } => {
                    if time > lately {
                        busy = true;
                        continue;
                    }
                    doomed_bytes = doomed_bytes.saturating_add(bytes);
                    doomed.push((path, bytes));
                }
                Candidate::Cache { path, bytes } => {
                    // The files picked before it go first.
                    let (gone, count) = evict_files(env, room, std::mem::take(&mut doomed)).await;
                    (doomed_bytes, usage.bytes) = (0, usage.bytes.saturating_sub(gone));
                    usage.files = usage.files.saturating_sub(count);
                    if usage.bytes <= room.limit {
                        break;
                    }
                    match evict(origins, &path, time).await {
                        Evicted::Yes => {
                            tracing::info!(cache = %path.display(), bytes, limit = room.limit, "a cache was evicted");
                            usage.bytes = usage.bytes.saturating_sub(bytes);
                            usage.caches -= 1;
                        }
                        Evicted::Busy => busy = true,
                        Evicted::Failed => {}
                    }
                }
            }
        }
        let (gone, count) = evict_files(env, room, doomed).await;
        usage.bytes = usage.bytes.saturating_sub(gone);
        usage.files = usage.files.saturating_sub(count);
    }
    *room.usage.lock().unwrap_or_else(PoisonError::into_inner) = usage;
    room.held.over.store(
        usage.bytes > room.limit,
        std::sync::atomic::Ordering::Relaxed,
    );
    origins.save_used().await;
    busy && usage.bytes > room.limit
}

/// What the files read take, in bytes and in files: measured, with each that may be
/// evicted added to `candidates`, when they are not known or may take the caches, of
/// `caches` bytes, past the bound; else as counted since they last were.
async fn files_read<E: Env>(
    origins: &Origins<E>,
    caches: u64,
    candidates: &mut Vec<(u64, Candidate)>,
) -> (u64, usize) {
    let (env, room) = (&origins.env, &origins.room);
    if let Some((bytes, count)) = room.files()
        && caches.saturating_add(bytes) <= room.limit
    {
        return (bytes, count);
    }
    let (fs, files) = (env.fs().clone(), origins.dir.join(FILES_DIR));
    let found = match env.blocking(move || contents(&fs, &files)).await {
        Ok(found) => found,
        Err(error) => {
            tracing::warn!(%error, "the files read were not measured");
            return room.files().unwrap_or_default();
        }
    };
    room.held.keep_only(&found.kept);
    let measured = (found.bytes, found.kept.len());
    room.set_files(measured);
    for content in found.kept {
        let (open, seen) = room.held.seen(&content.path);
        if open {
            continue;
        }
        let time = seen.unwrap_or(0).max(content.written);
        let (path, bytes) = (content.path, content.bytes);
        candidates.push((time, Candidate::File { path, bytes }));
    }
    measured
}

/// Removes the files read `doomed`, and counts what they took no more: the bytes and the
/// files removed.
async fn evict_files<E: Env>(env: &E, room: &Room, doomed: Vec<(PathBuf, u64)>) -> (u64, usize) {
    if doomed.is_empty() {
        return (0, 0);
    }
    let fs = env.fs().clone();
    let (bytes, count) = env.blocking(move || remove_contents(&fs, &doomed)).await;
    if count > 0 {
        tracing::info!(
            files = count,
            bytes,
            limit = room.limit,
            "files read were evicted"
        );
    }
    if let Some((total, kept)) = room.files() {
        room.set_files((total.saturating_sub(bytes), kept.saturating_sub(count)));
    }
    (bytes, count)
}

/// `wait` in milliseconds.
fn millis_of(wait: Duration) -> u64 {
    u64::try_from(wait.as_millis()).unwrap_or(u64::MAX)
}

/// What became of a cache a pass meant to evict.
enum Evicted {
    /// It is gone.
    Yes,
    /// It was under a call, or used since the pass measured it: it stays.
    Busy,
    /// Its folder did not move: it stays, closed.
    Failed,
}

/// Evicts the cache in the folder `path`, unless it is under a call or was used after
/// `seen`.
async fn evict<E: Env>(origins: &Origins<E>, path: &Path, seen: u64) -> Evicted {
    let env = &origins.env;
    let opening = origins.room.openings.lock().await;
    match origins.take_idle(path, seen) {
        Taken::Busy => return Evicted::Busy,
        Taken::Idle(cache) => cache.shut().await,
        Taken::Closed => {}
    }
    let moved = match trash_name(env) {
        Ok(name) => {
            let (fs, from) = (env.fs().clone(), path.to_path_buf());
            env.blocking(move || move_away(&fs, &from, &name)).await
        }
        Err(error) => Err(error),
    };
    drop(opening);
    match moved {
        Ok(trash) => {
            let fs = env.fs().clone();
            if let Err(error) = env.blocking(move || remove_tree(&fs, &trash)).await {
                tracing::warn!(cache = %path.display(), %error, "an evicted cache was not removed whole: the daemon removes the rest when it next opens");
            }
            Evicted::Yes
        }
        Err(error) => {
            tracing::warn!(cache = %path.display(), %error, "a cache was not evicted");
            Evicted::Failed
        }
    }
}

/// A new name for a folder being removed.
fn trash_name<E: Env>(env: &E) -> io::Result<String> {
    Ok(format!("{TRASH_PREFIX}{:016x}", env.random_u64()?))
}

/// Renames the cache's folder `from` to `name` in the same folder, durably; the new path.
fn move_away<F: Fs>(fs: &F, from: &Path, name: &str) -> io::Result<PathBuf> {
    let parent = from
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "a cache has a parent"))?;
    let to = parent.join(name);
    fs.rename(from, &to)?;
    fs.sync_dir(parent)?;
    Ok(to)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new, empty folder in the system's temporary folder, named after `what`.
    fn scratch(env: &urd_env::RealEnv, what: &str) -> PathBuf {
        let name = format!("urd-room-{what}-{:016x}", env.random_u64().unwrap());
        let dir = std::env::temp_dir().join(name);
        env.fs().create_dir_all(&dir).unwrap();
        dir
    }

    /// Writes `len` bytes at `path`, making its folder.
    fn write<F: Fs>(fs: &F, path: &Path, len: usize) {
        fs.create_dir_all(path.parent().unwrap()).unwrap();
        let file = fs.open(path, &OpenOptions::create_new()).unwrap();
        file.write_all_at(&vec![b'x'; len], 0).unwrap();
    }

    #[test]
    fn the_files_read_are_those_under_folders_of_two_digits_and_the_rest_is_counted_alone() {
        let env = urd_env::RealEnv::new();
        let fs = env.fs();
        let dir = scratch(&env, "contents");
        let files = dir.join(FILES_DIR);
        // No folder: nothing.
        let none = contents(fs, &files).unwrap();
        assert_eq!((none.kept.len(), none.bytes), (0, 0));

        let set = files.join("0123456789abcdef");
        write(fs, &set.join("ab").join("cdef01"), 3);
        write(fs, &set.join("9f").join("00aa"), 4);
        // Being written, and not a folder of contents: counted, never evicted.
        write(fs, &set.join("tmp").join("0001"), 5);
        write(fs, &set.join("zz").join("cdef"), 6);
        write(fs, &files.join("stray"), 7);
        let found = contents(fs, &files).unwrap();
        let mut kept: Vec<(PathBuf, u64)> = found
            .kept
            .iter()
            .map(|content| (content.path.clone(), content.bytes))
            .collect();
        kept.sort();
        assert_eq!(
            kept,
            [
                (set.join("9f").join("00aa"), 4),
                (set.join("ab").join("cdef01"), 3),
            ]
        );
        assert_eq!(found.bytes, 3 + 4 + 5 + 6 + 7);
        assert!(found.kept.iter().all(|content| content.written > 0));

        // Removed, they count no more; one already gone, as none.
        let doomed = vec![
            (set.join("ab").join("cdef01"), 3),
            (set.join("ab").join("gone"), 9),
        ];
        assert_eq!(remove_contents(fs, &doomed), (3, 1));
        assert_eq!(contents(fs, &files).unwrap().bytes, 4 + 5 + 6 + 7);
        remove_tree(fs, &dir).unwrap();
    }

    #[test]
    fn what_was_used_least_lately_goes_first_and_a_cache_before_a_file_of_its_time() {
        let file = |name: &str| Candidate::File {
            path: PathBuf::from(name),
            bytes: 1,
        };
        let cache = |name: &str| Candidate::Cache {
            path: PathBuf::from(name),
            bytes: 1,
        };
        let order = in_order(vec![
            (30, file("c")),
            (10, file("a")),
            (20, file("b")),
            (20, cache("mono")),
            (0, cache("never-said")),
        ]);
        let names: Vec<(u64, &Candidate)> = order.iter().map(|(time, it)| (*time, it)).collect();
        assert_eq!(
            names,
            [
                (0, &cache("never-said")),
                (10, &file("a")),
                (20, &cache("mono")),
                (20, &file("b")),
                (30, &file("c")),
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_read_is_open_until_each_of_its_handles_closes_and_its_time_is_kept_while_it_is_there()
    {
        let held = Held::new(urd_env::RealEnv::new(), std::sync::Arc::new(Notify::new()));
        let (a, b) = (Path::new("/f/ab/cd"), Path::new("/f/ab/ef"));
        assert_eq!(held.seen(a), (false, None));
        held.open(a);
        held.open(a);
        held.close(a);
        let (open, used) = held.seen(a);
        assert!(open);
        assert!(used.is_some_and(|used| used > 0));
        held.close(a);
        assert!(!held.seen(a).0);
        held.open(b);
        // Gone from the disk, a closed file's time is forgotten; an open one keeps it.
        held.keep_only(&[]);
        assert_eq!(held.seen(a), (false, None));
        assert!(held.seen(b).0 && held.seen(b).1.is_some());
    }

    #[test]
    fn the_caches_are_the_folders_in_those_of_their_servers_but_those_being_removed() {
        let env = urd_env::RealEnv::new();
        let fs = env.fs();
        let dir = scratch(&env, "measure");
        let cache = dir.join(CACHE_DIR);
        // No folder: nothing.
        assert!(measure(fs, &cache).unwrap().is_empty());
        let server = cache.join("0123");
        write(fs, &server.join("mono").join("objects").join("a"), 10);
        write(fs, &server.join("mono").join("b"), 5);
        write_used(fs, &server.join("mono"), 1_234).unwrap();
        write(fs, &server.join("other").join("c"), 7);
        // Being removed, or no folder: no cache.
        write(
            fs,
            &server.join(format!("{TRASH_PREFIX}00ff")).join("d"),
            100,
        );
        write(fs, &server.join("stray"), 1_000);
        write(fs, &cache.join("stray"), 1_000);
        let mut kept: Vec<(PathBuf, u64, Option<u64>)> = measure(fs, &cache)
            .unwrap()
            .into_iter()
            .map(|kept| (kept.path, kept.bytes, kept.used))
            .collect();
        kept.sort();
        assert_eq!(
            kept,
            [
                (
                    server.join("mono"),
                    10 + 5 + "1234\n".len() as u64,
                    Some(1_234)
                ),
                (server.join("other"), 7, None),
            ]
        );
        // A folder that is a file is not one that is gone: the failure is said.
        assert!(listed(fs, &server.join("stray")).is_err());
        assert!(measure(fs, &cache.join("stray")).is_err());
        remove_tree(fs, &dir).unwrap();
    }

    #[test]
    fn when_a_cache_was_used_is_written_whole_and_read_back_or_is_none() {
        let env = urd_env::RealEnv::new();
        let fs = env.fs();
        let dir = scratch(&env, "used");
        assert_eq!(read_used(fs, &dir), None);
        write_used(fs, &dir, 1_234_567).unwrap();
        assert_eq!(read_used(fs, &dir), Some(1_234_567));
        // A shorter time written over a longer one leaves nothing of it.
        write_used(fs, &dir, 89).unwrap();
        assert_eq!(read_used(fs, &dir), Some(89));
        // What is no time is none.
        let file = fs
            .open(
                &dir.join(USED_FILE),
                &OpenOptions {
                    truncate: true,
                    ..OpenOptions::create()
                },
            )
            .unwrap();
        file.write_all_at(b"soon\n", 0).unwrap();
        drop(file);
        assert_eq!(read_used(fs, &dir), None);
        remove_tree(fs, &dir).unwrap();
    }

    #[tokio::test]
    async fn what_the_redirected_paths_take_is_measured_apart_from_the_caches() {
        let env = urd_env::RealEnv::new();
        let dir = scratch(&env, "redirected");
        assert_eq!(redirected_bytes(&env, &dir).await.unwrap(), 0);
        let redirected = dir.join(REDIRECTIONS_DIR);
        write(
            env.fs(),
            &redirected.join("0123").join("target").join("a"),
            300,
        );
        write(env.fs(), &redirected.join("b"), 20);
        assert_eq!(redirected_bytes(&env, &dir).await.unwrap(), 320);
        assert_eq!(usage(&env, &dir).await.unwrap(), Usage::default());
        remove_tree(env.fs(), &dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_fetch_adds_to_the_files_read_once_a_pass_measured_them_and_wakes_the_next() {
        use futures_util::FutureExt as _;
        let room = Room::new(100, urd_env::RealEnv::new());
        let woken = || room.wrote.notified().now_or_never().is_some();
        assert_eq!(room.files(), None);
        room.fetched(5);
        assert_eq!(
            room.files(),
            None,
            "nothing is counted before a pass measured"
        );
        assert!(woken());
        room.set_files((10, 2));
        assert_eq!(room.files(), Some((10, 2)));
        room.fetched(5);
        room.fetched(7);
        assert_eq!(room.files(), Some((22, 4)));
        assert!(woken());
        assert!(!woken(), "one pass follows the writes before it");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_closed_wakes_a_pass_only_while_the_caches_are_over_the_bound() {
        use futures_util::FutureExt as _;
        let wake = std::sync::Arc::new(Notify::new());
        let held = Held::new(urd_env::RealEnv::new(), std::sync::Arc::clone(&wake));
        let woken = || wake.notified().now_or_never().is_some();
        let file = Path::new("/f/ab/cd");
        held.open(file);
        held.close(file);
        assert!(!woken(), "under the bound, no pass need follow");
        held.over.store(true, std::sync::atomic::Ordering::Relaxed);
        held.open(file);
        held.open(file);
        held.close(file);
        assert!(!woken(), "still open, it can't go");
        held.close(file);
        assert!(woken());
    }

    /// Runs `test` as the one client of a simulation: on a disk and a clock of its own.
    fn simulated<Fut>(test: impl FnOnce(urd_env::sim::SimEnv) -> Fut)
    where
        Fut: Future<Output = io::Result<()>> + 'static,
    {
        let mut sim = urd_env::sim::SimBuilder::new(5).build();
        sim.client("node", test).unwrap();
        sim.run().unwrap();
    }

    /// A cache of `bytes` bytes in all, said to be last used at `used`, in the folder of a
    /// server of the daemon's folder `dir`.
    fn cache_of<F: Fs>(fs: &F, dir: &Path, name: &str, bytes: usize, used: u64) -> PathBuf {
        let path = dir.join(CACHE_DIR).join("0123").join(name);
        fs.create_dir_all(&path).unwrap();
        write_used(fs, &path, used).unwrap();
        write(fs, &path.join("objects"), bytes - format!("{used}\n").len());
        path
    }

    /// A file read of `bytes` bytes, in the daemon's folder `dir`, written now.
    fn file_read<F: Fs>(fs: &F, dir: &Path, name: &str, bytes: usize) -> PathBuf {
        let path = dir.join(FILES_DIR).join("0123").join("ab").join(name);
        write(fs, &path, bytes);
        path
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "one pass after another, each on what the one before left"
    )]
    fn a_pass_evicts_what_was_used_least_lately_while_all_take_more_than_the_bound() {
        simulated(|env| async move {
            let fs = env.fs().clone();
            let dir = PathBuf::from("/node");
            let now = || millis(env.now());
            let there = |path: &Path| fs.metadata(path).is_ok();
            let over = |origins: &Origins<_>| {
                origins
                    .room
                    .held
                    .over
                    .load(std::sync::atomic::Ordering::Relaxed)
            };
            let old = cache_of(&fs, &dir, "old", 100, now() - 60_000);
            let new = cache_of(&fs, &dir, "new", 100, now() - 30_000);

            // At the bound, nothing goes.
            let at = Origins::new(env.clone(), &dir, 200);
            assert!(!pass(&at).await);
            assert!(there(&old) && there(&new));
            let usage = Usage {
                bytes: 200,
                caches: 2,
                files: 0,
            };
            assert_eq!(at.room.usage(), usage);
            assert!(!over(&at));

            // Past it, the one used least lately goes, and only it.
            let past = Origins::new(env.clone(), &dir, 150);
            assert!(!pass(&past).await);
            assert!(!there(&old) && there(&new));
            let usage = Usage {
                bytes: 100,
                caches: 1,
                files: 0,
            };
            assert_eq!(past.room.usage(), usage);
            assert!(!over(&past));
            let server = fs.read_dir(new.parent().unwrap())?;
            assert_eq!(server.len(), 1, "nothing is left of the one evicted");

            // Files read after it: the one fetched long ago goes; the one fetched a moment
            // ago may be being opened, and is passed over, which a pass comes back for.
            let long_ago = file_read(&fs, &dir, "long-ago", 40);
            tokio::time::sleep(Duration::from_secs(10)).await;
            let lately = file_read(&fs, &dir, "lately", 50);
            tokio::time::sleep(PASS_AFTER / 2).await;
            let tight = Origins::new(env.clone(), &dir, 30);
            assert!(
                pass(&tight).await,
                "over the bound, with a file passed over"
            );
            assert!(!there(&new) && !there(&long_ago) && there(&lately));
            let usage = Usage {
                bytes: 50,
                caches: 0,
                files: 1,
            };
            assert_eq!(tight.room.usage(), usage);
            assert_eq!(tight.room.files(), Some((50, 1)));
            assert!(over(&tight));

            // Over the bound with nothing left that may go: no pass need come back.
            let stray = dir.join(FILES_DIR).join("stray");
            write(&fs, &stray, 70);
            tokio::time::sleep(PASS_AFTER * 2).await;
            let stuck = Origins::new(env.clone(), &dir, 10);
            assert!(!pass(&stuck).await);
            assert!(!there(&lately) && there(&stray));
            let usage = Usage {
                bytes: 70,
                caches: 0,
                files: 0,
            };
            assert_eq!(stuck.room.usage(), usage);
            assert!(over(&stuck));

            // A file passed over, then a cache used after it, whose eviction leaves them at
            // the bound: no pass need come back.
            let busy = file_read(&fs, &dir, "busy", 30);
            let later = cache_of(&fs, &dir, "later", 100, now() + 60_000);
            tokio::time::sleep(PASS_AFTER / 2).await;
            let exact = Origins::new(env.clone(), &dir, 100);
            assert!(!pass(&exact).await);
            assert!(there(&busy) && !there(&later));
            let usage = Usage {
                bytes: 100,
                caches: 0,
                files: 1,
            };
            assert_eq!(exact.room.usage(), usage);
            assert!(!over(&exact));

            // Known, and under the bound with the caches, the files read are not measured
            // again: they are as counted.
            let known = Origins::new(env.clone(), &dir, u64::MAX);
            known.room.set_files((5, 1));
            assert!(!pass(&known).await);
            let usage = Usage {
                bytes: 5,
                caches: 0,
                files: 1,
            };
            assert_eq!(known.room.usage(), usage);
            // Files read alone past the bound: those read least lately go, and no more once
            // the rest is within it.
            let first = file_read(&fs, &dir, "first", 40);
            tokio::time::sleep(Duration::from_secs(10)).await;
            let second = file_read(&fs, &dir, "second", 40);
            tokio::time::sleep(PASS_AFTER * 2).await;
            let files = Origins::new(env.clone(), &dir, 150);
            assert!(!pass(&files).await);
            assert!(!there(&busy) && there(&first) && there(&second));
            let usage = Usage {
                bytes: 150,
                caches: 0,
                files: 2,
            };
            assert_eq!(files.room.usage(), usage);
            assert!(!over(&files));
            Ok(())
        });
    }
}
