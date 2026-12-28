//! The core's own overlay: changed files in a folder, the state in a metadata store.

use std::collections::BTreeMap;
use std::future::{self, Future};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use urd_env::{Env, FileOf, Fs, OpenOptions};
use urd_meta::{
    KeyRange, Limits, LocalMeta, LocalOptions, MemMeta, MetaBackend, MetaError, Txn, Write,
};
use urd_types::Hash;
use urd_types::id::{ContentId, TreeId};
use urd_types::path::{Name, RepoPath};

use crate::error::VfsError;
use crate::journal::{JournalEntry, JournalKind};
use crate::log::{self, LOG_KEY, Log};
use crate::overlay::{
    Durability, NodeRecord, NodeWhat, Overlay, PinRecord, Snapshot, StateOp, WorkspaceRecord,
};

/// A metadata store that can make every transaction answered so far durable.
pub trait StateStore: MetaBackend {
    /// Returns once every transaction answered before it is durable.
    ///
    /// # Errors
    ///
    /// If the store fails.
    fn barrier(&self) -> impl Future<Output = Result<(), MetaError>> + Send;
}

impl StateStore for MemMeta {
    /// Nothing is durable in memory: at once.
    fn barrier(&self) -> impl Future<Output = Result<(), MetaError>> + Send {
        future::ready(Ok(()))
    }
}

impl<E: Env> StateStore for LocalMeta<E> {
    fn barrier(&self) -> impl Future<Output = Result<(), MetaError>> + Send {
        LocalMeta::barrier(self)
    }
}

/// The folder of the changed files, in the folder of an overlay.
pub const FILES_DIR: &str = "files";
/// The folder of the metadata store, in the folder of an overlay opened by
/// [`StoreOverlay::open_local`].
pub const STATE_DIR: &str = "state";

/// The core's own overlay: each changed file in a file of a folder, named by its inode
/// number, and the state in a metadata store, which the overlay alone uses.
///
/// [`StoreOverlay::open_local`] opens the store on disk with deferred durability: a group
/// is applied at once, and a sync makes all groups durable in one commit. Before that commit
/// it syncs the folder of the files if a file was made since the last sync, so that a
/// durable record never names a file whose name a crash can take; after it, it removes the
/// files whose removal was asked before it began.
///
/// [`StoreOverlay::logged`] keeps besides a log of the state, in the two files
/// [`LOG_FILES`](crate::LOG_FILES) of its folder: each group is written to the operating
/// system before the call that made it answers, so that a crash of the daemon leaves it
/// whole, and the store holds with each group the number of its record. Any opening replays
/// into the store the records that follow the last group it holds, as long as they follow
/// each other; a sync switches to the other file, whose records the store then holds.
pub struct StoreOverlay<E: Env, M> {
    env: E,
    /// The folder of the overlay.
    dir: PathBuf,
    files: PathBuf,
    meta: M,
    limits: Limits,
    pending: Mutex<Pending>,
    /// The log, once turned on.
    log: Option<Log<E>>,
    /// Whether the records of a log left in the folder were replayed into the store.
    recovered: AtomicBool,
}

#[derive(Debug, Default)]
struct Pending {
    /// Whether a file was made since the last sync began.
    made: bool,
    /// The files to remove once the groups before are durable.
    removals: Vec<u64>,
}

impl<E: Env> StoreOverlay<E, LocalMeta<E>> {
    /// Opens the overlay in the folder `dir`, made if missing: its files in `files/`, its
    /// store in `state/`, which defers durability to the overlay's syncs.
    ///
    /// # Errors
    ///
    /// If the disk fails, or the store can't be opened.
    pub async fn open_local(env: E, dir: &Path) -> Result<Self, VfsError> {
        let state = dir.join(STATE_DIR);
        let (fs, at) = (env.fs().clone(), state.clone());
        env.blocking(move || create_dir_durable(&fs, &at)).await?;
        let options = LocalOptions {
            defer: true,
            ..LocalOptions::default()
        };
        let meta = LocalMeta::open(env.clone(), &state, options)
            .await
            .map_err(|error| VfsError::Io(io::Error::other(error.to_string())))?;
        Self::new(env, dir, meta).await
    }

    /// Closes the store, which makes what it held back durable: the groups handed on
    /// included, which the store may not have taken yet.
    ///
    /// # Errors
    ///
    /// If the store fails.
    pub async fn close(&self) -> io::Result<()> {
        // A close refuses the transactions the store's task has not taken yet: a barrier
        // waits for them first. A barrier that fails poisons the store, and the close says
        // so if that lost transactions.
        let _ = self.meta.barrier().await;
        self.meta.close().await.map_err(meta_error)
    }
}

impl<E: Env, M: StateStore> StoreOverlay<E, M> {
    /// The overlay in the folder `dir`, made if missing, with its state in `meta`, which no
    /// one else writes.
    ///
    /// # Errors
    ///
    /// If the disk fails.
    pub async fn new(env: E, dir: &Path, meta: M) -> Result<Self, VfsError> {
        let files = dir.join(FILES_DIR);
        let (fs, at) = (env.fs().clone(), files.clone());
        env.blocking(move || create_dir_durable(&fs, &at)).await?;
        Ok(Self {
            env,
            dir: dir.to_path_buf(),
            files,
            meta,
            limits: Limits::default(),
            pending: Mutex::new(Pending::default()),
            log: None,
            recovered: AtomicBool::new(false),
        })
    }

    /// The overlay, keeping from now on a log of its state in its folder: each group of
    /// changes is written to the operating system before the call that made it answers, so
    /// that a crash of the daemon loses none, and the next opening replays it. For a mount
    /// whose kernel outlives the daemon, as an NFS client does.
    ///
    /// # Errors
    ///
    /// If the disk or the store fails.
    pub async fn logged(mut self) -> Result<Self, VfsError> {
        if self.log.is_some() {
            return Ok(self);
        }
        let seq = self.recover().await?;
        self.recovered.store(true, Ordering::SeqCst);
        self.log = Some(Log::open(self.env.clone(), &self.dir, seq).await?);
        Ok(self)
    }

    /// Replays into the store the records of a log left in the folder that follow the last
    /// group it holds, and makes them durable: gives the number of the last record it then
    /// holds.
    async fn recover(&self) -> Result<u64, VfsError> {
        let (fs, dir) = (self.env.fs().clone(), self.dir.clone());
        let records = self.env.blocking(move || log::read_all(&fs, &dir)).await?;
        let held = self
            .meta
            .get(LOG_KEY)
            .await
            .map_err(|error| VfsError::Io(meta_error(error)))?
            .value
            .map(|entry| decode_log_seq(&entry.value))
            .transpose()
            .map_err(VfsError::Corrupt)?
            .unwrap_or(0);
        let mut seq = held;
        for (number, payload) in records.range(held.saturating_add(1)..) {
            if *number != seq + 1 {
                break;
            }
            // The group holds the number of its record, which the store keeps with it.
            let writes = log::decode_writes(payload).map_err(VfsError::Corrupt)?;
            self.submit(writes)?;
            seq = *number;
        }
        // Records past a gap, of a run a crash cut: the next records must not take their
        // numbers, which a later opening would replay after them.
        let found = records.keys().next_back().copied().unwrap_or(0);
        if found > seq {
            seq = found;
            self.submit(vec![log_seq_write(seq)])?;
        }
        if seq != held {
            self.meta
                .barrier()
                .await
                .map_err(|error| VfsError::Io(meta_error(error)))?;
        }
        Ok(seq)
    }

    /// The store of the state.
    pub fn meta(&self) -> &M {
        &self.meta
    }

    fn path(&self, ino: u64) -> PathBuf {
        self.files.join(ino.to_string())
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Submits `writes` as transactions of at most the store's limits, in order.
    fn submit(&self, writes: Vec<Write>) -> io::Result<()> {
        // Room for the transaction's own count of bytes.
        let max_bytes = self.limits.max_txn_bytes / 2;
        let mut chunk = Vec::new();
        let mut bytes = 0;
        for write in writes {
            let size = write_size(&write);
            if !chunk.is_empty() && (chunk.len() >= self.limits.max_ops || bytes + size > max_bytes)
            {
                self.submit_one(std::mem::take(&mut chunk))?;
                bytes = 0;
            }
            bytes += size;
            chunk.push(write);
        }
        if !chunk.is_empty() {
            self.submit_one(chunk)?;
        }
        Ok(())
    }

    fn submit_one(&self, writes: Vec<Write>) -> io::Result<()> {
        let txn = Txn::new(Vec::new(), writes);
        txn.validate(&self.limits)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
        // Submitted when called: dropping the future doesn't withdraw it. An error of the
        // store poisons it, and the next sync reports it.
        drop(self.meta.txn(txn));
        Ok(())
    }
}

fn write_size(write: &Write) -> usize {
    match write {
        Write::Put(key, value) => key.len() + value.len(),
        Write::Delete(key) => key.len(),
        Write::Append { prefix, value } => prefix.len() + value.len(),
    }
}

/// Makes the directory `path` and its missing parents, and makes their entries durable:
/// those of the directories made, and those of `path` and of its parent, which a process
/// that stopped before may have made without syncing them.
fn create_dir_durable<F: Fs>(fs: &F, path: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut at = Some(path);
    while let Some(dir) = at {
        match fs.metadata(dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => missing.push(dir),
            _ => break,
        }
        at = dir.parent();
    }
    fs.create_dir_all(path)?;
    let mut synced = Vec::new();
    for dir in missing.into_iter().chain(Some(path)).chain(path.parent()) {
        let Some(up) = dir.parent() else { continue };
        let up = if up.as_os_str().is_empty() {
            Path::new(".")
        } else {
            up
        };
        if !synced.contains(&up) {
            fs.sync_dir(up)?;
            synced.push(up);
        }
    }
    Ok(())
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "used as a function of `map_err`"
)]
fn meta_error(error: MetaError) -> io::Error {
    io::Error::other(error.to_string())
}

impl<E: Env, M: StateStore> Overlay for StoreOverlay<E, M> {
    type File = FileOf<E>;

    async fn load(&self) -> Result<Snapshot, VfsError> {
        if !self.recovered.swap(true, Ordering::SeqCst)
            && let Err(error) = self.recover().await
        {
            self.recovered.store(false, Ordering::SeqCst);
            return Err(error);
        }
        let mut snapshot = Snapshot::default();
        let mut range = KeyRange::all();
        loop {
            let page = self
                .meta
                .scan(range.clone(), 4096)
                .await
                .map_err(|error| VfsError::Io(meta_error(error)))?;
            let Some((last, _)) = page.value.last() else {
                break;
            };
            range = range.after(last);
            for (key, entry) in &page.value {
                decode_record(&mut snapshot, key, &entry.value).map_err(VfsError::Corrupt)?;
            }
        }
        Ok(snapshot)
    }

    fn apply(&self, ops: Vec<StateOp>) -> io::Result<()> {
        // A key written twice in a group keeps its first place and its last value.
        let mut writes: Vec<Write> = Vec::with_capacity(ops.len());
        let mut places: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
        for op in &ops {
            let write = encode_op(op);
            let key = match &write {
                Write::Put(key, _) | Write::Delete(key) => key.clone(),
                Write::Append { prefix, .. } => prefix.clone(),
            };
            if let Some(&place) = places.get(&key) {
                writes[place] = write;
            } else {
                places.insert(key, writes.len());
                writes.push(write);
            }
        }
        match &self.log {
            None => self.submit(writes),
            // The group with the number of its record, which the store keeps with it.
            Some(log) => log.append(
                |seq| {
                    let mut writes = writes;
                    writes.push(log_seq_write(seq));
                    writes
                },
                |writes| self.submit(writes),
            ),
        }
    }

    async fn persist(&self, level: Durability) -> io::Result<()> {
        let Some(log) = &self.log else {
            return self.sync().await;
        };
        if level == Durability::Process {
            // Each group was written to the operating system as it was handed on.
            return Ok(());
        }
        if std::mem::take(&mut self.pending().made) {
            let (fs, dir) = (self.env.fs().clone(), self.files.clone());
            if let Err(error) = self.env.blocking(move || fs.sync_dir(&dir)).await {
                self.pending().made = true;
                return Err(error);
            }
        }
        log.sync().await
    }

    async fn sync(&self) -> io::Result<()> {
        // The groups handed on from now go to the other file of the log, if it may be
        // written over; once the barrier holds, the one left holds only groups the store
        // holds.
        if let Some(log) = &self.log {
            log.switch();
        }
        let (made, removals) = {
            let mut pending = self.pending();
            (
                std::mem::take(&mut pending.made),
                std::mem::take(&mut pending.removals),
            )
        };
        let synced = async {
            if made {
                let (fs, dir) = (self.env.fs().clone(), self.files.clone());
                self.env.blocking(move || fs.sync_dir(&dir)).await?;
            }
            self.meta.barrier().await.map_err(meta_error)
        }
        .await;
        if let Err(error) = synced {
            let mut pending = self.pending();
            pending.made |= made;
            pending.removals.extend(removals);
            return Err(error);
        }
        if let Some(log) = &self.log {
            log.settled();
        }
        if !removals.is_empty() {
            let fs = self.env.fs().clone();
            let paths: Vec<PathBuf> = removals.iter().map(|&ino| self.path(ino)).collect();
            self.env
                .blocking(move || {
                    for path in paths {
                        match fs.remove_file(&path) {
                            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                                return Err(error);
                            }
                            _ => {}
                        }
                    }
                    Ok(())
                })
                .await?;
        }
        Ok(())
    }

    fn create_file(&self, ino: u64) -> io::Result<Self::File> {
        let options = OpenOptions {
            truncate: true,
            ..OpenOptions::create()
        };
        let file = self.env.fs().open(&self.path(ino), &options)?;
        self.pending().made = true;
        Ok(file)
    }

    fn copy_file(&self, ino: u64, from: &Path) -> io::Result<Self::File> {
        let path = self.path(ino);
        self.pending().made = true;
        self.env.fs().copy_file(from, &path)?;
        self.env.fs().open(&path, &OpenOptions::read_write())
    }

    fn open_file(&self, ino: u64) -> io::Result<Self::File> {
        self.env
            .fs()
            .open(&self.path(ino), &OpenOptions::read_write())
    }

    fn remove_file(&self, ino: u64) -> io::Result<()> {
        self.pending().removals.push(ino);
        Ok(())
    }

    fn files(&self) -> io::Result<Vec<u64>> {
        let entries = self.env.fs().read_dir(&self.files)?;
        Ok(entries
            .iter()
            .filter_map(|entry| entry.name.to_str()?.parse().ok())
            .collect())
    }

    fn file_path(&self, ino: u64) -> Option<PathBuf> {
        Some(self.path(ino))
    }
}

// ----- the encoding of the records -----
//
// Keys: `w` the workspace, `h` the high mark, `n<ino>` a node, `d<dir><name>` a delta,
// `b<dir>` a block, `p<dir><name>` a pin, `j<seq>` a journal entry, `r<run>` a run, `l`
// the number of the last record of the log whose group the store holds (only once a log
// was kept); numbers as 8 big-endian bytes. Values start with the version of their format,
// 1.

const VERSION: u8 = 1;

/// The write that keeps the number of the record of the log of a group, in the group.
fn log_seq_write(seq: u64) -> Write {
    let mut value = vec![VERSION];
    value.extend_from_slice(&seq.to_be_bytes());
    Write::Put(LOG_KEY.to_vec(), value)
}

fn decode_log_seq(value: &[u8]) -> Result<u64, String> {
    let mut reader = Reader::new(value, "the number of the log")?;
    let seq = reader.u64()?;
    reader.end()?;
    Ok(seq)
}

fn key(tag: u8, number: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(9);
    key.push(tag);
    key.extend_from_slice(&number.to_be_bytes());
    key
}

fn named_key(tag: u8, dir: u64, name: &Name) -> Vec<u8> {
    let mut key = key(tag, dir);
    key.extend_from_slice(name.as_str().as_bytes());
    key
}

fn delta_key(dir: u64, name: &Name) -> Vec<u8> {
    named_key(b'd', dir, name)
}

fn encode_op(op: &StateOp) -> Write {
    match op {
        StateOp::Workspace(record) => {
            let mut value = vec![VERSION];
            value.extend_from_slice(record.base.hash().as_bytes());
            put_time(&mut value, record.created);
            Write::Put(b"w".to_vec(), value)
        }
        StateOp::Node(ino, record) => Write::Put(key(b'n', *ino), encode_node(record)),
        StateOp::RemoveNode(ino) => Write::Delete(key(b'n', *ino)),
        StateOp::Delta { dir, name, ino } => {
            let mut value = vec![VERSION];
            if let Some(ino) = ino {
                value.extend_from_slice(&ino.to_be_bytes());
            }
            Write::Put(delta_key(*dir, name), value)
        }
        StateOp::RemoveDelta { dir, name } => Write::Delete(delta_key(*dir, name)),
        StateOp::Block { dir, first, tree } => {
            let mut value = vec![VERSION];
            value.extend_from_slice(&first.to_be_bytes());
            if let Some(tree) = tree {
                value.extend_from_slice(tree.hash().as_bytes());
            }
            Write::Put(key(b'b', *dir), value)
        }
        StateOp::RemoveBlock(dir) => Write::Delete(key(b'b', *dir)),
        StateOp::Pin { dir, name, pin } => {
            let mut value = vec![VERSION];
            let flags = u8::from(pin.ino.is_some()) | (u8::from(pin.below.is_some()) << 1);
            value.push(flags);
            if let Some(ino) = pin.ino {
                value.extend_from_slice(&ino.to_be_bytes());
            }
            put_time(&mut value, pin.time);
            if let Some(below) = pin.below {
                put_time(&mut value, below);
            }
            Write::Put(named_key(b'p', *dir, name), value)
        }
        StateOp::RemovePin { dir, name } => Write::Delete(named_key(b'p', *dir, name)),
        StateOp::Journal(entry) => Write::Put(key(b'j', entry.seq), encode_entry(entry)),
        StateOp::RemoveJournal(seq) => Write::Delete(key(b'j', *seq)),
        StateOp::Run { run, start } => {
            let mut value = vec![VERSION];
            value.extend_from_slice(&start.to_be_bytes());
            Write::Put(key(b'r', *run), value)
        }
        StateOp::HighWater(mark) => {
            let mut value = vec![VERSION];
            value.extend_from_slice(&mark.to_be_bytes());
            Write::Put(b"h".to_vec(), value)
        }
    }
}

fn encode_node(record: &NodeRecord) -> Vec<u8> {
    let mut value = vec![VERSION];
    match &record.what {
        NodeWhat::BaseFile { content, size } => {
            value.push(0);
            value.extend_from_slice(content.hash().as_bytes());
            value.extend_from_slice(&size.to_be_bytes());
        }
        NodeWhat::File { file } => {
            value.push(1);
            if let Some(file) = file {
                value.extend_from_slice(&file.to_be_bytes());
            }
        }
        NodeWhat::BaseSymlink { content, size } => {
            value.push(4);
            value.extend_from_slice(content.hash().as_bytes());
            value.extend_from_slice(&size.to_be_bytes());
        }
        NodeWhat::Symlink { target } => {
            value.push(2);
            put_bytes(&mut value, target);
        }
        NodeWhat::Dir {
            original,
            stamp: None,
        } => {
            value.push(3);
            if let Some(tree) = original {
                value.extend_from_slice(tree.hash().as_bytes());
            }
        }
        NodeWhat::Dir {
            original,
            stamp: Some(stamp),
        } => {
            value.push(5);
            value.push(u8::from(original.is_some()));
            if let Some(tree) = original {
                value.extend_from_slice(tree.hash().as_bytes());
            }
            put_time(&mut value, *stamp);
        }
    }
    value.extend_from_slice(&record.perm.to_be_bytes());
    put_time(&mut value, record.mtime);
    put_time(&mut value, record.ctime);
    value
}

fn encode_entry(entry: &JournalEntry) -> Vec<u8> {
    let mut value = vec![VERSION];
    match &entry.kind {
        JournalKind::Created => value.push(0),
        JournalKind::Removed => value.push(1),
        JournalKind::Modified => value.push(2),
        JournalKind::Renamed { from } => {
            value.push(3);
            put_bytes(&mut value, from.as_str().as_bytes());
        }
        JournalKind::Notified => value.push(4),
    }
    put_bytes(&mut value, entry.path.as_str().as_bytes());
    value
}

fn put_bytes(value: &mut Vec<u8>, bytes: &[u8]) {
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    value.extend_from_slice(&len.to_be_bytes());
    value.extend_from_slice(bytes);
}

/// A time as seconds and nanoseconds from the epoch, the seconds signed.
fn put_time(value: &mut Vec<u8>, time: SystemTime) {
    let (secs, nanos) = split_time(time);
    value.extend_from_slice(&secs.to_be_bytes());
    value.extend_from_slice(&nanos.to_be_bytes());
}

/// A time as whole seconds from the epoch, rounded down, and the nanoseconds after them.
pub(crate) fn split_time(time: SystemTime) -> (i64, u32) {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => (
            i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
            after.subsec_nanos(),
        ),
        Err(before) => {
            let before = before.duration();
            let secs = i64::try_from(before.as_secs()).unwrap_or(i64::MAX);
            match before.subsec_nanos() {
                0 => (-secs, 0),
                nanos => (-secs - 1, 1_000_000_000 - nanos),
            }
        }
    }
}

/// The time of [`split_time`]'s parts.
pub(crate) fn join_time(secs: i64, nanos: u32) -> SystemTime {
    let nanos = Duration::from_nanos(u64::from(nanos.min(999_999_999)));
    if secs >= 0 {
        UNIX_EPOCH + Duration::from_secs(secs.unsigned_abs()) + nanos
    } else {
        UNIX_EPOCH - Duration::from_secs(secs.unsigned_abs()) + nanos
    }
}

/// A reader of a value.
struct Reader<'a> {
    bytes: &'a [u8],
    what: &'static str,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8], what: &'static str) -> Result<Self, String> {
        let mut reader = Self { bytes, what };
        let version = reader.u8()?;
        if version == VERSION {
            Ok(reader)
        } else {
            Err(format!("{what}: format {version}"))
        }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.bytes.len() < n {
            return Err(format!("{}: too short", self.what));
        }
        let (taken, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Ok(taken)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let mut array = [0; N];
        array.copy_from_slice(self.take(N)?);
        Ok(array)
    }

    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_be_bytes(self.array()?))
    }

    fn hash(&mut self) -> Result<Hash, String> {
        Ok(Hash::from_bytes(self.array()?))
    }

    fn bytes(&mut self) -> Result<Vec<u8>, String> {
        let len = u32::from_be_bytes(self.array()?) as usize;
        Ok(self.take(len)?.to_vec())
    }

    fn path(&mut self) -> Result<RepoPath, String> {
        let bytes = self.bytes()?;
        let text = String::from_utf8(bytes).map_err(|_| format!("{}: a path", self.what))?;
        RepoPath::new(text).map_err(|error| format!("{}: {error}", self.what))
    }

    fn time(&mut self) -> Result<SystemTime, String> {
        let secs = i64::from_be_bytes(self.array()?);
        let nanos = u32::from_be_bytes(self.array()?);
        Ok(join_time(secs, nanos))
    }

    fn end(&self) -> Result<(), String> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(format!("{}: bytes after the end", self.what))
        }
    }
}

fn number(key: &[u8], what: &str) -> Result<u64, String> {
    let bytes: [u8; 8] = key
        .get(1..9)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| format!("the key of {what}"))?;
    Ok(u64::from_be_bytes(bytes))
}

fn decode_record(snapshot: &mut Snapshot, key: &[u8], value: &[u8]) -> Result<(), String> {
    match key.first() {
        Some(b'w') => {
            let mut reader = Reader::new(value, "the workspace")?;
            let base = TreeId::from_hash(reader.hash()?);
            let created = reader.time()?;
            reader.end()?;
            snapshot.workspace = Some(WorkspaceRecord { base, created });
        }
        Some(b'l') => {
            decode_log_seq(value)?;
        }
        Some(b'h') => {
            let mut reader = Reader::new(value, "the high mark")?;
            snapshot.high_water = reader.u64()?;
            reader.end()?;
        }
        Some(b'n') => {
            let ino = number(key, "a node")?;
            snapshot.nodes.insert(ino, decode_node(value)?);
        }
        Some(b'd') => {
            let dir = number(key, "a delta")?;
            let name = std::str::from_utf8(&key[9..])
                .ok()
                .and_then(|name| Name::new(name).ok())
                .ok_or("the name of a delta")?;
            let mut reader = Reader::new(value, "a delta")?;
            let ino = if reader.bytes.is_empty() {
                None
            } else {
                Some(reader.u64()?)
            };
            reader.end()?;
            snapshot.deltas.entry(dir).or_default().insert(name, ino);
        }
        Some(b'b') => {
            let dir = number(key, "a block")?;
            let mut reader = Reader::new(value, "a block")?;
            snapshot.blocks.insert(dir, reader.u64()?);
            if !reader.bytes.is_empty() {
                snapshot
                    .numbering
                    .insert(dir, TreeId::from_hash(reader.hash()?));
            }
            reader.end()?;
        }
        Some(b'p') => {
            let dir = number(key, "a pin")?;
            let name = std::str::from_utf8(&key[9..])
                .ok()
                .and_then(|name| Name::new(name).ok())
                .ok_or("the name of a pin")?;
            let mut reader = Reader::new(value, "a pin")?;
            let flags = reader.u8()?;
            let ino = if flags & 1 == 0 {
                None
            } else {
                Some(reader.u64()?)
            };
            let time = reader.time()?;
            let below = if flags & 2 == 0 {
                None
            } else {
                Some(reader.time()?)
            };
            reader.end()?;
            snapshot
                .pins
                .entry(dir)
                .or_default()
                .insert(name, PinRecord { ino, time, below });
        }
        Some(b'j') => {
            let seq = number(key, "a journal entry")?;
            let mut reader = Reader::new(value, "a journal entry")?;
            let kind = match reader.u8()? {
                0 => JournalKind::Created,
                1 => JournalKind::Removed,
                2 => JournalKind::Modified,
                3 => JournalKind::Renamed {
                    from: reader.path()?,
                },
                4 => JournalKind::Notified,
                other => return Err(format!("a journal entry of kind {other}")),
            };
            let path = reader.path()?;
            reader.end()?;
            snapshot.journal.push(JournalEntry { seq, kind, path });
        }
        Some(b'r') => {
            let run = number(key, "a run")?;
            let mut reader = Reader::new(value, "a run")?;
            snapshot.runs.insert(run, reader.u64()?);
            reader.end()?;
        }
        _ => return Err(format!("an unknown key {key:?}")),
    }
    Ok(())
}

fn decode_node(value: &[u8]) -> Result<NodeRecord, String> {
    let mut reader = Reader::new(value, "a node")?;
    let what = match reader.u8()? {
        0 => NodeWhat::BaseFile {
            content: ContentId::from_hash(reader.hash()?),
            size: reader.u64()?,
        },
        1 => NodeWhat::File {
            // The file's own number is there if the rest is longer than the attributes.
            file: if reader.bytes.len() > 2 + 24 {
                Some(reader.u64()?)
            } else {
                None
            },
        },
        4 => NodeWhat::BaseSymlink {
            content: ContentId::from_hash(reader.hash()?),
            size: reader.u64()?,
        },
        2 => NodeWhat::Symlink {
            target: reader.bytes()?,
        },
        3 => {
            // The tree is there if the rest is longer than the attributes.
            let original = if reader.bytes.len() > 2 + 24 {
                Some(TreeId::from_hash(reader.hash()?))
            } else {
                None
            };
            NodeWhat::Dir {
                original,
                stamp: None,
            }
        }
        5 => {
            let original = if reader.u8()? == 0 {
                None
            } else {
                Some(TreeId::from_hash(reader.hash()?))
            };
            NodeWhat::Dir {
                original,
                stamp: Some(reader.time()?),
            }
        }
        other => return Err(format!("a node of kind {other}")),
    };
    let perm = u16::from_be_bytes(reader.array()?);
    let mtime = reader.time()?;
    let ctime = reader.time()?;
    reader.end()?;
    Ok(NodeRecord {
        what,
        perm,
        mtime,
        ctime,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use urd_env::File as _;
    use urd_env::sim::{DirSync, SimBuilder, SimEnv};

    use super::*;

    /// Runs `software` as the one client of a simulation, to its end.
    fn in_sim<Fut: Future<Output = io::Result<()>> + 'static>(
        software: impl FnOnce(SimEnv) -> Fut,
    ) {
        let mut sim = SimBuilder::new(1).build();
        sim.client("store", software).unwrap();
        sim.run().unwrap();
    }

    #[allow(
        clippy::needless_pass_by_value,
        reason = "used as a function of `map_err`"
    )]
    fn failed(error: VfsError) -> io::Error {
        io::Error::other(error.to_string())
    }

    /// An overlay in `/ws` over a store of its own, in memory.
    async fn mem_overlay(env: &SimEnv) -> io::Result<StoreOverlay<SimEnv, MemMeta>> {
        StoreOverlay::new(env.clone(), Path::new("/ws"), MemMeta::new())
            .await
            .map_err(failed)
    }

    /// Writes to the log in `/ws` the record after `after`, in its second file if `second`,
    /// whose group sets the high mark to `mark`.
    async fn write_record(env: &SimEnv, after: u64, second: bool, mark: u64) -> io::Result<()> {
        let log = Log::open(env.clone(), Path::new("/ws"), after).await?;
        if second {
            log.switch();
        }
        log.append(
            |seq| vec![encode_op(&StateOp::HighWater(mark)), log_seq_write(seq)],
            |_| Ok(()),
        )
    }

    /// The number of the last record of the log whose group the store holds.
    async fn held<M: StateStore>(overlay: &StoreOverlay<SimEnv, M>) -> Option<u64> {
        let read = overlay.meta().get(LOG_KEY).await.unwrap();
        read.value
            .map(|entry| decode_log_seq(&entry.value).unwrap())
    }

    fn record(what: NodeWhat) -> NodeRecord {
        NodeRecord {
            what,
            perm: 0o644,
            mtime: UNIX_EPOCH + Duration::new(1_700_000_000, 5),
            ctime: UNIX_EPOCH - Duration::new(3, 7),
        }
    }

    #[test]
    #[allow(clippy::too_many_lines, reason = "one record after another")]
    fn every_record_reads_back_as_it_was_written() {
        let tree = TreeId::of(b"t");
        let name = Name::new("a b").unwrap();
        let ops = vec![
            StateOp::Workspace(WorkspaceRecord {
                base: tree,
                created: UNIX_EPOCH + Duration::from_secs(9),
            }),
            StateOp::Node(
                3,
                record(NodeWhat::BaseFile {
                    content: ContentId::of(b"x"),
                    size: 1,
                }),
            ),
            StateOp::Node(4, record(NodeWhat::File { file: None })),
            StateOp::Node(8, record(NodeWhat::File { file: Some(90) })),
            StateOp::Node(
                5,
                record(NodeWhat::Symlink {
                    target: b"../t".to_vec(),
                }),
            ),
            StateOp::Node(
                6,
                record(NodeWhat::Dir {
                    original: None,
                    stamp: None,
                }),
            ),
            StateOp::Node(
                7,
                record(NodeWhat::Dir {
                    original: Some(tree),
                    stamp: None,
                }),
            ),
            StateOp::Node(
                9,
                record(NodeWhat::Dir {
                    original: Some(tree),
                    stamp: Some(UNIX_EPOCH + Duration::new(4, 2)),
                }),
            ),
            StateOp::Node(
                10,
                record(NodeWhat::Dir {
                    original: None,
                    stamp: Some(UNIX_EPOCH - Duration::new(4, 2)),
                }),
            ),
            StateOp::Delta {
                dir: 1,
                name: name.clone(),
                ino: Some(3),
            },
            StateOp::Delta {
                dir: 7,
                name: name.clone(),
                ino: None,
            },
            StateOp::Block {
                dir: 1,
                first: 2,
                tree: None,
            },
            StateOp::Block {
                dir: 7,
                first: 20,
                tree: Some(tree),
            },
            StateOp::Pin {
                dir: 7,
                name: name.clone(),
                pin: PinRecord {
                    ino: Some(33),
                    time: UNIX_EPOCH + Duration::new(6, 1),
                    below: Some(UNIX_EPOCH + Duration::new(5, 1)),
                },
            },
            StateOp::Pin {
                dir: 1,
                name: name.clone(),
                pin: PinRecord {
                    ino: None,
                    time: UNIX_EPOCH,
                    below: None,
                },
            },
            StateOp::Journal(JournalEntry {
                seq: 1,
                kind: JournalKind::Renamed {
                    from: RepoPath::new("x/y").unwrap(),
                },
                path: RepoPath::new("z").unwrap(),
            }),
            StateOp::Run { run: 2, start: 2 },
            StateOp::HighWater(100),
        ];
        let mut snapshot = Snapshot::default();
        for op in &ops {
            let Write::Put(key, value) = encode_op(op) else {
                panic!("{op:?} is a put");
            };
            decode_record(&mut snapshot, &key, &value).unwrap();
        }
        assert_eq!(snapshot.nodes.len(), 8);
        assert_eq!(
            snapshot.nodes[&7].what,
            NodeWhat::Dir {
                original: Some(tree),
                stamp: None,
            }
        );
        assert_eq!(
            snapshot.nodes[&6].what,
            NodeWhat::Dir {
                original: None,
                stamp: None,
            }
        );
        assert_eq!(snapshot.nodes[&4].what, NodeWhat::File { file: None });
        assert_eq!(snapshot.nodes[&8].what, NodeWhat::File { file: Some(90) });
        assert_eq!(
            snapshot.nodes[&9].what,
            NodeWhat::Dir {
                original: Some(tree),
                stamp: Some(UNIX_EPOCH + Duration::new(4, 2)),
            }
        );
        assert_eq!(
            snapshot.nodes[&10].what,
            NodeWhat::Dir {
                original: None,
                stamp: Some(UNIX_EPOCH - Duration::new(4, 2)),
            }
        );
        assert_eq!(snapshot.numbering[&7], tree);
        assert!(!snapshot.numbering.contains_key(&1));
        assert_eq!(
            snapshot.pins[&7][&name],
            PinRecord {
                ino: Some(33),
                time: UNIX_EPOCH + Duration::new(6, 1),
                below: Some(UNIX_EPOCH + Duration::new(5, 1)),
            }
        );
        assert_eq!(snapshot.pins[&1][&name].ino, None);
        assert_eq!(
            snapshot.nodes[&3],
            record(NodeWhat::BaseFile {
                content: ContentId::of(b"x"),
                size: 1,
            })
        );
        assert_eq!(snapshot.deltas[&1][&name], Some(3));
        assert_eq!(snapshot.deltas[&7][&name], None);
        assert_eq!(snapshot.blocks[&1], 2);
        assert_eq!(snapshot.runs[&2], 2);
        assert_eq!(snapshot.high_water, 100);
        assert_eq!(snapshot.journal.len(), 1);
        assert_eq!(snapshot.workspace.unwrap().base, tree);
    }

    #[test]
    fn times_before_and_after_the_epoch_split_and_join() {
        for time in [
            UNIX_EPOCH,
            UNIX_EPOCH + Duration::new(5, 1),
            UNIX_EPOCH - Duration::new(5, 1),
            UNIX_EPOCH - Duration::new(0, 999_999_999),
            UNIX_EPOCH - Duration::from_secs(5),
        ] {
            let (secs, nanos) = split_time(time);
            assert_eq!(join_time(secs, nanos), time);
        }
    }

    #[test]
    fn a_record_with_bytes_after_its_end_is_refused() {
        for op in [
            StateOp::HighWater(100),
            StateOp::Run { run: 2, start: 2 },
            StateOp::Node(4, record(NodeWhat::File { file: Some(90) })),
        ] {
            let Write::Put(key, mut value) = encode_op(&op) else {
                panic!("{op:?} is a put");
            };
            decode_record(&mut Snapshot::default(), &key, &value).unwrap();
            value.push(0);
            let refused = decode_record(&mut Snapshot::default(), &key, &value);
            assert!(refused.is_err(), "{op:?} with a byte more");
        }
    }

    #[test]
    fn the_files_of_the_overlay_are_listed_made_empty_and_removed_after_a_sync() {
        in_sim(|env| async move {
            let overlay = mem_overlay(&env).await?;
            assert_eq!(overlay.files()?, [0_u64; 0]);
            overlay.create_file(5)?.write_all_at(b"abc", 0)?;
            overlay.create_file(7)?;
            let listed = |overlay: &StoreOverlay<SimEnv, MemMeta>| {
                let mut files = overlay.files().unwrap();
                files.sort_unstable();
                files
            };
            assert_eq!(listed(&overlay), [5, 7]);
            // Made again, a file is empty.
            assert_eq!(overlay.create_file(5)?.len()?, 0);

            overlay.remove_file(5)?;
            assert_eq!(listed(&overlay), [5, 7], "removed only after a sync");
            overlay.sync().await?;
            assert_eq!(listed(&overlay), [7]);
            // A file gone already is no failure; something else than a file is.
            overlay.remove_file(9)?;
            overlay.sync().await?;
            env.fs().create_dir_all(Path::new("/ws/files/11"))?;
            overlay.remove_file(11)?;
            assert!(overlay.sync().await.is_err());
            Ok(())
        });
    }

    #[test]
    fn a_group_larger_than_a_transaction_may_be_is_held_whole() {
        in_sim(|env| async move {
            let overlay = mem_overlay(&env).await?;
            let limits = Limits::default();
            // Values of the most bytes a value may have, more of them than a transaction
            // may hold.
            let target_len = limits.max_value_len - 32;
            let count = limits.max_txn_bytes / limits.max_value_len + 1;
            let ops: Vec<StateOp> = (0..count)
                .map(|n| {
                    let target = vec![u8::try_from(n).unwrap(); target_len];
                    StateOp::Node(10 + n as u64, record(NodeWhat::Symlink { target }))
                })
                .collect();
            let Write::Put(_, value) = encode_op(&ops[0]) else {
                panic!("a node is a put");
            };
            assert_eq!(value.len(), limits.max_value_len);
            overlay.apply(ops)?;
            let snapshot = overlay.load().await.map_err(failed)?;
            assert_eq!(snapshot.nodes.len(), count);
            for n in 0..count {
                let target = vec![u8::try_from(n).unwrap(); target_len];
                assert_eq!(
                    snapshot.nodes[&(10 + n as u64)].what,
                    NodeWhat::Symlink { target }
                );
            }
            Ok(())
        });
    }

    #[test]
    fn a_group_handed_on_just_before_a_close_is_held_and_the_store_answers_no_more() {
        in_sim(|env| async move {
            let dir = Path::new("/ws");
            let overlay = StoreOverlay::open_local(env.clone(), dir)
                .await
                .map_err(failed)?;
            // Handed on, and closed before the store's own task took it.
            overlay.apply(vec![StateOp::HighWater(9)])?;
            overlay.close().await?;
            assert!(overlay.load().await.is_err());
            let overlay = StoreOverlay::open_local(env.clone(), dir)
                .await
                .map_err(failed)?;
            assert_eq!(overlay.load().await.map_err(failed)?.high_water, 9);
            Ok(())
        });
    }

    #[test]
    fn a_load_replays_the_log_left_in_the_folder_though_none_is_kept() {
        in_sim(|env| async move {
            let logged = mem_overlay(&env).await?.logged().await.map_err(failed)?;
            logged.apply(vec![StateOp::HighWater(77)])?;
            // Another store, which lacks the group; the log is in the folder.
            let plain = mem_overlay(&env).await?;
            assert_eq!(plain.load().await.map_err(failed)?.high_water, 77);
            Ok(())
        });
    }

    #[test]
    fn records_past_a_gap_in_the_log_are_not_replayed_and_their_numbers_not_given_again() {
        in_sim(|env| async move {
            env.fs().create_dir_all(Path::new("/ws"))?;
            write_record(&env, 0, false, 77).await?;
            write_record(&env, 3, true, 99).await?;
            let overlay = mem_overlay(&env).await?.logged().await.map_err(failed)?;
            assert_eq!(overlay.load().await.map_err(failed)?.high_water, 77);
            assert_eq!(held(&overlay).await, Some(4));
            overlay.apply(vec![StateOp::HighWater(100)])?;
            assert_eq!(held(&overlay).await, Some(5));
            Ok(())
        });
    }

    #[test]
    fn records_replayed_into_the_store_are_made_durable_at_once() {
        in_sim(|env| async move {
            let dir = Path::new("/ws");
            let barriers = |overlay: &StoreOverlay<SimEnv, LocalMeta<SimEnv>>| {
                overlay.meta().activity().barriers_asked
            };
            // Nothing to replay: no barrier.
            let quiet = StoreOverlay::open_local(env.clone(), dir)
                .await
                .map_err(failed)?;
            let before = barriers(&quiet);
            let quiet = quiet.logged().await.map_err(failed)?;
            assert_eq!(barriers(&quiet), before);
            quiet.close().await?;

            write_record(&env, 0, false, 77).await?;
            let overlay = StoreOverlay::open_local(env.clone(), dir)
                .await
                .map_err(failed)?;
            let before = barriers(&overlay);
            let overlay = overlay.logged().await.map_err(failed)?;
            assert_eq!(barriers(&overlay), before + 1);
            assert_eq!(overlay.load().await.map_err(failed)?.high_water, 77);
            Ok(())
        });
    }

    #[test]
    fn a_store_whose_number_of_the_log_is_not_one_is_corrupt() {
        in_sim(|env| async move {
            let overlay = mem_overlay(&env).await?;
            overlay.submit(vec![Write::Put(LOG_KEY.to_vec(), vec![VERSION, 1, 2])])?;
            assert!(matches!(overlay.load().await, Err(VfsError::Corrupt(_))));
            Ok(())
        });
    }

    #[test]
    fn the_folders_an_overlay_makes_outlive_a_power_cut() {
        for seed in 0..16 {
            let mut sim = SimBuilder::new(seed).dir_sync(DirSync::Own).build();
            let done = Rc::new(Cell::new(false));
            let made = Rc::clone(&done);
            sim.host("h", move |env| {
                let made = Rc::clone(&made);
                async move {
                    if !made.get() {
                        let dir = Path::new("/a/b/ws");
                        let overlay = StoreOverlay::new(env.clone(), dir, MemMeta::new())
                            .await
                            .map_err(failed)?;
                        overlay.create_file(1)?;
                        overlay.sync().await?;
                        made.set(true);
                    }
                    future::pending::<io::Result<()>>().await
                }
            })
            .unwrap();
            while !done.get() {
                sim.step().unwrap();
            }
            sim.crash("h").unwrap();
            let file = sim.read_file("h", Path::new("/a/b/ws/files/1")).unwrap();
            assert!(
                file.is_some(),
                "seed {seed}: the file of the overlay is gone"
            );
        }
    }
}
