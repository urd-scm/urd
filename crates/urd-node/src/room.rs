//! The room the caches take on the disk: measured, bounded ([`NodeOptions::with_cache_limit`]),
//! and kept under the bound by evicting caches whole, the one used least lately first.
//!
//! # What is evicted
//!
//! A cache of a repository, whole: its folder, with its store of objects and its records.
//! A store of objects keeps them in segments, each shared by many objects, and an index
//! that names them all: dropping objects one by one would leave segments partly dead and
//! entries naming what is gone. A whole cache goes at once, and leaves nothing behind that
//! names it. What a cache held is fetched again, by the next call that asks for it.
//!
//! # When
//!
//! A pass measures every cache in the folder after each write to a cache, a moment later
//! ([`PASS_AFTER`]), and at the daemon's start. While they take more than the bound, it
//! evicts the cache used least lately, then the next. A cache under a call — a fetch in
//! flight, an answer still being read from it, an opening — is never evicted: it is passed
//! over, and the pass comes back once the call ended. So a cache alone past the bound is
//! evicted after its calls, not under them.
//!
//! The time a cache was last used is kept in memory as calls come, and written in its
//! folder ([`USED_FILE`]) at each pass and at the daemon's stop, so that the order outlives
//! the daemon. A cache whose time is lost, or never written, is the first to go.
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

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use tokio::sync::Notify;
use urd_env::{EntryKind, Env, File as _, Fs, OpenOptions};

use crate::Shared;
use crate::origin::{Origins, Taken};
use crate::place::{CACHE_DIR, remove_tree};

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
    /// The bytes of their files.
    pub bytes: u64,
    /// How many caches there are: one per repository of a server.
    pub caches: usize,
}

/// What the caches in the daemon's folder `dir` take on the disk, measured now: whether a
/// daemon runs or not.
///
/// # Errors
///
/// If the disk fails. A folder without caches takes nothing.
pub async fn usage<E: Env>(env: &E, dir: &Path) -> io::Result<Usage> {
    let (fs, cache) = (env.fs().clone(), dir.join(CACHE_DIR));
    let caches = env.blocking(move || measure(&fs, &cache)).await?;
    Ok(Usage {
        bytes: caches.iter().map(|kept| kept.bytes).sum(),
        caches: caches.len(),
    })
}

/// The bound of a daemon's caches, and what keeps them under it.
pub(crate) struct Room {
    /// The bound, in bytes.
    pub(crate) limit: u64,
    /// Told of each write to a cache: a pass follows.
    pub(crate) wrote: Notify,
    /// Held by each opening of a cache, and by an eviction from the moment it picks its
    /// cache until the folder is out of the way: so no cache is opened in a folder that is
    /// being evicted.
    pub(crate) openings: tokio::sync::Mutex<()>,
    /// What the caches took at the end of the last pass.
    usage: Mutex<Usage>,
}

impl Room {
    /// The room of caches bounded by `limit` bytes.
    pub(crate) fn new(limit: u64) -> Self {
        Self {
            limit,
            wrote: Notify::new(),
            openings: tokio::sync::Mutex::new(()),
            usage: Mutex::default(),
        }
    }

    /// What the caches took at the end of the last pass.
    pub(crate) fn usage(&self) -> Usage {
        *self.usage.lock().unwrap_or_else(PoisonError::into_inner)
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

/// Measures the caches, and evicts the ones used least lately while they take more than
/// the bound; saves when each opened cache was last used. Whether they are still over the
/// bound, with a cache passed over as it was under a call.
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
    let mut caches: Vec<(u64, PathBuf, u64)> = measured
        .into_iter()
        .map(|kept| {
            let time = used.get(&kept.path).copied().max(kept.used).unwrap_or(0);
            (time, kept.path, kept.bytes)
        })
        .collect();
    let mut usage = Usage {
        bytes: caches.iter().map(|(_, _, bytes)| bytes).sum(),
        caches: caches.len(),
    };
    let mut busy = false;
    if usage.bytes > room.limit {
        caches.sort();
        for (time, path, bytes) in &caches {
            if usage.bytes <= room.limit || origins.stopping.is_closed() {
                break;
            }
            match evict(origins, path, *time).await {
                Evicted::Yes => {
                    tracing::info!(cache = %path.display(), bytes, limit = room.limit, "a cache was evicted");
                    usage.bytes -= bytes;
                    usage.caches -= 1;
                }
                Evicted::Busy => busy = true,
                Evicted::Failed => {}
            }
        }
    }
    *room.usage.lock().unwrap_or_else(PoisonError::into_inner) = usage;
    origins.save_used().await;
    busy && usage.bytes > room.limit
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
