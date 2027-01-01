//! The log of a group, in a `redb` file of its own beside the store: `raft/log.redb`.
//!
//! Two tables:
//!
//! ```text
//! entries: index (u64) → entry           the entries not purged, without holes
//! state:   "format"    → 1 (1 byte)      the layout of this file
//!          "node"      → node (u64)      the node this file belongs to, chosen when made
//!          "vote"      → vote            the last vote saved
//!          "committed" → log id          the last entry known committed, saved lazily
//!          "purged"    → log id          the last entry purged
//! ```
//!
//! # The order of durable writes
//!
//! Every write that openraft must find after a crash is a **durable commit** in two phases
//! (the commit synced before the header points to it, and synced again once it does, as
//! in the store itself): a vote, the entries appended, a truncation and a purge. Each
//! returns, or calls back, only once its commit returned: openraft learns that something is
//! durable only once it is.
//!
//! An append first runs the hook of the store above ([`LogStore::set_before_flush`]),
//! which syncs the objects written before: **no entry becomes durable before the objects it
//! may name**. If the hook fails, the append fails and writes nothing.
//!
//! The committed log id is saved held back, with no sync: the next durable commit carries
//! it. A crash may lose it; then the group finds the entries committed again, as openraft
//! allows (see [`RaftLogStorage::save_committed`]).
//!
//! # A failed write
//!
//! A write that fails (any of the above, the hook of an append included) **stops the log in
//! the failing call, before it returns**: the gate of its file shuts, so nothing more is
//! written to it, not even by the close, and [`LogStore::stopped`] says so from then on.
//! The write that failed may or may not be durable, whole or not at all, as a commit of
//! `redb` is; nothing written after it is, so the next opening finds the log as that write
//! left it. The stop is known at once, before openraft learns of the error and stops in its
//! turn: the group's barrier, which asks it, never takes an entry whose write failed for
//! durable.

use std::fmt;
use std::future::Future;
use std::io;
use std::ops::{Bound, RangeBounds};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use openraft::OptionalSend;
use openraft::storage::{IOFlushed, LogState, RaftLogReader, RaftLogStorage};
use redb::{
    Database, Durability, ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction,
};
use urd_env::{Env, Fs, OpenOptions};
use urd_meta::{FileStorage, Gate};

use crate::codec;
use crate::types::{Entry, GroupTypes, LogId, Vote};

/// The name of the log's file in the group's directory.
pub(crate) const LOG_FILE: &str = "log.redb";
/// The name under which a new log is made, before it is renamed into place.
const NEW_LOG_FILE: &str = "log.redb.new";

const ENTRIES: TableDefinition<u64, &[u8]> = TableDefinition::new("entries");
const STATE: TableDefinition<&str, &[u8]> = TableDefinition::new("state");

const FORMAT_KEY: &str = "format";
const NODE_KEY: &str = "node";
const VOTE_KEY: &str = "vote";
const COMMITTED_KEY: &str = "committed";
const PURGED_KEY: &str = "purged";

/// The layout of the file.
const FORMAT: u8 = 1;

/// The bytes of the file `redb` keeps in memory: the entries are read back soon after they
/// are written, to be applied.
const CACHE_BYTES: usize = 8 << 20;

/// What runs before the entries of an append become durable: the sync of the objects they
/// may name. An error fails the append.
pub type BeforeFlush =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = io::Result<()>> + Send>> + Send + Sync>;

/// The log of a group: openraft's [`RaftLogStorage`], and its reader. Cheap to clone:
/// clones share one file.
pub struct LogStore<E: Env> {
    inner: Arc<Inner<E>>,
}

impl<E: Env> Clone for LogStore<E> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<E: Env> fmt::Debug for LogStore<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogStore")
            .field("dir", &self.inner.dir)
            .field("node", &self.inner.node)
            .finish_non_exhaustive()
    }
}

struct Inner<E: Env> {
    // Fields drop in order: the gate shuts before the database drops, so that a store
    // dropped without its close touches no file.
    shut: ShutOnDrop,
    env: E,
    dir: PathBuf,
    node: u64,
    /// `None` once closed.
    db: Mutex<Option<Arc<Database>>>,
    before_flush: Mutex<Option<BeforeFlush>>,
}

struct ShutOnDrop(Gate);

impl Drop for ShutOnDrop {
    fn drop(&mut self) {
        self.0.shut();
    }
}

impl<E: Env> LogStore<E> {
    /// Makes the log of a group in `dir`, as the node `node`, if `dir` has none, and says
    /// whether it did; makes `dir` too if it is missing.
    ///
    /// Durable, and whole or not at all: the log is made under another name, synced with
    /// its first commit, then renamed into place, and `dir` synced. A crash before the
    /// rename is durable leaves no log, and the next call removes what it left and starts
    /// again.
    ///
    /// # Errors
    ///
    /// If the disk fails.
    pub fn make_if_missing(fs: &E::Fs, dir: &Path, node: u64) -> io::Result<bool> {
        if exists(fs, &dir.join(LOG_FILE))? {
            return Ok(false);
        }
        fs.create_dir_all(dir)?;
        if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs.sync_dir(parent)?;
        }
        let fresh = dir.join(NEW_LOG_FILE);
        // What a crash left of an earlier attempt.
        match fs.remove_file(&fresh) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let file = fs.open(&fresh, &OpenOptions::create_new())?;
        let db = redb::Builder::new()
            .set_cache_size(CACHE_BYTES)
            .create_with_backend(FileStorage::new(file, Gate::default()))
            .map_err(io)?;
        let write = begin_write(&db)?;
        {
            let _entries = write.open_table(ENTRIES).map_err(io)?;
            let mut state = write.open_table(STATE).map_err(io)?;
            state.insert(FORMAT_KEY, &[FORMAT][..]).map_err(io)?;
            state
                .insert(NODE_KEY, &node.to_le_bytes()[..])
                .map_err(io)?;
        }
        write.commit().map_err(io)?;
        // The clean close of `redb`: its file synced again, and marked clean.
        drop(db);
        fs.rename(&fresh, &dir.join(LOG_FILE))?;
        fs.sync_dir(dir)?;
        Ok(true)
    }

    /// Whether `dir` holds the log of a group.
    ///
    /// # Errors
    ///
    /// If the disk fails.
    pub fn exists_in(fs: &E::Fs, dir: &Path) -> io::Result<bool> {
        exists(fs, &dir.join(LOG_FILE))
    }

    /// Opens the log in `dir`, which [`LogStore::make_if_missing`] made.
    ///
    /// # Errors
    ///
    /// If the disk fails, or the file is not a log of this layout.
    pub async fn open(env: E, dir: &Path) -> io::Result<Self> {
        let gate = Gate::default();
        let (fs, path, storage_gate) = (env.fs().clone(), dir.join(LOG_FILE), gate.clone());
        let (db, node) = env
            .blocking(move || {
                let file = fs.open(&path, &OpenOptions::read_write())?;
                let db = redb::Builder::new()
                    .set_cache_size(CACHE_BYTES)
                    .create_with_backend(FileStorage::new(file, storage_gate))
                    .map_err(io)?;
                let node = check_format(&db)?;
                Ok::<_, io::Error>((db, node))
            })
            .await?;
        Ok(Self {
            inner: Arc::new(Inner {
                shut: ShutOnDrop(gate),
                env,
                dir: dir.to_path_buf(),
                node,
                db: Mutex::new(Some(Arc::new(db))),
                before_flush: Mutex::new(None),
            }),
        })
    }

    /// The node this log belongs to.
    pub fn node(&self) -> u64 {
        self.inner.node
    }

    /// Sets what runs before each append becomes durable, or takes it away.
    pub fn set_before_flush(&self, hook: Option<BeforeFlush>) {
        *lock(&self.inner.before_flush) = hook;
    }

    /// Closes the file cleanly: once it returns, nothing more is written. Call it once
    /// openraft stopped.
    pub async fn close(&self) {
        self.set_before_flush(None);
        let taken = lock(&self.inner.db).take();
        if let Some(db) = taken {
            // The clean close of `redb`, which writes and syncs, in blocking work.
            self.inner.env.blocking(move || drop(db)).await;
        }
    }

    /// Stops every later write, touching nothing: what was not durable never becomes so.
    pub fn abandon(&self) {
        self.inner.shut.0.shut();
    }

    /// Whether the log stopped: abandoned, or a write failed, which stops it in the failing
    /// call, before it returns (see [A failed write](crate#a-failed-write)). It then writes
    /// nothing more until it is opened again. Reads memory only.
    pub fn stopped(&self) -> bool {
        self.inner.shut.0.is_shut()
    }

    /// Stops the log if `written`, what a write answered, is an error: in the failing call,
    /// before it returns.
    fn stop_if_failed<T>(&self, written: io::Result<T>) -> io::Result<T> {
        if written.is_err() {
            self.abandon();
        }
        written
    }

    fn db(&self) -> io::Result<Arc<Database>> {
        lock(&self.inner.db)
            .clone()
            .ok_or_else(|| io::Error::other("the log is closed"))
    }

    /// Runs `work` on the database, in blocking work. The future borrows nothing.
    fn with_db<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Database) -> io::Result<T> + Send + 'static,
    ) -> impl Future<Output = io::Result<T>> + Send + 'static {
        let (db, env) = (self.db(), self.inner.env.clone());
        async move {
            let db = db?;
            env.blocking(move || work(&db)).await
        }
    }

    /// Runs the write `work` on the database, as [`LogStore::with_db`] runs work, and stops
    /// the log if it fails. The future borrows nothing.
    fn write_db<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Database) -> io::Result<T> + Send + 'static,
    ) -> impl Future<Output = io::Result<T>> + Send + 'static {
        let (written, log) = (self.with_db(work), self.clone());
        async move { log.stop_if_failed(written.await) }
    }

    /// One value of the table `state`.
    fn state_value(
        &self,
        key: &'static str,
    ) -> impl Future<Output = io::Result<Option<Vec<u8>>>> + Send + 'static {
        self.with_db(move |db| {
            let read = db.begin_read().map_err(io)?;
            let state = read.open_table(STATE).map_err(io)?;
            Ok(state
                .get(key)
                .map_err(io)?
                .map(|value| value.value().to_vec()))
        })
    }
}

impl<E: Env> RaftLogReader<GroupTypes> for LogStore<E> {
    /// The entries of `range` that the log holds, in order, read in one read transaction.
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + fmt::Debug + OptionalSend>(
        &mut self,
        range: RB,
    ) -> io::Result<Vec<Entry>> {
        let bounds = (range.start_bound().cloned(), range.end_bound().cloned());
        self.with_db(move |db| read_entries(db, bounds)).await
    }

    async fn read_vote(&mut self) -> io::Result<Option<Vote>> {
        let stored = self.state_value(VOTE_KEY).await?;
        stored.as_deref().map(codec::decode_vote).transpose()
    }
}

impl<E: Env> RaftLogStorage<GroupTypes> for LogStore<E> {
    type LogReader = Self;

    /// The last entry purged and the last entry held, or the last purged if none is.
    async fn get_log_state(&mut self) -> io::Result<LogState<GroupTypes>> {
        self.with_db(|db| {
            let read = db.begin_read().map_err(io)?;
            let purged = read_log_id(&read.open_table(STATE).map_err(io)?, PURGED_KEY)?;
            let entries = read.open_table(ENTRIES).map_err(io)?;
            let last = match entries.last().map_err(io)? {
                Some((_, stored)) => Some(codec::decode_entry(stored.value())?.log_id),
                None => purged,
            };
            Ok(LogState {
                last_purged_log_id: purged,
                last_log_id: last,
            })
        })
        .await
    }

    fn get_log_reader(&mut self) -> impl Future<Output = Self::LogReader> + Send {
        std::future::ready(self.clone())
    }

    /// Saves `vote` in a durable commit, and returns once it is durable.
    async fn save_vote(&mut self, vote: &Vote) -> io::Result<()> {
        let bytes = codec::encode_vote(vote);
        self.write_db(move |db| {
            let write = begin_write(db)?;
            put_state(&write, VOTE_KEY, &bytes)?;
            write.commit().map_err(io)
        })
        .await
    }

    /// Saves `committed` held back: the next durable commit carries it.
    async fn save_committed(&mut self, committed: Option<LogId>) -> io::Result<()> {
        self.write_db(move |db| {
            let mut write = db.begin_write().map_err(io)?;
            write.set_durability(Durability::None).map_err(io)?;
            match committed {
                Some(id) => put_state(&write, COMMITTED_KEY, &codec::encode_log_id(&id))?,
                None => drop(write.open_table(STATE).map_err(io)?.remove(COMMITTED_KEY)),
            }
            write.commit().map_err(io)
        })
        .await
    }

    async fn read_committed(&mut self) -> io::Result<Option<LogId>> {
        let stored = self.state_value(COMMITTED_KEY).await?;
        stored.as_deref().map(codec::decode_log_id).transpose()
    }

    /// Syncs the objects (the hook), then writes `entries` in one durable commit; returns,
    /// and calls `callback`, once that commit returned. An entry is readable once durable.
    /// If the hook or the commit fails, the log stops first.
    async fn append<I>(&mut self, entries: I, callback: IOFlushed<GroupTypes>) -> io::Result<()>
    where
        I: IntoIterator<Item = Entry> + OptionalSend,
        I::IntoIter: OptionalSend,
    {
        let encoded: Vec<(u64, Vec<u8>)> = entries
            .into_iter()
            .map(|entry| (entry.log_id.index, codec::encode_entry(&entry)))
            .collect();
        let hook = lock(&self.inner.before_flush).clone();
        let flushed = match hook {
            Some(hook) => hook().await,
            None => Ok(()),
        };
        let written = match flushed {
            Ok(()) => self.with_db(move |db| write_entries(db, &encoded)).await,
            Err(error) => Err(error),
        };
        // Stopped before openraft hears of the failure.
        match self.stop_if_failed(written) {
            Ok(()) => {
                callback.io_completed(Ok(()));
                Ok(())
            }
            Err(error) => {
                callback.io_completed(Err(io::Error::new(error.kind(), error.to_string())));
                Err(error)
            }
        }
    }

    /// Removes the entries after `last`, in one durable commit.
    async fn truncate_after(&mut self, last: Option<LogId>) -> io::Result<()> {
        let from = last.map_or(0, |id| id.index + 1);
        self.write_db(move |db| {
            let write = begin_write(db)?;
            write
                .open_table(ENTRIES)
                .map_err(io)?
                .retain_in(from.., |_, _| false)
                .map_err(io)?;
            write.commit().map_err(io)
        })
        .await
    }

    /// Removes the entries up to `upto`, and records it as the last purged, in one durable
    /// commit: no hole is left, as the entries go from the start.
    async fn purge(&mut self, upto: LogId) -> io::Result<()> {
        self.write_db(move |db| {
            let write = begin_write(db)?;
            write
                .open_table(ENTRIES)
                .map_err(io)?
                .retain_in(..=upto.index, |_, _| false)
                .map_err(io)?;
            put_state(&write, PURGED_KEY, &codec::encode_log_id(&upto))?;
            write.commit().map_err(io)
        })
        .await
    }
}

/// Writes `entries` in one durable commit, replacing any entry at the same index.
fn write_entries(db: &Database, entries: &[(u64, Vec<u8>)]) -> io::Result<()> {
    let write = begin_write(db)?;
    {
        let mut table = write.open_table(ENTRIES).map_err(io)?;
        for (index, bytes) in entries {
            table.insert(*index, bytes.as_slice()).map_err(io)?;
        }
    }
    write.commit().map_err(io)
}

fn read_entries(db: &Database, bounds: (Bound<u64>, Bound<u64>)) -> io::Result<Vec<Entry>> {
    let read = db.begin_read().map_err(io)?;
    let table = read.open_table(ENTRIES).map_err(io)?;
    let mut entries = Vec::new();
    for item in table.range(bounds).map_err(io)? {
        let (_, stored) = item.map_err(io)?;
        entries.push(codec::decode_entry(stored.value())?);
    }
    Ok(entries)
}

fn put_state(write: &WriteTransaction, key: &str, value: &[u8]) -> io::Result<()> {
    write
        .open_table(STATE)
        .map_err(io)?
        .insert(key, value)
        .map_err(io)?;
    Ok(())
}

fn read_log_id(
    state: &impl ReadableTable<&'static str, &'static [u8]>,
    key: &str,
) -> io::Result<Option<LogId>> {
    let stored = state.get(key).map_err(io)?;
    stored
        .map(|value| codec::decode_log_id(value.value()))
        .transpose()
}

/// Checks the layout, and returns the node.
fn check_format(db: &Database) -> io::Result<u64> {
    let read = db.begin_read().map_err(io)?;
    let state = read.open_table(STATE).map_err(io)?;
    let format = state.get(FORMAT_KEY).map_err(io)?;
    if format.as_ref().map(redb::AccessGuard::value) != Some(&[FORMAT][..]) {
        return Err(codec::corrupt("the log is of another layout"));
    }
    let node = state
        .get(NODE_KEY)
        .map_err(io)?
        .ok_or_else(|| codec::corrupt("the log names no node"))?;
    let bytes: [u8; 8] = node
        .value()
        .try_into()
        .map_err(|_| codec::corrupt("the node of the log"))?;
    Ok(u64::from_le_bytes(bytes))
}

/// A write transaction that commits in two phases, with immediate durability: the commit is
/// synced before the header points to it, and again once it does, so that no checksum
/// decides whether a commit is whole.
fn begin_write(db: &Database) -> io::Result<WriteTransaction> {
    let mut write = db.begin_write().map_err(io)?;
    write.set_two_phase_commit(true);
    Ok(write)
}

fn exists<F: Fs>(fs: &F, path: &Path) -> io::Result<bool> {
    match fs.metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(crate) fn io(error: impl Into<redb::Error>) -> io::Error {
    match error.into() {
        redb::Error::Io(error) => error,
        error => io::Error::other(error),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
